//! First-run screen: whether to work in the terminal or the browser. The answer goes to the
//! Daemon's setup record, so the dashboard picks up where this screen left off. Consents are
//! asked where they apply, not here. Shown until it is seen or the dashboard's first run is
//! finished or deferred.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::styles::Theme;

/// Where the first session runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Terminal,
    Browser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Terminal,
    Browser,
    Skip,
    Start,
}

/// Rows inside the border: intro, gap, question, two choices, gap, hint, gap, footer.
const BODY_ROWS: u16 = 9;

fn hover(frame: &mut Frame, area: Rect, on: bool, theme: &Theme) {
    if on {
        paint_hover_bg(frame, area, theme.selection);
    }
}

pub struct WelcomeDialog {
    /// False in a build without the web dashboard.
    browser_available: bool,
    surface: Surface,
    targets: Vec<(Target, Rect)>,
    hovered: Option<Target>,
}

impl WelcomeDialog {
    pub fn new(browser_available: bool) -> Self {
        Self {
            browser_available,
            surface: Surface::Terminal,
            targets: Vec::new(),
            hovered: None,
        }
    }

    fn set_surface(&mut self, surface: Surface) {
        if surface == Surface::Terminal || self.browser_available {
            self.surface = surface;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<Surface> {
        match key.code {
            KeyCode::Esc => return DialogResult::Cancel,
            KeyCode::Enter => return DialogResult::Submit(self.surface),
            KeyCode::Up | KeyCode::Char('k') => self.set_surface(Surface::Terminal),
            KeyCode::Down | KeyCode::Char('j') => self.set_surface(Surface::Browser),
            KeyCode::Char(' ') | KeyCode::Tab | KeyCode::BackTab => {
                self.set_surface(match self.surface {
                    Surface::Terminal => Surface::Browser,
                    Surface::Browser => Surface::Terminal,
                })
            }
            _ => {}
        }
        DialogResult::Continue
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = super::hit(&self.targets, col, row);
        let changed = hovered != self.hovered;
        self.hovered = hovered;
        changed
    }

    /// `Some` when the click hit a control; `None` lets the caller swallow it.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<Surface>> {
        let result = match super::hit(&self.targets, col, row)? {
            Target::Terminal => {
                self.set_surface(Surface::Terminal);
                DialogResult::Continue
            }
            Target::Browser => {
                self.set_surface(Surface::Browser);
                DialogResult::Continue
            }
            Target::Skip => DialogResult::Cancel,
            Target::Start => DialogResult::Submit(self.surface),
        };
        Some(result)
    }

    pub fn wants_text_selection(&self) -> bool {
        false
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_area = super::centered_rect(area, 74, BODY_ROWS + 4);
        frame.render_widget(Clear, dialog_area);
        let block =
            super::toned_dialog_block(" Welcome to Agent of Empires ", theme.accent, theme.accent);
        let inner = block.inner(dialog_area).inner(Margin::new(2, 1));
        frame.render_widget(block, dialog_area);
        self.targets.clear();
        if inner.height == 0 {
            return;
        }

        let text = Style::default().fg(theme.text);
        let dim = Style::default().fg(theme.dimmed);
        let accent = Style::default().fg(theme.accent).bold();
        // A short terminal keeps the footer on the last row and drops the rows it would cover.
        let footer_row = inner.height.min(BODY_ROWS) - 1;
        let row = |offset: u16| {
            (offset < footer_row).then_some(Rect {
                x: inner.x,
                y: inner.y + offset,
                width: inner.width,
                height: 1,
            })
        };
        let draw = |frame: &mut Frame, offset: u16, widget: Paragraph| {
            if let Some(rect) = row(offset) {
                frame.render_widget(widget, rect);
            }
        };

        draw(
            frame,
            0,
            Paragraph::new(Line::from(vec![
                Span::styled("Building blocks for your own software factory", text.bold()),
                Span::styled(", on this machine.", text),
            ])),
        );
        draw(
            frame,
            2,
            Paragraph::new("Where do you want to work?").style(accent),
        );
        let options = [
            (
                Target::Terminal,
                Surface::Terminal,
                "Here in the terminal",
                "the agent's screen beside your session list",
            ),
            (
                Target::Browser,
                Surface::Browser,
                "In the browser",
                if self.browser_available {
                    "chat view, your phone, notifications"
                } else {
                    "the web dashboard is off in this aoe"
                },
            ),
        ];
        for (i, (target, surface, label, detail)) in options.into_iter().enumerate() {
            let Some(rect) = row(3 + i as u16) else {
                continue;
            };
            let selected = self.surface == surface;
            let enabled = surface == Surface::Terminal || self.browser_available;
            let marker = if selected { "▶ " } else { "  " };
            let label_style = match (enabled, selected) {
                (false, _) => dim,
                (true, true) => accent,
                (true, false) => text,
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(marker, Style::default().fg(theme.accent)),
                    Span::styled(format!("{label:<22}"), label_style),
                    Span::styled(detail, dim),
                ])),
                rect,
            );
            if enabled {
                hover(frame, rect, self.hovered == Some(target), theme);
                self.targets.push((target, rect));
            }
        }
        draw(
            frame,
            6,
            Paragraph::new("↑/↓ choose").style(Style::default().fg(theme.hint).italic()),
        );

        let footer = Rect {
            y: inner.y + footer_row,
            height: 1,
            ..inner
        };
        let skip = "[Esc Skip]";
        let start = match self.surface {
            Surface::Terminal => "[Enter Start →]",
            Surface::Browser => "[Enter Open browser →]",
        };
        let skip_rect = Rect {
            width: (skip.chars().count() as u16).min(footer.width),
            ..footer
        };
        // Right-aligned, but never over Skip: a narrow footer clips Start instead, so each
        // click target is the label drawn there.
        let start_x = (footer.x + footer.width.saturating_sub(start.chars().count() as u16))
            .max(skip_rect.right() + 1)
            .min(footer.right());
        let start_rect = Rect {
            x: start_x,
            width: footer.right() - start_x,
            ..footer
        };
        frame.render_widget(Paragraph::new(skip).style(dim), skip_rect);
        frame.render_widget(Paragraph::new(start).style(accent), start_rect);
        hover(frame, skip_rect, self.hovered == Some(Target::Skip), theme);
        hover(
            frame,
            start_rect,
            self.hovered == Some(Target::Start),
            theme,
        );
        self.targets.push((Target::Skip, skip_rect));
        self.targets.push((Target::Start, start_rect));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;
    use ratatui::backend::TestBackend;

    fn press(dialog: &mut WelcomeDialog, keys: &[KeyEvent]) -> DialogResult<Surface> {
        let mut last = DialogResult::Continue;
        for k in keys {
            last = dialog.handle_key(*k);
        }
        last
    }

    #[test]
    fn keys_pick_the_surface() {
        use KeyCode::*;
        for (browser, keys, surface) in [
            (true, vec![key(Enter)], Surface::Terminal),
            (true, vec![key(Down), key(Enter)], Surface::Browser),
            (true, vec![key(Char('j')), key(Enter)], Surface::Browser),
            (true, vec![key(Char(' ')), key(Enter)], Surface::Browser),
            (
                true,
                vec![key(Down), key(Up), key(Enter)],
                Surface::Terminal,
            ),
            // Without the dashboard the browser cannot be picked.
            (false, vec![key(Down), key(Enter)], Surface::Terminal),
            (false, vec![key(Char(' ')), key(Enter)], Surface::Terminal),
        ] {
            let result = press(&mut WelcomeDialog::new(browser), &keys);
            assert!(
                matches!(result, DialogResult::Submit(s) if s == surface),
                "{keys:?}"
            );
        }
        assert!(matches!(
            press(&mut WelcomeDialog::new(true), &[key(Esc)]),
            DialogResult::Cancel
        ));
    }

    /// Start and Skip stay clickable and apart at any size: a narrow footer clips Start
    /// rather than drawing over Skip, and a short one keeps the footer instead of the rows
    /// above it.
    #[test]
    fn start_and_skip_stay_clickable_and_apart() {
        for (width, height) in [(26, 40), (40, 40), (80, 40), (80, 9)] {
            let mut d = WelcomeDialog::new(true);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| d.render(frame, frame.area(), &Theme::default()))
                .unwrap();
            let rect = |target| d.targets.iter().find(|(t, _)| *t == target).unwrap().1;
            let (skip, start) = (rect(Target::Skip), rect(Target::Start));
            assert!(
                !skip.intersects(start),
                "{width}x{height}: {skip:?} {start:?}"
            );
            for (col, ends) in [(skip.right() - 1, "cancel"), (start.x, "submit")] {
                let ended = match d.handle_click(col, start.y) {
                    Some(DialogResult::Cancel) => "cancel",
                    Some(DialogResult::Submit(_)) => "submit",
                    _ => "none",
                };
                assert_eq!(ended, ends, "{width}x{height} col {col}");
            }
        }
    }
}
