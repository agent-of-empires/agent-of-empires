//! Picker for a plugin command that resolves to several UI links.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::styles::Theme;

pub struct PluginLinkPickerDialog {
    links: Vec<(String, String)>,
    cursor: usize,
    scroll_offset: usize,
    dialog_area: Rect,
    list_area: Rect,
    footer: HintButtons,
}

impl PluginLinkPickerDialog {
    pub fn new(links: Vec<(String, String)>) -> Self {
        Self {
            links,
            cursor: 0,
            scroll_offset: 0,
            dialog_area: Rect::default(),
            list_area: Rect::default(),
            footer: HintButtons::default(),
        }
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> DialogResult<String> {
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
        DialogResult::Submit(self.links[idx].0.clone())
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = super::contains(self.list_area, col, row)
            .then(|| (row - self.list_area.y) as usize + self.scroll_offset)
            .filter(|idx| *idx < self.links.len());
        self.footer.handle_hover(col, row) | super::hover_select(&mut self.cursor, hovered)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<String> {
        match key.code {
            KeyCode::Esc | KeyCode::Char(';') => DialogResult::Cancel,
            KeyCode::Enter => match self.links.get(self.cursor) {
                Some((href, _)) => DialogResult::Submit(href.clone()),
                None => DialogResult::Cancel,
            },
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as u8 - b'1') as usize;
                match self.links.get(idx) {
                    Some((href, _)) => DialogResult::Submit(href.clone()),
                    None => DialogResult::Continue,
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
        let height = (self.links.len() as u16 + 3).min(area.height.saturating_sub(4));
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
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        let list_area = chunks[0];
        let footer_area = chunks[1];
        self.list_area = list_area;

        let items: Vec<ListItem> = self
            .links
            .iter()
            .enumerate()
            .map(|(i, (_, label))| {
                let line = Line::from(vec![
                    Span::styled(format!("{}. ", i + 1), Style::default().fg(theme.hint)),
                    Span::styled(
                        label.as_str(),
                        Style::default().fg(if i == self.cursor {
                            theme.accent
                        } else {
                            theme.text
                        }),
                    ),
                ]);
                ListItem::new(line)
            })
            .collect();

        let list = List::new(items).highlight_style(
            Style::default()
                .bg(theme.selection)
                .add_modifier(Modifier::BOLD),
        );

        let mut state = ListState::default();
        state.select(Some(self.cursor));
        frame.render_stateful_widget(list, list_area, &mut state);
        self.scroll_offset = state.offset();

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
