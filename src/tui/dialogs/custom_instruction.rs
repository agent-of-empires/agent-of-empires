//! Custom instruction editor.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;
use ratatui_textarea::TextArea;

use super::DialogResult;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::styles::Theme;
use crate::tui::suggestions::plain_line;

struct Template {
    title: String,
    variables: String,
    sample: Option<(String, BTreeMap<String, String>)>,
    provider_default: bool,
}

pub struct CustomInstructionDialog {
    focused_zone: usize,   // 0 = text area, 1 = button row
    focused_button: usize, // 0 = Save, 1 = Cancel, 2 = Reset
    text_area: TextArea<'static>,
    dialog_area: Rect,
    text_area_rect: Rect,
    save_button_area: Rect,
    cancel_button_area: Rect,
    reset_button_area: Rect,
    template: Option<Template>,
    /// The hovered button. Visual only; never changes `focused_button`.
    hover: HoverState,
}

impl CustomInstructionDialog {
    pub fn new(current_value: Option<String>) -> Self {
        let text = current_value.unwrap_or_default();
        let lines: Vec<String> = if text.is_empty() {
            vec![String::new()]
        } else {
            text.lines().map(|l| l.to_string()).collect()
        };

        Self::from_lines(lines)
    }

    fn from_lines(lines: Vec<String>) -> Self {
        let mut text_area = TextArea::new(lines);
        text_area.set_cursor_line_style(Style::default());

        Self {
            focused_zone: 0,
            focused_button: 0,
            text_area,
            dialog_area: Rect::default(),
            text_area_rect: Rect::default(),
            save_button_area: Rect::default(),
            cancel_button_area: Rect::default(),
            reset_button_area: Rect::default(),
            template: None,
            hover: HoverState::default(),
        }
    }

    pub fn template(
        criterion: &str,
        current: Option<String>,
        variables: Vec<String>,
        sample: Option<(String, BTreeMap<String, String>)>,
    ) -> Self {
        let text = current
            .as_deref()
            .unwrap_or_else(|| sample.as_ref().map_or("", |s| s.0.as_str()));
        let mut dialog = Self::from_lines(text.split('\n').map(str::to_string).collect());
        dialog.template = Some(Template {
            title: format!(" Edit Prompt Template · {} ", plain_line(criterion)),
            variables: plain_line(
                &variables
                    .iter()
                    .map(|v| format!("{{{v}}}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            sample,
            provider_default: current.is_none(),
        });
        dialog
    }

    fn mark_template_edited(&mut self) {
        if let Some(template) = &mut self.template {
            let published = template.sample.as_ref().map_or("", |s| s.0.as_str());
            if template.provider_default
                && !self
                    .text_area
                    .lines()
                    .iter()
                    .map(String::as_str)
                    .eq(published.split('\n'))
            {
                template.provider_default = false;
            }
        }
    }

    fn preview(&self) -> String {
        let Some(template) = &self.template else {
            return String::new();
        };
        let text = self.get_text();
        let prompt = if !template.provider_default && text.trim().is_empty() {
            String::new()
        } else if let Some((published, variables)) = &template.sample {
            if template.provider_default {
                published.clone()
            } else {
                crate::plugin::suggestions::expand_prompt_template(&text, variables)
                    .unwrap_or_else(|_| "Prompt is too long".into())
            }
        } else {
            return "No sample available".into();
        };
        if prompt.trim().is_empty() {
            "Starts with an empty prompt, so you type the first message".into()
        } else {
            prompt
        }
    }

    fn get_text(&self) -> String {
        self.text_area.lines().join("\n")
    }

    /// Untouched defaults stay dynamic; edited templates preserve exact text.
    fn submission(&self) -> DialogResult<Option<String>> {
        if self.template.as_ref().is_some_and(|t| t.provider_default) {
            return DialogResult::Submit(None);
        }
        let text = self.get_text();
        DialogResult::Submit((self.template.is_some() || !text.trim().is_empty()).then_some(text))
    }

    /// Buttons act like Enter; a text-area click focuses it. `None` outside.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<Option<String>>> {
        let pos = Position::from((col, row));
        if self.save_button_area.contains(pos) {
            return Some(self.submission());
        }
        if self.cancel_button_area.contains(pos) {
            return Some(DialogResult::Cancel);
        }
        if self.template.is_some() && self.reset_button_area.contains(pos) {
            return Some(DialogResult::Submit(None));
        }
        if self.text_area_rect.contains(pos) {
            self.focused_zone = 0;
        }
        self.dialog_area
            .contains(pos)
            .then_some(DialogResult::Continue)
    }

    /// Highlight the button under the cursor. True when the highlight changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.hover.update(
            col,
            row,
            &[
                self.save_button_area,
                self.cancel_button_area,
                self.reset_button_area,
            ],
        )
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<Option<String>> {
        match key.code {
            KeyCode::Esc => DialogResult::Cancel,

            KeyCode::Tab | KeyCode::BackTab => {
                self.focused_zone = if self.focused_zone == 0 { 1 } else { 0 };
                DialogResult::Continue
            }

            KeyCode::Enter if self.focused_zone == 1 => match self.focused_button {
                0 => self.submission(),
                2 if self.template.is_some() => DialogResult::Submit(None),
                _ => DialogResult::Cancel,
            },

            KeyCode::Left if self.focused_zone == 1 => {
                self.focused_button = self.focused_button.saturating_sub(1);
                DialogResult::Continue
            }
            KeyCode::Right if self.focused_zone == 1 => {
                self.focused_button =
                    (self.focused_button + 1).min(if self.template.is_some() { 2 } else { 1 });
                DialogResult::Continue
            }

            _ if self.focused_zone == 0 => {
                self.text_area.input(key);
                self.mark_template_edited();
                DialogResult::Continue
            }

            _ => DialogResult::Continue,
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.focused_zone == 0 {
            self.text_area.insert_str(text);
            self.mark_template_edited();
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_width = (area.width * 70 / 100).max(40).min(area.width);
        let dialog_height = (area.height * 60 / 100)
            .max(if self.template.is_some() { 12 } else { 10 })
            .min(area.height);
        let title = self
            .template
            .as_ref()
            .map_or(" Edit Custom Instruction ", |t| t.title.as_str());
        let block = super::dialog_block(title, theme);
        let (dialog_area, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);
        self.dialog_area = dialog_area;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3), // Text area
                Constraint::Length(if self.template.is_some() { 2 } else { 0 }),
                Constraint::Length(3), // Button row
                Constraint::Length(1), // Hint bar
            ])
            .split(inner);
        self.text_area_rect = chunks[0];

        let textarea_border_color = if self.focused_zone == 0 {
            theme.accent
        } else {
            theme.border
        };
        let textarea_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(textarea_border_color));
        let textarea_inner = textarea_block.inner(chunks[0]);

        let mut text_area_clone = self.text_area.clone();
        text_area_clone.set_block(textarea_block);
        text_area_clone.set_style(Style::default().fg(theme.text));
        if self.focused_zone == 0 {
            text_area_clone
                .set_cursor_style(Style::default().fg(theme.background).bg(theme.accent));
        } else {
            text_area_clone.set_cursor_style(Style::default());
        }

        frame.render_widget(&text_area_clone, chunks[0]);
        if self.focused_zone == 0 && textarea_inner.width > 0 && textarea_inner.height > 0 {
            let cursor = text_area_clone.screen_cursor();
            let max_x = textarea_inner
                .x
                .saturating_add(textarea_inner.width.saturating_sub(1));
            let max_y = textarea_inner
                .y
                .saturating_add(textarea_inner.height.saturating_sub(1));
            let cursor_x = textarea_inner
                .x
                .saturating_add(cursor.col as u16)
                .min(max_x);
            let cursor_y = textarea_inner
                .y
                .saturating_add(cursor.row as u16)
                .min(max_y);
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }

        if let Some(template) = &self.template {
            frame.render_widget(
                Paragraph::new(format!(
                    "Variables: {}\nPreview: {}",
                    template.variables,
                    plain_line(&self.preview()),
                )),
                chunks[1],
            );
        }
        let button_area = chunks[2];
        let button_layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Fill(1),
                Constraint::Length(10),
                Constraint::Length(2),
                Constraint::Length(10),
                Constraint::Length(if self.template.is_some() { 2 } else { 0 }),
                Constraint::Length(if self.template.is_some() { 10 } else { 0 }),
                Constraint::Fill(1),
            ])
            .split(Rect {
                x: button_area.x,
                y: button_area.y + 1,
                width: button_area.width,
                height: 1,
            });

        self.save_button_area = button_layout[1];
        self.cancel_button_area = button_layout[3];
        self.reset_button_area = button_layout[5];

        let save_style = if self.focused_zone == 1 && self.focused_button == 0 {
            Style::default()
                .fg(theme.background)
                .bg(theme.accent)
                .bold()
        } else {
            Style::default().fg(theme.text)
        };

        let cancel_style = if self.focused_zone == 1 && self.focused_button == 1 {
            Style::default().fg(theme.background).bg(theme.error).bold()
        } else {
            Style::default().fg(theme.text)
        };

        frame.render_widget(
            Paragraph::new("  Save  ")
                .style(save_style)
                .alignment(Alignment::Center),
            button_layout[1],
        );
        frame.render_widget(
            Paragraph::new(" Cancel ")
                .style(cancel_style)
                .alignment(Alignment::Center),
            button_layout[3],
        );
        if self.template.is_some() {
            let style = if self.focused_zone == 1 && self.focused_button == 2 {
                Style::default()
                    .fg(theme.background)
                    .bg(theme.accent)
                    .bold()
            } else {
                Style::default().fg(theme.text)
            };
            frame.render_widget(
                Paragraph::new(" Reset ")
                    .style(style)
                    .alignment(Alignment::Center),
                self.reset_button_area,
            );
        }
        // The focused button keeps its filled style; hover tints only the other.
        let focused = (self.focused_zone == 1).then(|| button_layout[1 + 2 * self.focused_button]);
        if let Some(rect) = self
            .hover
            .current_in(&[
                self.save_button_area,
                self.cancel_button_area,
                self.reset_button_area,
            ])
            .filter(|r| Some(*r) != focused)
        {
            paint_hover_bg(frame, rect, theme.selection);
        }

        let hint = Line::from(vec![
            Span::styled("Tab", Style::default().fg(theme.hint)),
            Span::raw(" switch focus  "),
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::raw(" edit/confirm  "),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::raw(" cancel"),
        ]);
        frame.render_widget(Paragraph::new(hint), chunks[3]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    #[test]
    fn template_outcomes_and_preview() {
        let sample = || {
            Some((
                "Hi {name}\n".into(),
                BTreeMap::from([("name".into(), "Ada".into())]),
            ))
        };
        for (initial, button, expected) in [
            (Some(""), 0, DialogResult::Submit(Some(String::new()))),
            (Some(" \n"), 0, DialogResult::Submit(Some(" \n".into()))),
            (None, 0, DialogResult::Submit(None)),
            (Some(""), 2, DialogResult::Submit(None)),
            (Some(""), 1, DialogResult::Cancel),
        ] {
            let mut dialog = CustomInstructionDialog::template(
                "review",
                initial.map(str::to_string),
                vec!["name".into()],
                sample(),
            );
            if initial.is_none() {
                assert_eq!(dialog.preview(), "Hi {name}\n");
            } else {
                assert_eq!(
                    dialog.preview(),
                    "Starts with an empty prompt, so you type the first message"
                );
            }
            dialog.handle_key(key(KeyCode::Tab));
            for _ in 0..button {
                dialog.handle_key(key(KeyCode::Right));
            }
            assert_eq!(dialog.handle_key(key(KeyCode::Enter)), expected);
        }
        let mut dialog = CustomInstructionDialog::template("review", None, vec![], sample());
        dialog.handle_paste("Hello ");
        assert_eq!(dialog.preview(), "Hello Hi Ada\n");
    }

    #[test]
    fn key_outcomes() {
        let submit = |t: &str| DialogResult::Submit(Some(t.to_string()));
        // (initial text, zone, button, key, outcome). Blank text submits None.
        let cases = [
            (None, 0, 0, KeyCode::Esc, DialogResult::Cancel),
            (None, 1, 0, KeyCode::Esc, DialogResult::Cancel),
            (None, 0, 0, KeyCode::Enter, DialogResult::Continue),
            (Some("test text"), 1, 0, KeyCode::Enter, submit("test text")),
            (
                Some("test text"),
                1,
                1,
                KeyCode::Enter,
                DialogResult::Cancel,
            ),
            (None, 1, 0, KeyCode::Enter, DialogResult::Submit(None)),
            (
                Some("   \n  "),
                1,
                0,
                KeyCode::Enter,
                DialogResult::Submit(None),
            ),
        ];
        for (initial, zone, button, code, want) in cases {
            let mut dialog = CustomInstructionDialog::new(initial.map(str::to_string));
            dialog.focused_zone = zone;
            dialog.focused_button = button;
            assert_eq!(
                dialog.handle_key(key(code)),
                want,
                "{initial:?} zone {zone} button {button} {code:?}"
            );
        }
    }
}
