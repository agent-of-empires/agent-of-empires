//! First-use offer to install an agent's companion extension.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::plugin::companion_extension::Extension;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::components::text::wrapped_line_count;
use crate::tui::styles::Theme;

pub struct ExtensionInstallDialog {
    extension: Extension,
    paths: Vec<String>,
    selected: bool, // true = Install, false = Skip
    is_update: bool,
    scroll_offset: u16,
    /// Rows the question and file list occupy once wrapped, so scrolling
    /// reaches the last one at any width.
    content_rows: u16,
    install_button_area: Rect,
    skip_button_area: Rect,
    /// The hovered button. Visual only; never changes `selected`.
    hover: HoverState,
}

impl ExtensionInstallDialog {
    pub fn new(extension: &Extension, is_update: bool) -> Self {
        Self {
            paths: extension
                .files
                .iter()
                .map(|file| extension.host_path(&file.target).display().to_string())
                .collect(),
            extension: extension.clone(),
            selected: true,
            is_update,
            scroll_offset: 0,
            content_rows: 0,
            install_button_area: Rect::default(),
            skip_button_area: Rect::default(),
            hover: HoverState::default(),
        }
    }

    /// The extension this dialog answers for.
    pub fn extension(&self) -> &Extension {
        &self.extension
    }

    /// True when AoE offers to replace an older version it installed.
    pub fn is_update(&self) -> bool {
        self.is_update
    }

    pub fn handle_click(&self, col: u16, row: u16) -> Option<DialogResult<bool>> {
        let pos = ratatui::layout::Position::from((col, row));
        if self.install_button_area.contains(pos) {
            return Some(DialogResult::Submit(true));
        }
        if self.skip_button_area.contains(pos) {
            return Some(DialogResult::Cancel);
        }
        None
    }

    /// Highlight the button under the cursor without changing the selection.
    /// True when the highlight changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.hover
            .update(col, row, &[self.install_button_area, self.skip_button_area])
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<bool> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => DialogResult::Cancel,
            KeyCode::Char('y') | KeyCode::Char('Y') => DialogResult::Submit(true),
            KeyCode::Enter => {
                if self.selected {
                    DialogResult::Submit(true)
                } else {
                    DialogResult::Cancel
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.selected = true;
                DialogResult::Continue
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.selected = false;
                DialogResult::Continue
            }
            KeyCode::Tab => {
                self.selected = !self.selected;
                DialogResult::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
                DialogResult::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.scroll_offset + 1 < self.content_rows {
                    self.scroll_offset += 1;
                }
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    /// The question and file list, in source lines. Wrapping happens at render
    /// time so a narrow dialog wraps rather than clips.
    fn build_content_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.is_update {
            lines.push(Line::from(format!(
                "The plugin for {} ships a new version of its companion extension. \
                 Update it for this machine?",
                self.extension.display_name
            )));
        } else {
            lines.push(Line::from(format!(
                "The plugin for {} ships an extension that runs inside the agent. \
                 Install it for this machine?",
                self.extension.display_name
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Files AoE writes:",
            Style::default().bold(),
        )));
        for path in &self.paths {
            lines.push(Line::from(format!("  {path}")));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(
            "AoE records these files and replaces or removes only those it wrote. \
             A file it did not install stays exactly as it is.",
        ));
        lines.push(Line::from(""));
        lines.push(Line::from(
            "The extension runs inside the agent, so it can read what the agent sees, \
             including prompts. Skipping it changes nothing else, and AoE does not ask \
             again for this agent.",
        ));
        lines
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let content_lines = self.build_content_lines();
        let height = content_lines.len() as u16 + 9;

        let dialog_width = 68.min(area.width.saturating_sub(4));
        let dialog_height = height.min(area.height.saturating_sub(4));
        let title = format!(" {} Companion Extension ", self.extension.display_name);
        let block = super::toned_dialog_block(title, theme.accent, theme.accent);
        let (_, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),    // question and files, scrollable
                Constraint::Length(2), // buttons
            ])
            .split(inner);

        let width = chunks[0].width.max(1);
        self.content_rows = content_lines
            .iter()
            .map(|line| wrapped_line_count(line, width))
            .sum::<usize>() as u16;
        if self.scroll_offset >= self.content_rows {
            self.scroll_offset = self.content_rows.saturating_sub(1);
        }
        let content_paragraph = Paragraph::new(content_lines)
            .style(Style::default().fg(theme.dimmed))
            .wrap(Wrap { trim: true })
            .scroll((self.scroll_offset, 0));
        frame.render_widget(content_paragraph, chunks[0]);

        let install_style = if self.selected {
            Style::default().fg(theme.running).bold()
        } else {
            Style::default().fg(theme.dimmed)
        };
        let skip_style = if !self.selected {
            Style::default().fg(theme.accent).bold()
        } else {
            Style::default().fg(theme.dimmed)
        };

        let install_label = if self.is_update {
            "[Update (y)]"
        } else {
            "[Install (y)]"
        };
        let skip_label = "[Skip (Esc)]";
        let gap: u16 = 4;
        let prefix: u16 = 2;
        let install_w = install_label.chars().count() as u16;
        let skip_w = skip_label.chars().count() as u16;
        let total = prefix + install_w + gap + skip_w;
        let button_area = chunks[1];
        if button_area.width >= total {
            let left_pad = (button_area.width - total) / 2;
            let install_x = button_area.x + left_pad + prefix;
            let skip_x = install_x + install_w + gap;
            self.install_button_area = Rect::new(install_x, button_area.y, install_w, 1);
            self.skip_button_area = Rect::new(skip_x, button_area.y, skip_w, 1);
            let buttons = Line::from(vec![
                Span::raw("  "),
                Span::styled(install_label, install_style),
                Span::raw("    "),
                Span::styled(skip_label, skip_style),
            ]);
            frame.render_widget(
                Paragraph::new(buttons).alignment(Alignment::Center),
                Rect::new(button_area.x, button_area.y, button_area.width, 1),
            );
        } else {
            // Too narrow for one row: stack the actions so both stay visible and
            // clickable.
            self.install_button_area = Rect::new(button_area.x, button_area.y, install_w, 1);
            self.skip_button_area = Rect::new(button_area.x, button_area.y + 1, skip_w, 1);
            for (label, style, row) in [
                (install_label, install_style, button_area.y),
                (skip_label, skip_style, button_area.y + 1),
            ] {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(label, style)))
                        .alignment(Alignment::Center),
                    Rect::new(button_area.x, row, button_area.width, 1),
                );
            }
            self.install_button_area = Rect::new(
                button_area.x + button_area.width.saturating_sub(install_w) / 2,
                button_area.y,
                install_w,
                1,
            );
            self.skip_button_area = Rect::new(
                button_area.x + button_area.width.saturating_sub(skip_w) / 2,
                button_area.y + 1,
                skip_w,
                1,
            );
        }

        if let Some(rect) = self
            .hover
            .current_in(&[self.install_button_area, self.skip_button_area])
        {
            paint_hover_bg(frame, rect, theme.selection);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::companion_extension::ExtensionFile;
    use crate::tui::dialogs::test_keys::key;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::path::PathBuf;

    fn dialog() -> ExtensionInstallDialog {
        dialog_with(false)
    }

    fn dialog_with(is_update: bool) -> ExtensionInstallDialog {
        ExtensionInstallDialog::new(
            &Extension {
                plugin_id: "acme.omp".to_string(),
                plugin_version: "1.0.0".to_string(),
                tool: "omp".to_string(),
                display_name: "OMP".to_string(),
                plugin_dir: PathBuf::from("/plugins/acme.omp"),
                config_dir: PathBuf::from("/home/user/.omp/agent"),
                files: vec![ExtensionFile {
                    source: "extension/aoe-status.js".to_string(),
                    target: "extensions/aoe-status.js".to_string(),
                }],
            },
            is_update,
        )
    }

    fn render_at(dialog: &mut ExtensionInstallDialog, width: u16, height: u16) -> Buffer {
        let theme = crate::tui::styles::load_theme("empire");
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buffer: &Buffer) -> String {
        buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    #[test]
    fn the_accept_and_skip_keys_decide_the_dialog() {
        assert!(dialog().selected, "Install is focused by default");
        assert!(matches!(
            dialog().handle_key(key(KeyCode::Char('y'))),
            DialogResult::Submit(true)
        ));
        for code in [KeyCode::Char('n'), KeyCode::Esc] {
            assert!(
                matches!(dialog().handle_key(key(code)), DialogResult::Cancel),
                "{code:?}"
            );
        }
        let mut dialog = dialog();
        dialog.handle_key(key(KeyCode::Tab));
        assert!(!dialog.selected);
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn the_offer_names_every_file_aoe_would_write() {
        let dialog = dialog();
        let text = dialog
            .build_content_lines()
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("/home/user/.omp/agent/extensions/aoe-status.js"),
            "{text}"
        );
        assert!(text.contains("stays exactly as it is"), "{text}");
    }

    #[test]
    fn an_update_offer_answers_for_the_new_version() {
        let mut dialog = dialog_with(true);
        assert!(dialog.is_update());
        let header = dialog.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(header, DialogResult::Submit(true)));
        let text = dialog
            .build_content_lines()
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("new version"), "{text}");
        assert!(text.contains("stays exactly as it is"), "{text}");
    }

    #[test]
    fn hover_highlights_a_button_without_changing_the_selection() {
        let mut dialog = dialog();
        dialog.install_button_area = Rect::new(2, 5, 13, 1);
        dialog.skip_button_area = Rect::new(20, 5, 11, 1);
        assert!(dialog.handle_hover(3, 5));
        assert_eq!(dialog.hover.current(), Some(dialog.install_button_area));
        assert!(dialog.selected);
        assert!(dialog.handle_hover(21, 5));
        assert_eq!(dialog.hover.current(), Some(dialog.skip_button_area));
        assert!(dialog.selected, "hover must not flip the selection");
    }

    #[test]
    fn a_narrow_dialog_keeps_both_actions_visible_and_clickable() {
        let mut dialog = dialog();
        let buffer = render_at(&mut dialog, 26, 20);
        let drawn = text(&buffer);

        assert!(drawn.contains("[Install (y)]"), "{drawn}");
        assert!(drawn.contains("[Skip (Esc)]"), "{drawn}");
        assert!(!dialog.install_button_area.is_empty());
        assert!(!dialog.skip_button_area.is_empty());
        assert!(
            matches!(
                dialog.handle_click(dialog.skip_button_area.x, dialog.skip_button_area.y),
                Some(DialogResult::Cancel)
            ),
            "the stacked Skip control answers a click"
        );
    }

    #[test]
    fn scrolling_reaches_the_last_wrapped_row() {
        let mut dialog = dialog();
        render_at(&mut dialog, 26, 20);

        let rows = dialog.content_rows;
        assert!(rows > 10, "a 26-column dialog wraps the text: {rows}");
        for _ in 0..40 {
            dialog.handle_key(key(KeyCode::Down));
        }
        assert_eq!(
            dialog.scroll_offset,
            rows - 1,
            "Down stops at the last wrapped row"
        );

        let scrolled = text(&render_at(&mut dialog, 26, 20));
        assert!(
            scrolled.contains("agent."),
            "only the last wrapped row is left, so its tail is reachable: {scrolled}"
        );
    }
}
