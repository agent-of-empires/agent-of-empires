//! Picker for a plugin command that resolves to several UI links.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::components::text::{rendered_width, wrapped_line_count};
use crate::tui::styles::Theme;

/// One declared link of an `open-ui-link` command. A relative link without a
/// dashboard origin has no URL to open; `target` then holds the reason.
pub struct PluginLinkOption {
    pub label: String,
    pub target: Result<String, String>,
    pub is_absolute: bool,
}

impl PluginLinkOption {
    fn display_label(&self) -> String {
        match self.target {
            Ok(_) => self.label.clone(),
            Err(_) => format!("{} (unavailable)", self.label),
        }
    }

    fn detail(&self) -> String {
        match &self.target {
            Ok(_) => self.label.clone(),
            Err(reason) => format!("{} (unavailable: {reason})", self.label),
        }
    }
}

/// Rows `Paragraph::new(text)` takes when word-wrapped to `width`, counting
/// each embedded newline as its own logical line like `Text::raw`.
fn wrapped_height(text: &str, width: u16) -> u16 {
    if text.is_empty() {
        return wrapped_line_count(&Line::from(""), width) as u16;
    }
    let rows: usize = text
        .lines()
        .map(|line| wrapped_line_count(&Line::from(line), width))
        .sum();
    rows.min(u16::MAX as usize) as u16
}

/// `text` cut to the longest prefix that wraps into `rows` rows at `width`, with
/// a trailing `…` marking the cut.
fn fit_wrapped(text: &str, width: u16, rows: u16) -> String {
    let rows = rows as usize;
    let lines = |cut: &str| wrapped_height(cut, width) as usize;
    if rows == 0 {
        return String::new();
    }
    if lines(text) <= rows {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut fit, mut over) = (0usize, chars.len());
    while fit < over {
        let mid = (fit + over).div_ceil(2);
        let cut: String = chars[..mid].iter().collect();
        if lines(&format!("{cut}…")) <= rows {
            fit = mid;
        } else {
            over = mid - 1;
        }
    }
    let cut: String = chars[..fit].iter().collect();
    format!("{}…", cut.trim_end())
}

pub struct PluginLinkPickerDialog {
    what: String,
    links: Vec<PluginLinkOption>,
    cursor: usize,
    scroll_offset: usize,
    dialog_area: Rect,
    list_area: Rect,
    footer: HintButtons,
}

impl PluginLinkPickerDialog {
    pub fn new(what: impl Into<String>, links: Vec<PluginLinkOption>) -> Self {
        Self {
            what: what.into(),
            links,
            cursor: 0,
            scroll_offset: 0,
            dialog_area: Rect::default(),
            list_area: Rect::default(),
            footer: HintButtons::default(),
        }
    }

    /// Name of the command, for the status flash that must not show the URL.
    pub fn what(&self) -> &str {
        &self.what
    }

    pub fn option(&self, idx: usize) -> Option<&PluginLinkOption> {
        self.links.get(idx)
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> DialogResult<usize> {
        if !super::contains(self.dialog_area, col, row) {
            return DialogResult::Cancel;
        }
        if let Some(key) = self.footer.key_at(col, row) {
            return self.handle_key(key);
        }
        let Some(idx) = (super::contains(self.list_area, col, row)
            .then(|| (row - self.list_area.y) as usize + self.scroll_offset))
        .filter(|idx| *idx < self.links.len()) else {
            return DialogResult::Continue;
        };
        self.cursor = idx;
        DialogResult::Submit(idx)
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = super::contains(self.list_area, col, row)
            .then(|| (row - self.list_area.y) as usize + self.scroll_offset)
            .filter(|idx| *idx < self.links.len());
        self.footer.handle_hover(col, row) | super::hover_select(&mut self.cursor, hovered)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<usize> {
        match key.code {
            KeyCode::Esc | KeyCode::Char(';') => DialogResult::Cancel,
            KeyCode::Enter => match self.links.get(self.cursor) {
                Some(_) => DialogResult::Submit(self.cursor),
                None => DialogResult::Cancel,
            },
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.links.len() {
                    DialogResult::Submit(idx)
                } else {
                    DialogResult::Continue
                }
            }
            code => {
                super::navigate_list(&mut self.cursor, self.links.len(), code);
                DialogResult::Continue
            }
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let width = 50u16.min(area.width.saturating_sub(4));
        let inner_width = width.saturating_sub(2).max(1);
        // A label wider than its list row gets wrapped detail rows, so the suffix
        // that tells two links apart is never lost.
        let needed = self
            .links
            .iter()
            .filter(|option| rendered_width(&option.display_label()) + 3 > inner_width as usize)
            .map(|option| wrapped_height(&option.detail(), inner_width))
            .max()
            .unwrap_or(0);
        // Reserve the detail rows before the list, which scrolls in the rest.
        let body_room = area.height.saturating_sub(4).saturating_sub(3);
        let detail_lines = needed.min(body_room.saturating_sub(1));
        let mut list_height = (self.links.len() as u16).min(body_room.saturating_sub(detail_lines));
        if !self.links.is_empty() {
            list_height = list_height.max(1);
        }
        let height = (list_height + 3 + detail_lines).min(area.height.saturating_sub(4));
        let block = Block::default()
            .title(" Open link ")
            .title_style(Style::default().fg(theme.title))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent))
            .style(Style::default().bg(theme.background));
        let (dialog_area, inner) = super::render_dialog_frame(frame, area, width, height, block);
        self.dialog_area = dialog_area;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(detail_lines),
                Constraint::Length(1),
            ])
            .split(inner);
        let list_area = chunks[0];
        let detail_area = chunks[1];
        let footer_area = chunks[2];
        self.list_area = list_area;

        let items: Vec<ListItem> = self
            .links
            .iter()
            .enumerate()
            .map(|(i, option)| {
                let color = if i == self.cursor {
                    theme.accent
                } else if option.target.is_ok() {
                    theme.text
                } else {
                    theme.dimmed
                };
                let line = Line::from(vec![
                    Span::styled(format!("{}. ", i + 1), Style::default().fg(theme.hint)),
                    Span::styled(option.display_label(), Style::default().fg(color)),
                ]);
                ListItem::new(line)
            })
            .collect();

        let list = List::new(items).highlight_style(
            Style::default()
                .bg(theme.selection)
                .add_modifier(Modifier::BOLD),
        );

        let mut state = ListState::default()
            .with_offset(self.scroll_offset)
            .with_selected(Some(self.cursor));
        frame.render_stateful_widget(list, list_area, &mut state);
        self.scroll_offset = state.offset();

        if detail_lines > 0 {
            let detail = self
                .links
                .get(self.cursor)
                .map(PluginLinkOption::detail)
                .map(|detail| fit_wrapped(&detail, inner_width, detail_lines))
                .unwrap_or_default();
            let detail = Paragraph::new(detail)
                .style(Style::default().fg(theme.dimmed))
                .wrap(Wrap { trim: true });
            frame.render_widget(detail, detail_area);
        }

        self.footer.render(
            frame,
            footer_area,
            theme,
            &[
                ("↑↓", "navigate", KeyCode::Null),
                ("Enter", "open", KeyCode::Null),
                ("1-9", "open", KeyCode::Null),
                ("Esc", "close", KeyCode::Esc),
            ],
            Alignment::Left,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_render::draw;

    fn option(label: &str) -> PluginLinkOption {
        PluginLinkOption {
            label: label.to_string(),
            target: Ok("https://example.com".into()),
            is_absolute: true,
        }
    }

    #[test]
    fn wrapped_height_counts_embedded_newlines_like_the_paragraph() {
        assert_eq!(wrapped_height("two lines\nhere", 48), 2);
        assert_eq!(wrapped_height("", 48), 1);
    }

    #[test]
    fn fit_wrapped_marks_a_cut_across_logical_lines() {
        let two_lines = format!("{}\n{}", "a".repeat(23), "b".repeat(23));
        assert_eq!(fit_wrapped(&two_lines, 48, 2), two_lines);
        assert_eq!(
            fit_wrapped(&two_lines, 48, 1),
            format!("{}…", "a".repeat(23))
        );
    }

    #[test]
    fn wide_label_gets_a_detail_row() {
        // 9 CJK chars are 18 cells wide; with "1. " that overflows a 20-cell row.
        let mut picker = PluginLinkPickerDialog::new("Open", vec![option(&"漢".repeat(9))]);
        draw(26, 20, |frame, theme| {
            picker.render(frame, frame.area(), theme);
        });
        // One list row + borders + footer + one detail row.
        assert_eq!(picker.dialog_area.height, 5);
    }

    #[test]
    fn crowded_picker_reserves_detail_rows_and_scrolls_the_list() {
        let links: Vec<_> = (0..18)
            .map(|i| option(&format!("{i} {}", "long label ".repeat(6))))
            .collect();
        let mut picker = PluginLinkPickerDialog::new("Open", links);
        draw(80, 24, |frame, theme| {
            picker.render(frame, frame.area(), theme);
        });
        // 24 rows - borders/outer margin/footer leave 17; 2 go to the detail.
        assert_eq!(picker.list_area.height, 15);
        assert!(picker.list_area.height < 18);
    }
}
