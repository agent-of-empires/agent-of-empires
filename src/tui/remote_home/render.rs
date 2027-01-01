//! Render the remote-home session picker.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use unicode_width::UnicodeWidthStr;

use super::RemoteHomeState;
use crate::plugin::ui_state::Tone;
use crate::tui::components::text::wrapped_line_count;
use crate::tui::components::{fixed_width, truncate_to_width};
use crate::tui::plugin_ui;
use crate::tui::styles::{has_min_contrast, Theme};

const SELECTED_ROW_CONTRAST_RATIO: f32 = 3.0;

/// Widest a plugin's `row-column` cell may grow, in terminal cells, so a chatty
/// plugin cannot push the project path off the row. Matches the title column's
/// budget.
const ROW_COLUMN_MAX_WIDTH: usize = 24;
const TITLE_WIDTH: usize = 24;
const STATUS_WIDTH: usize = 10;
const ROW_PREFIX_WIDTH: usize = 2 + 1 + TITLE_WIDTH + 2 + STATUS_WIDTH + 2;
const PATH_GAP_WIDTH: usize = 2;

/// One plugin's `row-column` text plus the tone to paint it in.
type RowColumnCell = (String, Option<Tone>, usize);

/// A session's cells and the display width they occupy together.
type MeasuredCells = (Vec<RowColumnCell>, usize);

fn row_column_cells_with_budget(
    state: &RemoteHomeState,
    session_id: &str,
    mut budget: usize,
) -> MeasuredCells {
    let mut width = 0;
    let mut cells = Vec::new();
    for (_, text, tone, presentation) in
        plugin_ui::session_row_statuses(&state.plugin_ui, session_id)
    {
        let gap = if cells.is_empty() {
            0
        } else {
            presentation.separator_width()
        };
        // Needs room for the gap plus at least one cell of text, else the
        // remaining plugins are dropped rather than rendered as a bare gap.
        if budget <= gap {
            break;
        }
        let text = truncate_to_width(text, budget - gap);
        // Clamp rather than trust the helper: if it ever hands back more cells
        // than it was given, `budget -= gap + len` would underflow (panic in a
        // debug build) or wrap the budget wide open, voiding the cap this loop
        // exists to enforce.
        let len = UnicodeWidthStr::width(text.as_str()).min(budget - gap);
        width += gap + len;
        budget -= gap + len;
        cells.push((text, tone, gap));
    }
    (cells, width)
}

fn selected_row_style(style: Style, theme: &Theme) -> Style {
    let Some(fg) = style.fg else {
        return style.fg(theme.text);
    };
    if has_min_contrast(fg, theme.session_selection, SELECTED_ROW_CONTRAST_RATIO) {
        style
    } else {
        style.fg(theme.text)
    }
}

pub fn render(frame: &mut Frame, area: Rect, theme: &Theme, state: &RemoteHomeState) {
    let notice_lines: Vec<_> = [
        state.cleanup_result(),
        state
            .selected()
            .and_then(|session| session.cleanup_guidance()),
    ]
    .into_iter()
    .flatten()
    .map(Line::from)
    .collect();
    let notice_height = notice_lines
        .iter()
        .map(|line| wrapped_line_count(line, area.width))
        .sum::<usize>()
        .min(usize::from(area.height.saturating_sub(5))) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(notice_height),
            Constraint::Length(2),
        ])
        .split(area);
    render_header(frame, chunks[0], theme);
    render_list(frame, chunks[1], theme, state);
    if notice_height > 0 {
        frame.render_widget(
            Paragraph::new(notice_lines)
                .style(Style::default().fg(theme.hint))
                .wrap(Wrap { trim: true }),
            chunks[2],
        );
    }
    render_footer(frame, chunks[3], theme, state);
}

fn render_header(frame: &mut Frame, area: Rect, theme: &Theme) {
    let spans = vec![Span::styled(
        " Remote sessions ",
        Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD),
    )];
    let block = Block::default().borders(Borders::BOTTOM);
    let para = Paragraph::new(Line::from(spans)).block(block);
    frame.render_widget(para, area);
}

fn render_list(frame: &mut Frame, area: Rect, theme: &Theme, state: &RemoteHomeState) {
    if let Some(err) = &state.last_error {
        let para = Paragraph::new(format!(
            "Could not reach daemon:\n\n{}\n\nPress r to retry, q to quit.",
            err
        ))
        .style(Style::default().fg(theme.error));
        frame.render_widget(para, area);
        return;
    }
    if state.loading && state.sessions.is_empty() {
        let para =
            Paragraph::new("loading remote agent sessions…").style(Style::default().fg(theme.hint));
        frame.render_widget(para, area);
        return;
    }
    if state.sessions.is_empty() {
        let para = Paragraph::new(
            "No structured view sessions on this daemon.

Press r to refresh, q to quit.",
        )
        .style(Style::default().fg(theme.hint));
        frame.render_widget(para, area);
        return;
    }
    // Measure every row's plugin cells first so they all pad to one width.
    let lane_budget = usize::from(area.width)
        .saturating_sub(ROW_PREFIX_WIDTH + PATH_GAP_WIDTH + 1)
        .min(ROW_COLUMN_MAX_WIDTH);
    let plugin_cells: Vec<MeasuredCells> = state
        .sessions
        .iter()
        .map(|s| row_column_cells_with_budget(state, &s.id, lane_budget))
        .collect();
    let plugin_width = plugin_cells.iter().map(|(_, w)| *w).max().unwrap_or(0);
    let items: Vec<ListItem> = state
        .sessions
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let is_selected = idx == state.cursor;
            let title_style = Style::default().add_modifier(Modifier::BOLD);
            let status_style = Style::default().fg(theme.hint);
            let path_style = Style::default().fg(theme.dimmed);
            let readable = |style: Style| {
                if is_selected {
                    selected_row_style(style, theme)
                } else {
                    style
                }
            };
            let mut spans = vec![
                Span::styled(
                    format!(" {}  ", fixed_width(&s.title, TITLE_WIDTH)),
                    readable(title_style),
                ),
                Span::styled(
                    format!("{}  ", fixed_width(&s.status, STATUS_WIDTH)),
                    readable(status_style),
                ),
            ];
            if plugin_width > 0 {
                let (cells, width) = &plugin_cells[idx];
                spans.push(Span::raw(" ".repeat(plugin_width - width)));
                for (text, tone, gap) in cells {
                    spans.push(Span::raw(" ".repeat(*gap)));
                    spans.push(Span::styled(
                        text.clone(),
                        readable(plugin_ui::tone_style(*tone, theme)),
                    ));
                }
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(s.project_path.clone(), readable(path_style)));
            ListItem::new(Line::from(spans))
        })
        .collect();
    let list = List::new(items)
        .block(Block::default())
        .highlight_style(
            Style::default()
                .bg(theme.session_selection)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    let mut list_state = ListState::default();
    list_state.select(Some(
        state.cursor.min(state.sessions.len().saturating_sub(1)),
    ));
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_footer(frame: &mut Frame, area: Rect, theme: &Theme, state: &RemoteHomeState) {
    let mut spans: Vec<Span> = Vec::new();
    if let Some(text) = &state.status_text {
        spans.push(Span::styled(
            format!(" {text} · "),
            Style::default().fg(theme.hint),
        ));
    }
    let action = match state.selected() {
        Some(session) if session.retryable_cleanup().is_some() => " · c=retry cleanup",
        Some(session) if session.sandbox_cleanup.is_some() => "",
        _ => " · Enter=open",
    };
    spans.push(Span::styled(
        format!(" j/k=navigate{action} · r=refresh · q=quit "),
        Style::default().fg(theme.hint),
    ));
    if !plugin_ui::sort_specs(&state.plugin_ui).is_empty() {
        let mode = match state.active_sort_spec() {
            Some(s) => format!("{} {}", s.label, if s.descending { "↓" } else { "↑" }),
            None => "title".to_string(),
        };
        spans.push(Span::styled(
            format!("· s=sort ({mode}) "),
            Style::default().fg(theme.hint),
        ));
    }
    let block = Block::default().borders(Borders::TOP);
    let para = Paragraph::new(Line::from(spans)).block(block);
    frame.render_widget(para, area);
}
