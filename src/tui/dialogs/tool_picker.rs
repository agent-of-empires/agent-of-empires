//! Tool picker dialog: configured tools and selected-row recovery targets.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::session::config::ToolSessionConfig;
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::styles::Theme;

pub struct ToolPickerDialog {
    items: Vec<ToolPickerEntry>,
    cursor: usize,
    scroll_offset: usize,
    dialog_area: Rect,
    list_area: Rect,
    footer: HintButtons,
}

struct ToolPickerEntry {
    name: String,
    command: String,
    hotkey: String,
    background: bool,
}

impl ToolPickerDialog {
    pub fn new<'a>(
        tools: &std::collections::HashMap<String, ToolSessionConfig>,
        observed: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut items: Vec<ToolPickerEntry> = tools
            .iter()
            .map(|(name, config)| ToolPickerEntry {
                name: name.clone(),
                command: config.command.clone(),
                hotkey: config.hotkey.clone().unwrap_or_default(),
                background: config.background,
            })
            .collect();
        for name in observed {
            if let Some(entry) = items.iter_mut().find(|entry| entry.name == name) {
                if entry.background || entry.command.trim().is_empty() {
                    entry.command = "Recovery only; use Stop to finish cleanup".into();
                    entry.hotkey.clear();
                    entry.background = false;
                }
            } else {
                items.push(ToolPickerEntry {
                    name: name.to_owned(),
                    command: "Recovery only; use Stop to finish cleanup".into(),
                    hotkey: String::new(),
                    background: false,
                });
            }
        }
        items.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            items,
            cursor: 0,
            scroll_offset: 0,
            dialog_area: Rect::default(),
            list_area: Rect::default(),
            footer: HintButtons::default(),
        }
    }

    fn row_at(&self, col: u16, row: u16) -> Option<usize> {
        let remaining = self.items.len().saturating_sub(self.scroll_offset);
        super::row_index(self.list_area, col, row, remaining).map(|i| self.scroll_offset + i)
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> DialogResult<String> {
        if !super::contains(self.dialog_area, col, row) {
            return DialogResult::Cancel;
        }
        if let Some(key) = self.footer.key_at(col, row) {
            return self.handle_key(key);
        }
        let Some(idx) = self.row_at(col, row) else {
            return DialogResult::Continue;
        };
        self.cursor = idx;
        DialogResult::Submit(self.items[idx].name.clone())
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = self.row_at(col, row);
        self.footer.handle_hover(col, row) | super::hover_select(&mut self.cursor, hovered)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<String> {
        match key.code {
            KeyCode::Esc | KeyCode::Char(';') => DialogResult::Cancel,
            KeyCode::Enter => {
                if let Some(entry) = self.items.get(self.cursor) {
                    DialogResult::Submit(entry.name.clone())
                } else {
                    DialogResult::Cancel
                }
            }
            code => {
                super::navigate_list(&mut self.cursor, self.items.len(), code);
                DialogResult::Continue
            }
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let width = 50u16.min(area.width.saturating_sub(4));
        let height = (self.items.len() as u16 + 3).min(area.height.saturating_sub(4));
        let block = Block::default()
            .title(" Tool Sessions ")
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
            .items
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let hotkey_part = if entry.hotkey.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", entry.hotkey)
                };
                let background_part = if entry.background { "  [bg]" } else { "" };
                let line = Line::from(vec![
                    Span::styled(
                        &entry.name,
                        Style::default().fg(if i == self.cursor {
                            theme.accent
                        } else {
                            theme.text
                        }),
                    ),
                    Span::styled(background_part, Style::default().fg(theme.hint)),
                    Span::styled(
                        format!("  {}", entry.command),
                        Style::default().fg(theme.dimmed),
                    ),
                    Span::styled(hotkey_part, Style::default().fg(theme.hint)),
                ]);
                ListItem::new(line)
            })
            .collect();

        let list = List::new(items).highlight_style(
            Style::default()
                .bg(theme.selection)
                .add_modifier(Modifier::BOLD),
        );

        let max_offset = self.items.len().saturating_sub(list_area.height as usize);
        let mut state = ListState::default()
            .with_offset(self.scroll_offset.min(max_offset))
            .with_selected(Some(self.cursor));
        frame.render_stateful_widget(list, list_area, &mut state);
        self.scroll_offset = state.offset();

        self.footer.render(
            frame,
            footer_area,
            theme,
            &[
                ("↑↓", "navigate", KeyCode::Null),
                ("Enter", "open", KeyCode::Null),
                ("Esc", "close", KeyCode::Esc),
            ],
            Alignment::Left,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;
    use crate::tui::dialogs::test_render::{draw, find};

    #[test]
    fn hover_and_click_target_the_tools_drawn_after_scrolling() {
        let tools = ["build", "check", "debug", "format", "lint", "test"];
        let mut picker = ToolPickerDialog::new(&Default::default(), tools);
        picker.handle_key(key(KeyCode::End));
        let buf = draw(60, 10, |frame, theme| {
            picker.render(frame, frame.area(), theme);
        });

        let (x, y) = find(&buf, "lint");
        picker.handle_hover(x, y);
        let hovered = picker.handle_key(key(KeyCode::Enter));
        let (x, y) = find(&buf, "format");
        let clicked = picker.handle_click(x, y);
        assert_eq!(
            (hovered, clicked),
            (
                DialogResult::Submit("lint".into()),
                DialogResult::Submit("format".into())
            )
        );

        let taller = draw(60, 16, |frame, theme| {
            picker.render(frame, frame.area(), theme);
        });
        // With room for every tool, the list goes back to the first one.
        find(&taller, "build");
    }
}
