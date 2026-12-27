//! Onboarding dialog shown when no AI agents are installed.
//!
//! Displays install instructions for popular agents and offers a re-check
//! button that re-runs detection without restarting AoE.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::new_session::{missing_agent_rows, missing_plugin_agents};
use super::DialogResult;
use crate::plugin::agent_integration::AgentPluginOffer;
use crate::tui::components::hover::{paint_hover_bg, HoverState};
use crate::tui::styles::Theme;

pub enum NoAgentsAction {
    Recheck,
    Quit,
}

pub struct NoAgentsDialog {
    /// true = "Re-check" focused, false = "Quit" focused
    recheck_focused: bool,
    recheck_button_area: Rect,
    quit_button_area: Rect,
    /// The hovered button. Visual only; never changes `recheck_focused`.
    hover: HoverState,
    missing_plugin_agents: Vec<AgentPluginOffer>,
}

impl NoAgentsDialog {
    pub fn new() -> Self {
        Self {
            recheck_focused: true,
            recheck_button_area: Rect::default(),
            quit_button_area: Rect::default(),
            hover: HoverState::default(),
            missing_plugin_agents: missing_plugin_agents(),
        }
    }

    /// Re-reads which plugins are still missing, keeping focus and hover.
    pub fn refresh_offers(&mut self) {
        self.missing_plugin_agents = missing_plugin_agents();
    }

    pub fn handle_click(&self, col: u16, row: u16) -> Option<DialogResult<NoAgentsAction>> {
        let pos = ratatui::layout::Position::from((col, row));
        if self.recheck_button_area.contains(pos) {
            return Some(DialogResult::Submit(NoAgentsAction::Recheck));
        }
        if self.quit_button_area.contains(pos) {
            return Some(DialogResult::Submit(NoAgentsAction::Quit));
        }
        None
    }

    /// Highlight the button under the cursor without changing focus.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        self.hover
            .update(col, row, &[self.recheck_button_area, self.quit_button_area])
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<NoAgentsAction> {
        match key.code {
            KeyCode::Enter => {
                if self.recheck_focused {
                    DialogResult::Submit(NoAgentsAction::Recheck)
                } else {
                    DialogResult::Submit(NoAgentsAction::Quit)
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                DialogResult::Submit(NoAgentsAction::Recheck)
            }
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                DialogResult::Submit(NoAgentsAction::Quit)
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                self.recheck_focused = !self.recheck_focused;
                DialogResult::Continue
            }
            _ => DialogResult::Continue,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block =
            super::toned_dialog_block(" Welcome to Agent of Empires ", theme.accent, theme.accent);
        let width = 70;
        // Border, margin, the two button rows and the blank line above the offers.
        let mut offers: Vec<Line> = missing_agent_rows(
            &self.missing_plugin_agents,
            width.min(area.width).saturating_sub(4) as usize,
            area.height.saturating_sub(7) as usize,
        )
        .into_iter()
        .map(|row| Line::styled(row, Style::default().fg(theme.dimmed)))
        .collect();
        if !offers.is_empty() {
            offers.insert(0, Line::from(""));
        }
        let offer_height = offers.len() as u16;
        let (_, inner) = super::render_dialog_frame(frame, area, width, 20 + offer_height, block);

        // On a short terminal the intro clips first, keeping the offers and buttons.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(offer_height),
                Constraint::Length(2),
            ])
            .split(inner);

        let mut content = vec![
            Line::from(Span::styled(
                "No AI coding agents detected.",
                Style::default().fg(theme.title).bold(),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Before you can create a session, install at least one",
                Style::default().fg(theme.text),
            )),
            Line::from(Span::styled(
                "AI coding agent. AoE manages and orchestrates them.",
                Style::default().fg(theme.text),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Recommended for first-timers:",
                Style::default().fg(theme.hint).italic(),
            )),
            Line::from(""),
        ];
        content.extend(
            ["claude", "codex", "gemini"]
                .into_iter()
                .filter_map(crate::agents::labels_for)
                .map(|(name, hint)| {
                    Line::from(vec![
                        Span::styled(
                            format!("  {name:<14}"),
                            Style::default().fg(theme.title).bold(),
                        ),
                        Span::styled(hint, Style::default().fg(theme.dimmed)),
                    ])
                }),
        );
        content.extend([
            Line::from(""),
            Line::from(Span::styled(
                "Run `aoe agents` for a full list with install commands.",
                Style::default().fg(theme.dimmed),
            )),
        ]);

        let paragraph = Paragraph::new(content).wrap(Wrap { trim: false });
        frame.render_widget(paragraph, chunks[0]);
        frame.render_widget(Paragraph::new(offers), chunks[1]);

        let recheck_style = if self.recheck_focused {
            Style::default().fg(theme.accent).bold()
        } else {
            Style::default().fg(theme.dimmed)
        };
        let quit_style = if !self.recheck_focused {
            Style::default().fg(theme.accent).bold()
        } else {
            Style::default().fg(theme.dimmed)
        };

        let buttons = Line::from(vec![
            Span::styled("[Re-check]", recheck_style),
            Span::raw("    "),
            Span::styled("[Quit]", quit_style),
        ]);

        let button_area = chunks[2];
        // Centered deterministically, so the hit rects line up with the glyphs.
        let recheck_label = "[Re-check]";
        let quit_label = "[Quit]";
        let gap: u16 = 4;
        let total_width =
            recheck_label.chars().count() as u16 + gap + quit_label.chars().count() as u16;
        if button_area.width >= total_width {
            let left_pad = (button_area.width - total_width) / 2;
            let recheck_x = button_area.x + left_pad;
            let recheck_w = recheck_label.chars().count() as u16;
            let quit_x = recheck_x + recheck_w + gap;
            let quit_w = quit_label.chars().count() as u16;
            self.recheck_button_area = Rect::new(recheck_x, button_area.y, recheck_w, 1);
            self.quit_button_area = Rect::new(quit_x, button_area.y, quit_w, 1);
        } else {
            self.recheck_button_area = Rect::default();
            self.quit_button_area = Rect::default();
        }

        frame.render_widget(
            Paragraph::new(vec![
                buttons,
                Line::from(Span::styled(
                    "(install an agent, then press r)",
                    Style::default().fg(theme.dimmed),
                )),
            ])
            .alignment(Alignment::Center),
            button_area,
        );

        if let Some(rect) = self
            .hover
            .current_in(&[self.recheck_button_area, self.quit_button_area])
        {
            paint_hover_bg(frame, rect, theme.selection);
        }
    }
}

impl Default for NoAgentsDialog {
    fn default() -> Self {
        Self::new()
    }
}
