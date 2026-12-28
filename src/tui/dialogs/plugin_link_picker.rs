//! Picker for a plugin command that resolves to several UI links.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::components::text::wrapped_line_count;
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

/// Rows `text` takes when word-wrapped to `width`.
fn wrapped_height(text: &str, width: u16) -> u16 {
    wrapped_line_count(&Line::from(text), width) as u16
}

/// `text` cut to the longest prefix that wraps into `rows` rows at `width`, with
/// a trailing `…` marking the cut.
fn fit_wrapped(text: &str, width: u16, rows: u16) -> String {
    let rows = rows as usize;
    let lines = |cut: &str| wrapped_line_count(&Line::from(cut), width);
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
            .filter(|option| option.display_label().chars().count() + 3 > inner_width as usize)
            .map(|option| wrapped_height(&option.detail(), inner_width))
            .max()
            .unwrap_or(0);
        let list_height = self.links.len() as u16;
        let room = area
            .height
            .saturating_sub(4)
            .saturating_sub(list_height + 3);
        let detail_lines = needed.min(room);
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
