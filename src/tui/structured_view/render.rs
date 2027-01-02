//! Structured view render: transcript, approval shelf, queue, composer, and
//! status line, with pickers floating above the composer.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};
use ratatui::Frame;
use similar::{ChangeTag, TextDiff};

use aoe_plugin_api::UiSlot;

use ansi_to_tui::IntoText;
use rattles::presets::prelude as spinners;

use super::input::{Focus, Intent, PAGE_SCROLL_LINES};
use super::reducer::{
    AcpTranscript, NoteKind, PendingApproval, ToolCallRow, ToolCompletion, ToolOutcome,
};
use super::state::{
    FileIndex, PickerKind, PickerTarget, ScrollAnchor, StructuredViewState, TranscriptTextCache,
    ViewLayout,
};
use crate::acp::approvals::{tool_target, ToolTarget, CMD_KEYS, PATH_KEYS};
use crate::acp::session_paths::{relative_display_path, SessionPathRoots};
use crate::acp::state::{
    AuthStatusKind, IntegrationLostReason, PromptHandoffOutcome, SessionUsage, SubagentRecord,
    SubagentState, ToolOutputBlock,
};
use crate::acp::transcript::{TranscriptRow, TranscriptRowKind};
use crate::tui::components::hover::paint_hover_bg;
use crate::tui::components::text::truncate_to_width;
use crate::tui::message_time::MessageClock;
use crate::tui::plugin_ui;
use crate::tui::styles::Theme;

/// Render the view into `area`. `active` is false for an embedded preview,
/// which shows no caret. Returns the transcript geometry for drag-select.
pub fn render(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    strict_hotkeys: bool,
    dashboard_available: bool,
) -> TranscriptGeometry {
    let layout = compute_layout(area, state);
    // Keep the previous window start so hover cannot scroll rows away.
    let prev_picker = state.mouse_targets.take().picker;

    if let Some(recovery) = state.transcript.recovery.as_ref() {
        crate::tui::components::preview::render_session_recovery(
            frame,
            layout.recovery,
            recovery,
            state.transcript.recovery_current && state.ws.is_some(),
            theme,
        );
    }
    let geometry = render_transcript(
        frame,
        layout.transcript,
        theme,
        state,
        active,
        dashboard_available,
    );
    render_status(
        frame,
        layout.status,
        theme,
        state,
        active,
        dashboard_available,
    );
    if layout.approval.height > 0 {
        render_approval_shelf(
            frame,
            layout.approval,
            theme,
            state,
            active,
            strict_hotkeys,
            dashboard_available,
        );
    }
    // After the approval shelf, which replaces the button list wholesale.
    if layout.notices.height > 0 {
        let close = render_notices(frame, layout.notices, theme, state);
        state.mouse_targets.borrow_mut().buttons.extend(close);
    }
    if layout.queue.height > 0 {
        render_queue(
            frame,
            layout.queue,
            theme,
            state,
            active,
            dashboard_available,
        );
    }
    render_composer(
        frame,
        layout.composer,
        theme,
        state,
        active,
        dashboard_available,
    );
    // Pickers float above the bottom-anchored composer. The choice picker owns
    // the navigation keys while open, so it wins the pixels too. The Home
    // preview takes no keys, so its composer names the Web dashboard instead
    // of painting the option menu.
    let prev_first = |kind| {
        prev_picker
            .filter(|p: &PickerTarget| p.kind == kind)
            .map_or(0, |p| p.first)
    };
    if state.choice.is_some() && active {
        let first = prev_first(PickerKind::Choice);
        render_choice_picker(frame, layout.composer, theme, state, first);
    } else if matches!(state.focus, Focus::Composer) && state.slash_picker_open() {
        let first = prev_first(PickerKind::Slash);
        render_slash_picker(frame, layout.composer, theme, state, first);
    } else if matches!(state.focus, Focus::Composer) && state.mention.is_some() {
        let first = prev_first(PickerKind::Mention);
        render_mention_picker(frame, layout.composer, theme, state, first);
    }
    // The plugin pane is a modal overlay; an open choice picker still owns the
    // navigation keys, so it must stay visible on top.
    if matches!(state.focus, Focus::Pane) && state.choice.is_none() {
        render_pane_panel(frame, area, theme, state);
    }
    geometry
}

/// Permission mode / elicitation answer / plugin-link picker.
fn render_choice_picker(
    frame: &mut Frame,
    composer_area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    prev_first: usize,
) {
    let Some(picker) = &state.choice else {
        return;
    };
    // Body width inside the popup: its border and horizontal padding.
    let body_width = composer_area.width.saturating_sub(4);
    // Rows the popup can paint above the composer, less its two borders.
    let budget = (composer_area.y as usize).saturating_sub(2);
    // The detail block is reserved at its fullest across the open options, so
    // moving to another option cannot resize the popup and slide the rows out
    // from under the pointer.
    let detail_rows = picker
        .details
        .iter()
        .flatten()
        .map(|detail| detail_row_count(detail, body_width))
        .max()
        .unwrap_or(0)
        .min(CHOICE_DETAIL_MAX_ROWS)
        .min(budget.saturating_sub(1));
    // The answers come first: context is what gets dropped on a short terminal,
    // never the option the user is about to accept.
    let (first, mut lines) = window_rows(
        composer_area,
        budget.saturating_sub(detail_rows).min(8),
        picker.selected,
        prev_first,
        &picker.options,
        |(_, label)| vec![label.clone()],
    );
    let rows = lines.len();
    let free_rows = budget.saturating_sub(rows + detail_rows);
    // A link is shown whole: cutting it would hide what the user is approving.
    let context_cap = if matches!(
        picker.purpose,
        super::state::ChoicePurpose::ElicitationUrl { .. }
    ) {
        free_rows
    } else {
        CHOICE_CONTEXT_MAX_ROWS.min(free_rows)
    };
    let link = match &picker.purpose {
        super::state::ChoicePurpose::ElicitationUrl { url, .. } => Some(url.as_str()),
        _ => None,
    };
    let mut link_clipped = false;
    let context_rows = if link.is_some() || picker.context.is_some() {
        let style = Style::default().fg(theme.hint);
        let mut wrapped = Vec::new();
        // Only the link's own rows decide whether it fits.
        if let Some(url) = link {
            wrap_line_into(
                Line::styled(url.to_string(), style),
                body_width,
                &mut wrapped,
            );
        }
        let url_rows = wrapped.len();
        link_clipped = url_rows > context_cap;
        if link_clipped {
            cap_rows(&mut wrapped, context_cap, style);
        } else if let Some(context) = picker.context.as_deref() {
            let mut message = Vec::new();
            for text in context.lines() {
                wrap_line_into(
                    Line::styled(text.to_string(), style),
                    body_width,
                    &mut message,
                );
            }
            cap_rows(&mut message, context_cap - url_rows, style);
            wrapped.extend(message);
        }
        if link_clipped && context_cap > 0 {
            wrapped.pop();
            wrapped.push(Line::styled(
                LINK_CLIPPED_HINT,
                Style::default().fg(theme.error),
            ));
        }
        let count = wrapped.len() as u16;
        lines.splice(0..0, wrapped);
        count
    } else {
        0
    };
    state.link_clipped.set(link_clipped);
    if link_clipped {
        // Open stays visible but cannot be accepted until the link fits.
        for (offset, line) in lines.iter_mut().skip(context_rows as usize).enumerate() {
            if picker
                .options
                .get(first + offset)
                .is_some_and(|(v, _)| v == super::URL_OPEN)
            {
                line.style = Style::default().fg(theme.dimmed);
                line.spans
                    .iter_mut()
                    .for_each(|span| span.style = span.style.fg(theme.dimmed));
            }
        }
    }
    // The highlighted option carries its own detail, so the answer being
    // considered reads in full without opening the web form.
    let detail_style = Style::default()
        .fg(theme.dimmed)
        .add_modifier(Modifier::ITALIC);
    let mut detail = Vec::new();
    if let Some(Some(text)) = picker.details.get(picker.selected) {
        push_detail_rows(text, body_width, detail_style, &mut detail);
    }
    // Capped at the reserved height rather than the constant, so a short
    // terminal ends on the marker instead of dropping rows silently.
    cap_rows(&mut detail, detail_rows, detail_style);
    // Padded to the reserved height so the option rows keep their position.
    detail.resize(detail_rows, Line::default());
    lines.extend(detail);
    let accepts_choice = state.can_accept_choice();
    let title = if accepts_choice {
        picker.title.clone()
    } else {
        " The agent is not ready for an answer · Esc dismiss ".into()
    };
    let drawn = render_popup_above(frame, composer_area, theme, title, lines);
    if accepts_choice {
        record_picker(state, PickerKind::Choice, drawn, first, rows, context_rows);
    }
}

pub(super) const LINK_CLIPPED_HINT: &str =
    "Terminal too small to show the full link. Enlarge it to open.";

/// Rows `detail` takes at `width`, counted the way it is painted.
fn detail_row_count(detail: &str, width: u16) -> usize {
    let style = Style::default().add_modifier(Modifier::ITALIC);
    let mut wrapped = Vec::new();
    push_detail_rows(detail, width, style, &mut wrapped);
    wrapped.len()
}

/// Wrap one option's detail into `rows`: the bullet opens the first source line
/// and later lines align under the text.
fn push_detail_rows(detail: &str, width: u16, style: Style, rows: &mut Vec<Line<'static>>) {
    for (index, line) in detail.lines().enumerate() {
        let prefix = if index == 0 { "· " } else { "  " };
        wrap_line_into(Line::styled(format!("{prefix}{line}"), style), width, rows);
    }
}

/// Context rows a choice picker shows above its options, and detail rows it
/// shows under them, so a long question never hides the answers themselves.
const CHOICE_CONTEXT_MAX_ROWS: usize = 4;
const CHOICE_DETAIL_MAX_ROWS: usize = 3;

/// Cap `rows` at `max`, ending on a marker row when text was dropped so a cut
/// sentence never reads as the whole of it.
fn cap_rows(rows: &mut Vec<Line<'static>>, max: usize, style: Style) {
    if rows.len() <= max {
        return;
    }
    if max == 0 {
        rows.clear();
        return;
    }
    rows.truncate(max - 1);
    rows.push(Line::styled("…", style));
}

/// Store a drawn picker as the frame's click / hover target. `rows` counts the
/// item rows, and `top_rows` the context rows painted above them; a trailing
/// note under the items is in neither.
fn record_picker(
    state: &StructuredViewState,
    kind: PickerKind,
    drawn: Option<(Rect, Rect)>,
    first: usize,
    rows: usize,
    top_rows: u16,
) {
    let Some((area, inner)) = drawn else {
        return;
    };
    let top_rows = top_rows.min(inner.height);
    let height = u16::try_from(rows)
        .unwrap_or(u16::MAX)
        .min(inner.height - top_rows);
    state.mouse_targets.borrow_mut().picker = Some(PickerTarget {
        kind,
        area,
        rows: Rect {
            y: inner.y + top_rows,
            height,
            ..inner
        },
        first,
    });
}

/// Up to `max_rows` picker rows (fewer on a short terminal), windowed so
/// `selected` stays visible and marked. Returns the first shown item's index
/// with the rows.
fn window_rows<T, S: Into<Span<'static>>>(
    composer_area: Rect,
    max_rows: usize,
    selected: usize,
    prev_start: usize,
    items: &[T],
    spans: impl Fn(&T) -> Vec<S>,
) -> (usize, Vec<Line<'static>>) {
    // Minus the two border rows, so the selection can't paint off-screen.
    let max_rows = (composer_area.y as usize).saturating_sub(2).min(max_rows);
    if max_rows == 0 || items.is_empty() {
        return (0, Vec::new());
    }
    let total = items.len();
    let cap = max_rows.min(total);
    let start = window_start(selected, cap, total, prev_start);
    let lines = items[start..(start + cap).min(total)]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let is_sel = start + offset == selected;
            let mut row: Vec<Span<'static>> = spans(item).into_iter().map(Into::into).collect();
            if let Some(first) = row.first_mut() {
                first.content =
                    format!("{}{}", if is_sel { "▶ " } else { "  " }, first.content).into();
                if is_sel {
                    first.style = first.style.add_modifier(Modifier::BOLD);
                }
            }
            Line::from(row)
        })
        .collect();
    (start, lines)
}

/// First visible index of a `cap`-row window that keeps `selected` inside it,
/// scrolling from `prev_start` only as far as needed.
fn window_start(selected: usize, cap: usize, total: usize, prev_start: usize) -> usize {
    let start = prev_start.min(total.saturating_sub(cap));
    if selected < start {
        selected
    } else if selected >= start + cap {
        selected + 1 - cap
    } else {
        start
    }
}

/// Bordered popup whose bottom edge sits on the composer's top edge. Returns
/// the popup and its body rects, or `None` when nothing was drawn.
fn render_popup_above(
    frame: &mut Frame,
    composer_area: Rect,
    theme: &Theme,
    title: String,
    lines: Vec<Line<'_>>,
) -> Option<(Rect, Rect)> {
    if lines.is_empty() {
        return None;
    }
    let y = composer_area.y.saturating_sub(lines.len() as u16 + 2);
    let area = Rect {
        y,
        height: composer_area.y - y,
        ..composer_area
    };
    if area.height < 3 {
        return None;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .title(title)
        .border_style(Style::default().fg(theme.title));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), inner);
    Some((area, inner))
}

/// Pure so the redraw path can stash it on `state.layout` for hit-testing.
pub(super) fn compute_layout(area: Rect, state: &StructuredViewState) -> ViewLayout {
    let queue_height = queued_strip_height(state);
    // A tall shelf on a short terminal would crowd out the transcript behind it.
    let approval_height = approval_shelf_height(state, area.width).min(area.height / 2);
    let notices_height = notices_strip_height(state, area.width);
    let composer_height = composer_height(state);
    let recovery_height = if state.transcript.recovery.is_some() {
        area.height
            .saturating_sub(approval_height + notices_height + queue_height + composer_height + 6)
            .min(crate::tui::components::preview::RECOVERY_BANNER_ROWS)
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(recovery_height),
            Constraint::Min(5), // transcript
            Constraint::Length(approval_height),
            Constraint::Length(notices_height),
            Constraint::Length(queue_height),
            Constraint::Length(composer_height),
            Constraint::Length(1), // status line
        ])
        .split(area);
    ViewLayout {
        recovery: chunks[0],
        transcript: chunks[1],
        approval: chunks[2],
        notices: chunks[3],
        queue: chunks[4],
        composer: chunks[5],
        status: chunks[6],
    }
}

/// The approval shelf's height: borders, its request detail, and its actions
/// row, all from the rows the shelf will paint.
fn approval_shelf_height(state: &StructuredViewState, width: u16) -> u16 {
    let Some(row) = selected_pending_approval(state) else {
        return 0;
    };
    let body = approval_body_rows(
        row,
        state.path_roots.as_ref(),
        width.saturating_sub(4),
        APPROVAL_BODY_MAX_ROWS,
    );
    2 + body.len() as u16 + 1
}

/// Plugin pane overlay: right half when wide, full width when narrow.
/// Pre-wrapped so the painted rows and the scroll clamp agree.
fn render_pane_panel(frame: &mut Frame, area: Rect, theme: &Theme, state: &StructuredViewState) {
    let panel = if area.width >= 100 {
        let half = area.width / 2;
        Rect {
            x: area.x + (area.width - half),
            y: area.y,
            width: half,
            height: area.height,
        }
    } else {
        area
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .title(" Plugin pane ")
        .border_style(Style::default().fg(theme.title));
    let inner = block.inner(panel);
    frame.render_widget(Clear, panel);
    frame.render_widget(block, panel);
    // The status hint is covered by this overlay, so paint the way out on the
    // bottom border as a button. The modal covers every other target.
    let close = if panel.width > 2 && panel.height > 1 {
        let label = " Esc to close ";
        let rect = Rect {
            x: panel.x + 1,
            y: panel.bottom() - 1,
            width: (label.len() as u16).min(panel.width - 2),
            height: 1,
        };
        frame.render_widget(Paragraph::new(label), rect);
        vec![(rect, Intent::SetFocus(Focus::Transcript))]
    } else {
        Vec::new()
    };
    paint_hovered_button(frame, theme, state, &close);
    state.mouse_targets.borrow_mut().buttons = close;
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let mut lines = plugin_ui::pane_lines(&state.plugin_ui, &state.session_id, theme);
    let home = plugin_ui::home_pane_lines(&state.plugin_ui, theme);
    if !home.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(home);
    }
    if lines.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No plugin pane for this session.",
                Style::default().fg(theme.dimmed),
            ))),
            inner,
        );
        return;
    }
    let mut wrapped: Vec<Line<'static>> = Vec::with_capacity(lines.len());
    for line in lines {
        wrap_line_into(line, inner.width, &mut wrapped);
    }
    // Saturate: large payloads on a narrow panel can exceed u16 rows.
    let rows = wrapped.len().min(u16::MAX as usize) as u16;
    let max_scroll = rows.saturating_sub(inner.height);
    // Lets the next scroll step resolve the bottom sentinel to a real row.
    state.last_pane_scroll_max.set(max_scroll);
    let offset = state.pane_scroll.min(max_scroll);
    frame.render_widget(Paragraph::new(wrapped).scroll((offset, 0)), inner);
}

fn queued_strip_height(state: &StructuredViewState) -> u16 {
    u16::from(!state.queue.is_empty())
}

/// `×` is one column wide but two bytes, so the width is stated rather than
/// taken from the string's length.
const CLOSE_LABEL: &str = " × ";
const CLOSE_LABEL_WIDTH: u16 = 3;

/// What went wrong, per reason; the Daemon holds the session's queue meanwhile.
fn integration_lost_text(reason: &IntegrationLostReason) -> String {
    let what = match reason {
        IntegrationLostReason::ContractViolation { detail } => {
            format!("The integration broke the protocol: {detail}.")
        }
        IntegrationLostReason::HoldOverflow => {
            "The integration held back too many messages.".to_string()
        }
        IntegrationLostReason::LeaseOverflow => {
            "The integration left too many requests open.".to_string()
        }
        IntegrationLostReason::ProxyExited => "The integration process exited.".to_string(),
    };
    format!(" {what} Messages you send stay queued.")
}

/// A long contract-violation detail is cut here rather than crowd the transcript.
const INTEGRATION_LOST_MAX_ROWS: usize = 3;

/// The lost-integration line wrapped to `width`, ellipsized on its last row.
fn integration_lost_lines(
    reason: &IntegrationLostReason,
    width: u16,
    title: Style,
    hint: Style,
) -> Vec<Line<'static>> {
    let line = Line::from(vec![
        Span::styled(" Agent integration lost ", title),
        Span::styled(integration_lost_text(reason), hint),
    ]);
    let mut lines = Vec::new();
    wrap_line_into(line, width, &mut lines);
    if lines.len() > INTEGRATION_LOST_MAX_ROWS {
        let last: String = lines[INTEGRATION_LOST_MAX_ROWS - 1]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        lines.truncate(INTEGRATION_LOST_MAX_ROWS);
        let clipped = truncate_to_width(&format!("{last}\u{2026}"), width as usize);
        lines[INTEGRATION_LOST_MAX_ROWS - 1] = Line::from(Span::styled(clipped, hint));
    }
    lines
}

/// The wrapped lost-integration rows, then one line per undismissed advisory.
/// Advisories are capped daemon-side, so this never starves the transcript.
fn notices_strip_height(state: &StructuredViewState, width: u16) -> u16 {
    let lost = state
        .transcript
        .integration_lost
        .as_ref()
        .map_or(0, |reason| {
            integration_lost_lines(reason, width, Style::default(), Style::default()).len()
        });
    (state.visible_notices().count() + lost) as u16
}

/// Agent-pushed advisories, toned by severity, each dismissable with `x` or a
/// click on its `×`. Dismissal is local, so it never clears another client.
fn render_notices(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
) -> Vec<(Rect, Intent)> {
    let mut buttons = Vec::new();
    let mut first_notice_row = 0;
    if let Some(reason) = &state.transcript.integration_lost {
        let title = Style::default()
            .fg(theme.error)
            .add_modifier(Modifier::BOLD);
        let lines =
            integration_lost_lines(reason, area.width, title, Style::default().fg(theme.hint));
        first_notice_row = lines.len();
        let height = (first_notice_row as u16).min(area.height);
        frame.render_widget(Paragraph::new(lines), Rect { height, ..area });
    }
    for (row, notice) in state.visible_notices().enumerate() {
        let row = row + first_notice_row;
        let Some(y) = area
            .y
            .checked_add(row as u16)
            .filter(|y| *y < area.bottom())
        else {
            break;
        };
        let colour = match notice.severity.as_str() {
            "error" => theme.error,
            "warning" => theme.title,
            // An unknown future level reads as advisory rather than alarming.
            _ => theme.hint,
        };
        let mut text = format!(" {} ", notice.title);
        if let Some(description) = notice.description.as_deref().map(str::trim) {
            if !description.is_empty() {
                text.push_str(description);
                text.push(' ');
            }
        }
        let line = Line::from(vec![
            Span::styled(
                format!(" {} ", notice.severity),
                Style::default().fg(colour).add_modifier(Modifier::BOLD),
            ),
            Span::styled(text, Style::default().fg(theme.hint)),
        ]);
        // The close button keeps its columns; the text wraps short of them so a
        // long advisory is clipped rather than painted under the `×`.
        let close = Rect {
            x: area.right().saturating_sub(CLOSE_LABEL_WIDTH),
            y,
            width: CLOSE_LABEL_WIDTH,
            height: 1,
        };
        let text_area = Rect {
            x: area.x,
            y,
            width: area.width.saturating_sub(CLOSE_LABEL_WIDTH),
            height: 1,
        };
        frame.render_widget(Paragraph::new(line), text_area);
        if close.x > text_area.x {
            frame.render_widget(
                Paragraph::new(Span::styled(CLOSE_LABEL, Style::default().fg(colour))),
                close,
            );
            buttons.push((close, Intent::DismissNotice(Some(notice.id.clone()))));
        }
    }
    buttons
}

fn render_queue(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    dashboard_available: bool,
) {
    let hint = match (active, state.queue.has_held_prompt()) {
        (true, true) => "Delivery unconfirmed · Ctrl+X clear all · Ctrl+O open Web".to_string(),
        (true, false) => "↑ edit latest · Ctrl+X clear · sends when ready".to_string(),
        (false, true) if dashboard_available => {
            "Delivery unconfirmed · clear in the Web dashboard".to_string()
        }
        (false, true) => {
            format!(
                "`aoe acp attach {}` · delivery unconfirmed",
                state.session_id
            )
        }
        (false, false) => "sends when ready".to_string(),
    };
    let line = Line::from(vec![
        Span::styled(
            format!(" Queued {} ", state.queue.len()),
            Style::default()
                .fg(theme.title)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(hint, Style::default().fg(theme.hint)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// The approval the shelf is showing: the selected nonce, if it is still
/// pending. The layout and the render both ask, so the reserved rows and the
/// painted card always agree.
fn selected_pending_approval(state: &StructuredViewState) -> Option<&PendingApproval> {
    let selected = state.selected_approval.as_deref()?;
    state
        .transcript
        .pending_approvals
        .iter()
        .find(|pending| pending.nonce == selected)
}

fn render_approval_shelf(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    strict_hotkeys: bool,
    dashboard_available: bool,
) {
    let Some(row) = selected_pending_approval(state) else {
        return;
    };
    let position = state
        .transcript
        .pending_approvals
        .iter()
        .position(|pending| pending.nonce == row.nonce)
        .unwrap_or_default()
        + 1;
    let total = state.transcript.pending_approvals.len();
    let accent = if row.destructive {
        theme.error
    } else {
        theme.waiting
    };
    let target = approval_target(row, state.path_roots.as_ref());
    let mut title = format!(" Approval {position}/{total} · {}", row.title);
    if !target.is_empty() {
        title.push_str(&format!(" · {target}"));
    }
    if row.destructive {
        title.push_str(" · destructive");
    }
    title.push(' ');
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .title(title)
        .border_style(Style::default().fg(accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // The request itself, so the user reads what they are approving rather
    // than only the tool name: the actions sit on the bottom row.
    if inner.height > 1 {
        let body_area = Rect {
            height: inner.height - 1,
            ..inner
        };
        let body = approval_body_lines(
            row,
            state.path_roots.as_ref(),
            theme,
            body_area.width,
            body_area.height as usize,
        );
        frame.render_widget(Paragraph::new(body), body_area);
    }
    let actions_area = Rect {
        y: inner.y + inner.height.saturating_sub(1),
        height: 1.min(inner.height),
        ..inner
    };
    let (actions, spans) = approval_actions_line(
        theme,
        active,
        row.choice && !row.options.is_empty(),
        strict_hotkeys,
        state.can_decide(&row.nonce),
        &state.session_id,
        dashboard_available,
    );
    frame.render_widget(Paragraph::new(actions), actions_area);
    // An open choice picker owns the keyboard, so the decision buttons go
    // inert with their keys.
    if state.choice.is_some() {
        return;
    }
    let buttons: Vec<(Rect, Intent)> = spans
        .into_iter()
        .filter(|(offset, _, _)| *offset < inner.width)
        .map(|(offset, width, intent)| {
            let rect = Rect {
                x: inner.x + offset,
                y: actions_area.y,
                width: width.min(inner.width - offset),
                height: 1,
            };
            (rect, intent)
        })
        .collect();
    paint_hovered_button(frame, theme, state, &buttons);
    state.mouse_targets.borrow_mut().buttons = buttons;
}

/// Request detail rows the shelf shows above its actions. Capped so a modal
/// prompt leaves the transcript readable behind it.
const APPROVAL_BODY_MAX_ROWS: usize = 5;

/// How one body row of the shelf reads.
#[derive(Clone, Copy)]
enum ApprovalRowKind {
    /// The command or path the call is about, which leads the body.
    Primary,
    /// Any other argument, as `key: value`.
    Detail,
    /// The count of rows that did not fit.
    Hidden,
}

/// One line of the approval's request payload. `primary` marks the command or
/// path the call is about, which leads the body.
fn approval_body_entries(
    row: &PendingApproval,
    target: Option<&ToolTarget>,
) -> Vec<(String, bool)> {
    let Some(args) = parse_args_object(&row.args) else {
        let raw = row.args.trim();
        return if raw.is_empty() {
            Vec::new()
        } else {
            vec![(raw.to_string(), true)]
        };
    };
    // The kind decides which argument leads: a path-based call that also carries a
    // command string must not promote it over the path the call is about.
    let keys: Vec<&str> = match target {
        Some(ToolTarget::Path(_)) => PATH_KEYS.to_vec(),
        Some(ToolTarget::Command(_)) => CMD_KEYS.to_vec(),
        None => CMD_KEYS.iter().chain(PATH_KEYS).copied().collect(),
    };
    let primary_key = keys
        .iter()
        .find(|key| args.get(**key).is_some_and(|value| value.is_string()));
    let mut entries = Vec::new();
    if let Some(key) = primary_key {
        // The title elides this to its first line, so show it whole here.
        if let Some(value) = args.get(*key).and_then(|value| value.as_str()) {
            entries.push((value.to_string(), true));
        }
    }
    for (key, value) in &args {
        if key.starts_with("_aoe_") || Some(key.as_str()) == primary_key.copied() {
            continue;
        }
        let text = match value {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if !text.trim().is_empty() {
            entries.push((format!("{key}: {text}"), false));
        }
    }
    entries
}

/// Render control characters as the control pictures that occupy one cell each,
/// so a tab or an escape byte is visible instead of vanishing into its neighbors.
fn visible_controls(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\t' => '\u{2409}',
            // DEL sits past the C0 pictures, whose offset would land on a digit.
            '\x7f' => '\u{2421}',
            c if c.is_ascii_control() => char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}'),
            // C1 controls have no control picture; a replacement keeps them from
            // vanishing out of the command being approved.
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// The request detail, wrapped to `width` and capped at
/// [`APPROVAL_BODY_MAX_ROWS`], unstyled. The shelf's height and the rows it
/// paints both come from here, so the reserved space cannot disagree with the
/// text, which matters when the text is a command the user is approving.
fn approval_body_rows(
    row: &PendingApproval,
    path_roots: Option<&SessionPathRoots>,
    width: u16,
    max_rows: usize,
) -> Vec<(Line<'static>, ApprovalRowKind)> {
    let mut rows: Vec<(Line<'static>, ApprovalRowKind)> = Vec::new();
    let args = parse_args_object(&row.args);
    let target = args.as_ref().and_then(|args| tool_target(&row.kind, args));
    for (text, primary) in approval_body_entries(row, target.as_ref()) {
        let is_command = primary && matches!(target, Some(ToolTarget::Command(_)));
        let text = match (target.as_ref(), primary) {
            (Some(ToolTarget::Path(_)), true) => {
                relative_display_path(&text, path_roots).to_string()
            }
            _ => text,
        };
        let kind = if primary {
            ApprovalRowKind::Primary
        } else {
            ApprovalRowKind::Detail
        };
        let mut wrapped = Vec::new();
        // A command may run over several lines, and wrapping it as one would run
        // those lines together: the shelf must show what would actually run.
        for (index, logical) in text.split('\n').enumerate() {
            let prefix = if is_command && index == 0 { "$ " } else { "" };
            // Ratatui drops control characters, so a tab would silently join words:
            // show them instead, wrapped as they will read on screen.
            wrap_line_into(
                Line::raw(format!("{prefix}{}", visible_controls(logical))),
                width,
                &mut wrapped,
            );
        }
        rows.extend(wrapped.into_iter().map(|line| (line, kind)));
    }
    // The shelf's real height wins: a capped body would otherwise be clipped by
    // the paragraph, hiding rows without saying so.
    let cap = max_rows.clamp(1, APPROVAL_BODY_MAX_ROWS);
    if rows.len() > cap {
        let hidden = rows.len() - (cap - 1);
        rows.truncate(cap - 1);
        rows.push((
            Line::raw(format!("… +{hidden} more")),
            ApprovalRowKind::Hidden,
        ));
    }
    rows
}

/// Style the shared body rows for painting.
fn approval_body_lines(
    row: &PendingApproval,
    path_roots: Option<&SessionPathRoots>,
    theme: &Theme,
    width: u16,
    max_rows: usize,
) -> Vec<Line<'static>> {
    approval_body_rows(row, path_roots, width, max_rows)
        .into_iter()
        .map(|(mut line, kind)| {
            let style = match kind {
                ApprovalRowKind::Primary => Style::default().fg(theme.text),
                ApprovalRowKind::Detail => Style::default().fg(theme.hint),
                ApprovalRowKind::Hidden => {
                    Style::default().fg(theme.hint).add_modifier(Modifier::DIM)
                }
            };
            for span in &mut line.spans {
                span.style = style;
            }
            line
        })
        .collect()
}

/// Highlight whichever of this frame's `buttons` the pointer is over.
fn paint_hovered_button(
    frame: &mut Frame,
    theme: &Theme,
    state: &StructuredViewState,
    buttons: &[(Rect, Intent)],
) {
    let rects: Vec<Rect> = buttons.iter().map(|(rect, _)| *rect).collect();
    if let Some(rect) = state.hover.current_in(&rects) {
        paint_hover_bg(frame, rect, theme.selection);
    }
}

/// The action hints, plus each clickable action as `(column offset, width,
/// intent)` with the intent its key sends. Choice approvals ask a question, so
/// `a` answers and "always" doesn't apply.
fn approval_actions_line(
    theme: &Theme,
    active: bool,
    choice: bool,
    strict_hotkeys: bool,
    native_available: bool,
    session_id: &str,
    dashboard_available: bool,
) -> (Line<'static>, Vec<(u16, u16, Intent)>) {
    use crate::acp::protocol::ApprovalDecisionWire as Decision;

    if !native_available {
        return (
            Line::from(Span::styled(
                "Cannot send an answer to the agent",
                Style::default().fg(theme.hint),
            )),
            Vec::new(),
        );
    }
    if !active {
        // The preview takes Home's keys, not this view's. Choice requests are
        // answered in the Web dashboard, or the standalone option picker when
        // this build and plugin cannot open it.
        let hint = if choice {
            crate::tui::home::choice_answer_hint_for(session_id, dashboard_available)
        } else {
            let key = crate::tui::home::bindings::label(
                crate::tui::home::bindings::ActionId::RespondToPermission,
                strict_hotkeys,
            );
            if key.is_empty() {
                crate::tui::home::choice_answer_hint_for(session_id, dashboard_available)
            } else {
                format!("{key} to respond")
            }
        };
        let hint = Span::styled(hint, Style::default().fg(theme.hint));
        return (Line::from(hint), Vec::new());
    }
    let resolve = Intent::ResolveApproval;
    let mut actions: Vec<(&'static str, Color, &'static str, Intent)> = vec![(
        "a",
        theme.running,
        if choice { " answer" } else { " allow once" },
        resolve(Decision::Allow),
    )];
    if !choice {
        actions.push((
            "A",
            theme.running,
            " always",
            resolve(Decision::AllowAlways),
        ));
    }
    actions.push(("d", theme.error, " deny", resolve(Decision::Deny)));
    actions.push(("Esc", theme.hint, " stop", Intent::CancelInFlight));

    let mut spans = Vec::new();
    let mut buttons = Vec::new();
    let mut offset = 0u16;
    for (i, (key, color, label, intent)) in actions.into_iter().enumerate() {
        if i > 0 {
            let sep = Span::styled("  ·  ", Style::default().fg(theme.border));
            offset += sep.width() as u16;
            spans.push(sep);
        }
        let key = Span::styled(key, Style::default().fg(color).add_modifier(Modifier::BOLD));
        let label = Span::styled(label, Style::default().fg(theme.hint));
        let width = (key.width() + label.width()) as u16;
        buttons.push((offset, width, intent));
        offset += width;
        spans.extend([key, label]);
    }
    (Line::from(spans), buttons)
}

fn approval_target(row: &PendingApproval, path_roots: Option<&SessionPathRoots>) -> String {
    let args = parse_args_object(&row.args);
    display_tool_target(&row.kind, args.as_ref(), path_roots).unwrap_or_default()
}

fn display_tool_target(
    kind: &str,
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    path_roots: Option<&SessionPathRoots>,
) -> Option<String> {
    Some(match tool_target(kind, args?)? {
        ToolTarget::Path(path) => relative_display_path(path, path_roots),
        ToolTarget::Command(command) => command.to_owned(),
    })
}

fn render_slash_picker(
    frame: &mut Frame,
    composer_area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    prev_first: usize,
) {
    let matches = state.slash_matches();
    let (first, lines) = window_rows(
        composer_area,
        8,
        state.slash_selected,
        prev_first,
        &matches,
        |cmd| {
            let mut spans = vec![Span::raw(format!("/{}", cmd.name))];
            if let Some(hint) = &cmd.input_hint {
                spans.push(Span::styled(
                    format!(" {hint}"),
                    Style::default().add_modifier(Modifier::DIM),
                ));
            }
            if !cmd.description.is_empty() {
                spans.push(Span::styled(
                    format!("  {}", cmd.description),
                    Style::default().add_modifier(Modifier::DIM),
                ));
            }
            spans
        },
    );
    let rows = lines.len();
    let drawn = render_popup_above(
        frame,
        composer_area,
        theme,
        " Commands (↑/↓ or Ctrl+n/p · Enter/Tab select · Esc dismiss) ".into(),
        lines,
    );
    record_picker(state, PickerKind::Slash, drawn, first, rows, 0);
}

/// `@` mention picker, with placeholders while the file index loads or fails.
fn render_mention_picker(
    frame: &mut Frame,
    composer_area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    prev_first: usize,
) {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let placeholder = |text: String, style: Style| vec![Line::from(Span::styled(text, style))];
    let selected = state.mention.as_ref().map(|s| s.selected).unwrap_or(0);
    // Placeholders are not rows: the popup swallows clicks but picks nothing.
    let mut first = 0;
    let mut rows = 0;
    let lines = match &state.file_index {
        FileIndex::Unloaded => placeholder("  keep typing to list files".into(), dim),
        FileIndex::Loading => placeholder("  loading files…".into(), dim),
        FileIndex::Failed(err) => placeholder(
            format!("  file list unavailable: {err}"),
            Style::default().fg(theme.error),
        ),
        FileIndex::Loaded { truncated, .. } => {
            let files = super::filtered_mention_files(state);
            if files.is_empty() {
                placeholder("  no matching files".into(), dim)
            } else {
                let (start, mut lines) =
                    window_rows(composer_area, 8, selected, prev_first, &files, |path| {
                        vec![path.to_string()]
                    });
                if lines.is_empty() {
                    return;
                }
                first = start;
                rows = lines.len();
                if *truncated {
                    lines.push(Line::from(Span::styled(
                        "  (workspace over 5000 files; list capped)",
                        dim,
                    )));
                }
                lines
            }
        }
    };
    let drawn = render_popup_above(
        frame,
        composer_area,
        theme,
        " Files (↑/↓ or Ctrl+n/p · Enter/Tab insert · Esc close) ".into(),
        lines,
    );
    record_picker(state, PickerKind::Mention, drawn, first, rows, 0);
}

/// One separator row above the terminal-native prompt rail.
const COMPOSER_CHROME_ROWS: u16 = 1;
/// Content rows before multi-line prompts scroll inside the textarea.
const COMPOSER_MAX_CONTENT_ROWS: u16 = 6;

fn composer_height(state: &StructuredViewState) -> u16 {
    let lines = state.composer.lines().len().max(1) as u16;
    lines.clamp(1, COMPOSER_MAX_CONTENT_ROWS) + COMPOSER_CHROME_ROWS
}

fn render_transcript(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    dashboard_available: bool,
) -> TranscriptGeometry {
    let friendly_title = state
        .transcript
        .session_title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(&state.session_id);
    let body = if active && area.width >= 28 && area.height >= 8 {
        let card_width = metadata_card_width(state, friendly_title, area.width);
        let card_area = Rect {
            width: card_width,
            height: 6,
            ..area
        };
        render_metadata_card(frame, card_area, theme, state, friendly_title);
        Rect {
            y: area.y.saturating_add(7),
            height: area.height.saturating_sub(7),
            ..area
        }
    } else {
        let mut identity = vec![Span::styled(
            if active { "● " } else { "○ " },
            Style::default().fg(if active { theme.running } else { theme.hint }),
        )];
        identity.push(Span::styled(
            friendly_title.to_string(),
            Style::default()
                .fg(if active { theme.title } else { theme.hint })
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(agent) = state.transcript.agent_name.as_deref() {
            identity.push(Span::styled(
                format!(" · {agent}"),
                Style::default().fg(theme.hint),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(identity)), area);
        Rect {
            y: area.y.saturating_add(2),
            height: area.height.saturating_sub(2),
            ..area
        }
    };

    let (plan_area, mut text_area) = if state.transcript.current_plan.is_empty() || body.height < 2
    {
        (Rect::default(), body)
    } else {
        let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(body);
        (chunks[0], chunks[1])
    };
    if plan_area.height > 0 {
        frame.render_widget(
            Paragraph::new(plan_summary_line(&state.transcript.current_plan, theme)),
            plan_area,
        );
    }

    let (text, groups) = wrapped_transcript_rows(
        state,
        theme,
        text_area.width,
        ToolOutputMode::Compact,
        active,
        dashboard_available,
    );
    // Pre-wrapped at the render width, so visual rows are logical rows.
    let total = text.lines.len().min(u16::MAX as usize) as u16;
    let max = total.saturating_sub(text_area.height);
    // Lets a scroll step resolve the stick-to-bottom sentinel first.
    state.last_scroll_max.set(max);
    let mut first = state.scroll_offset.get().min(max);
    // A projection that grew above the reader moved their row; put the row they
    // were reading back where they had it.
    if let Some(anchor) = state.take_scroll_anchor() {
        if let Some(index) = anchored_offset(&text.lines, &groups, &anchor, first) {
            first = index.saturating_sub(anchor.pane_row).min(max);
            state.scroll_offset.set(first);
        }
    }
    let height = text_area.height as usize;
    state.note_top_row(
        pane_top_row(&text.lines, &groups, first as usize, height),
        pane_top_row(&text.lines, &groups, 0, height),
    );
    // In a lower pane, a page scrolls by more lines than would show below the prompt.
    let prompt = prompt_above(state.transcript.rows(), &text.lines, &groups, first)
        .filter(|_| i32::from(text_area.height) > PAGE_SCROLL_LINES);
    state
        .prompt_above
        .set(prompt.as_ref().map(|(line, _)| *line));
    if let Some((_, prompt)) = prompt {
        let row = Rect {
            height: 1,
            ..text_area
        };
        let marker = Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD);
        let prompt = truncate_to_width(&prompt, row.width.saturating_sub(2) as usize);
        let line = Line::from(vec![
            Span::styled("› ", marker),
            Span::styled(prompt, Style::default().fg(theme.hint)),
        ]);
        frame.render_widget(Paragraph::new(line), row);
        // It covers a line, so that no other one moves when it comes or goes.
        text_area.y += 1;
        text_area.height -= 1;
        first += 1;
    }
    let para = Paragraph::new(text).scroll((first, 0));
    frame.render_widget(para, text_area);
    TranscriptGeometry {
        text_area,
        first_line: first as usize,
        total_lines: total as usize,
    }
}

/// The prompt of the Turn being read, while all of it is above the pane that starts at `first`:
/// the line where it starts, and its first line of text.
fn prompt_above(
    rows: &[TranscriptRow],
    lines: &[Line<'static>],
    groups: &[Option<String>],
    first: u16,
) -> Option<(u16, String)> {
    let covered = groups.get(first as usize)?.as_deref();
    let mut prompts: HashMap<String, &TranscriptRow> = HashMap::new();
    for row in rows.iter().filter(|row| is_prompt(row)) {
        let key = group_key(row);
        if !was_refused(row) {
            prompts.insert(key, row);
        } else if covered == Some(key.as_str()) {
            // The rest of it would seem to belong to the prompt in the row.
            let (start, end) = group_bounds(groups, &key)?;
            if last_content_row(lines, start, end) >= first as usize {
                return None;
            }
        }
    }
    // The prompt's row covers the line at `first`, so the next one says which Turn that is.
    let key = groups
        .iter()
        .take(first as usize + 2)
        .rev()
        .flatten()
        .find(|key| prompts.contains_key(key.as_str()))?;
    let (start, end) = group_bounds(groups, key)?;
    if last_content_row(lines, start, end) >= first as usize {
        return None;
    }
    let text = prompt_text(prompts[key.as_str()]);
    let text = text.trim_start().lines().next().unwrap_or_default();
    Some((start as u16, text.to_string()))
}

/// A prompt, but not an answer to the agent's own question.
fn is_prompt(row: &TranscriptRow) -> bool {
    matches!(
        row.kind,
        TranscriptRowKind::UserPrompt | TranscriptRowKind::UserDiffComments
    )
}

pub(super) fn is_sent_prompt(row: &TranscriptRow) -> bool {
    is_prompt(row) && !was_refused(row)
}

/// Whether the agent never got the prompt.
fn was_refused(row: &TranscriptRow) -> bool {
    row.handoff_failure
        .as_ref()
        .is_some_and(|failure| failure.outcome == PromptHandoffOutcome::Refused)
}

/// The topmost row with content in a pane starting at `first`: a blank separator
/// says nothing about which row the reader is on.
fn pane_top_row(
    lines: &[Line<'static>],
    groups: &[Option<String>],
    first: usize,
    height: usize,
) -> Option<ScrollAnchor> {
    lines
        .iter()
        .enumerate()
        .skip(first)
        .take(height)
        .find_map(|(index, line)| {
            let content = line_text(line);
            if content.trim().is_empty() {
                return None;
            }
            let group = groups.get(index)?.as_ref()?;
            let (start, _) = group_bounds(groups, group)?;
            Some(ScrollAnchor {
                group: group.clone(),
                row: (index - start).min(u16::MAX as usize) as u16,
                pane_row: (index - first).min(u16::MAX as usize) as u16,
                text: content,
            })
        })
}

/// The plain content of one rendered row.
fn line_text(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The rows of `groups` belonging to one transcript identity: `[start, end)`.
fn group_bounds(groups: &[Option<String>], group: &str) -> Option<(usize, usize)> {
    let start = groups
        .iter()
        .position(|row| row.as_deref() == Some(group))?;
    let len = groups[start..]
        .iter()
        .position(|row| row.as_deref() != Some(group))
        .unwrap_or(groups.len() - start);
    Some((start, start + len))
}

/// Last row of `[start, end)` with text, since an identity can end on the blank
/// separator that follows it. Anchoring on that blank pushes the identity's own
/// content off the top when the rows below it fill the pane.
fn last_content_row(lines: &[Line<'static>], start: usize, end: usize) -> usize {
    (start..end)
        .rev()
        .find(|&row| !line_text(&lines[row]).trim().is_empty())
        .unwrap_or(end.saturating_sub(1))
}

/// Row index of the identity the reader anchored on, found by identity rather
/// than by text, since identical replies either side of the row they were
/// reading are the same text. `first` hints the fallback search.
fn anchored_offset(
    lines: &[Line<'static>],
    groups: &[Option<String>],
    anchor: &ScrollAnchor,
    first: u16,
) -> Option<u16> {
    if let Some((start, end)) = group_bounds(groups, &anchor.group) {
        let expected = start + anchor.row as usize;
        // Inside the identity, its own text says which row grew: a projection
        // that expanded the row the reader was in still has that line.
        let row = lines[start..end]
            .iter()
            .enumerate()
            .filter(|(_, line)| line_text(line) == anchor.text)
            .map(|(offset, _)| start + offset)
            .min_by_key(|index| index.abs_diff(expected))
            .unwrap_or(expected)
            .min(last_content_row(lines, start, end));
        return u16::try_from(row).ok();
    }
    // The projection no longer holds that identity (a windowed row, say): fall
    // back to the nearest copy of its text.
    anchor_offset(lines, &anchor.text, first.saturating_add(anchor.pane_row))
}

/// Row index of `anchor` closest to `hint`, so a blank or repeated row keeps
/// the reader near where they were instead of jumping to the first match.
fn anchor_offset(lines: &[Line<'static>], anchor: &str, hint: u16) -> Option<u16> {
    // An empty anchor names no row: any match would be a different blank.
    if anchor.trim().is_empty() {
        return None;
    }
    let mut best: Option<(u16, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        if index > u16::MAX as usize {
            break;
        }
        if line_text(line) != anchor {
            continue;
        }
        let distance = (index as u16).abs_diff(hint);
        if best.is_none_or(|(closest, _)| distance < closest) {
            best = Some((distance, index));
        }
    }
    best.map(|(_, index)| index as u16)
}

const METADATA_CARD_MAX_WIDTH: u16 = 72;

fn metadata_card_width(
    state: &StructuredViewState,
    friendly_title: &str,
    available_width: u16,
) -> u16 {
    use unicode_width::UnicodeWidthStr;

    let (agent, directory, mode) = metadata_fields(state);
    let widest = [
        format!(
            "❯ Agent of Empires · {agent} (v{})",
            env!("CARGO_PKG_VERSION")
        ),
        format!("session:     {friendly_title}"),
        format!("directory:   {directory}"),
        format!("permissions: {mode}"),
    ]
    .into_iter()
    .map(|line| UnicodeWidthStr::width(line.as_str()))
    .max()
    .unwrap_or_default() as u16;
    widest
        .saturating_add(4)
        .clamp(36, METADATA_CARD_MAX_WIDTH)
        .min(available_width)
}

/// (agent, directory, permission mode) as shown on the metadata card.
fn metadata_fields(state: &StructuredViewState) -> (&str, &str, &str) {
    (
        state.transcript.agent_name.as_deref().unwrap_or("agent"),
        state
            .path_roots
            .as_ref()
            .map_or("loading…", |roots| roots.project_path.as_str()),
        state
            .transcript
            .current_mode
            .as_deref()
            .unwrap_or("default"),
    )
}

fn render_metadata_card(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    friendly_title: &str,
) {
    let inner_width = area.width.saturating_sub(4) as usize;
    let (agent, directory, mode) = metadata_fields(state);
    let lines = vec![
        Line::from(vec![
            Span::styled("❯ ", Style::default().fg(theme.title)),
            Span::styled(
                fit_display(
                    &format!(
                        "Agent of Empires · {agent} (v{})",
                        env!("CARGO_PKG_VERSION")
                    ),
                    inner_width.saturating_sub(2),
                ),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        metadata_line("session:", friendly_title, theme, inner_width),
        metadata_line("directory:", directory, theme, inner_width),
        metadata_line("permissions:", mode, theme, inner_width),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(Style::default().fg(theme.border));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn metadata_line(
    label: &'static str,
    value: &str,
    theme: &Theme,
    available_width: usize,
) -> Line<'static> {
    const LABEL_WIDTH: usize = 13;
    Line::from(vec![
        Span::styled(
            format!("{label:<LABEL_WIDTH$}"),
            Style::default().fg(theme.hint),
        ),
        Span::styled(
            fit_display(value, available_width.saturating_sub(LABEL_WIDTH)),
            Style::default().fg(theme.text),
        ),
    ])
}

fn fit_display(value: &str, max_width: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if UnicodeWidthStr::width(value) <= max_width {
        return value.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in value.chars() {
        let ch_width = ch.width().unwrap_or_default();
        if width.saturating_add(ch_width).saturating_add(1) > max_width {
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    out.push('…');
    out
}

/// Where the transcript text landed in the last render, for drag-select.
#[derive(Debug, Clone, Copy)]
pub struct TranscriptGeometry {
    pub text_area: Rect,
    pub first_line: usize,
    pub total_lines: usize,
}

#[derive(Clone, Copy)]
pub(super) enum ToolOutputMode<'a> {
    Compact,
    Retained(&'a [crate::acp::transcript::UnfinishedToolOutput]),
}

/// The transcript pre-wrapped at `width`: the single source of transcript
/// geometry for painting, scroll clamping, and selection. The live projection
/// is cached, so an unchanged transcript costs a clone rather than a re-wrap.
pub(super) fn wrapped_transcript(
    state: &StructuredViewState,
    theme: &Theme,
    width: u16,
    tool_output: ToolOutputMode,
    active: bool,
    dashboard_available: bool,
) -> Text<'static> {
    wrapped_transcript_rows(
        state,
        theme,
        width,
        tool_output,
        active,
        dashboard_available,
    )
    .0
}

/// [`wrapped_transcript`] plus, per visual row, the transcript row identity it
/// came from, so a scroll anchor can find its own row again after the
/// projection moves it.
pub(super) fn wrapped_transcript_rows(
    state: &StructuredViewState,
    theme: &Theme,
    width: u16,
    tool_output: ToolOutputMode,
    active: bool,
    dashboard_available: bool,
) -> (Text<'static>, Vec<Option<String>>) {
    let revision = state.transcript.projection_revision();
    // Read before projecting, so a projection that crosses midnight is rebuilt next frame.
    let day = message_day(state);
    if let ToolOutputMode::Compact = tool_output {
        let cached = state.transcript_cache.borrow();
        if let Some(hit) = cached.as_ref().filter(|hit| {
            hit.active == active
                && hit.dashboard_available == dashboard_available
                && hit.matches(
                    revision,
                    width,
                    theme,
                    state.path_roots.as_ref(),
                    state.show_full_thinking,
                    &day,
                )
        }) {
            return (hit.text.clone(), hit.groups.clone());
        }
    }
    if let ToolOutputMode::Compact = tool_output {
        state.tool_diffs.borrow_mut().start_projection();
    }
    let projected = project_transcript_rows(
        state,
        theme,
        width,
        tool_output,
        active,
        dashboard_available,
    );
    // The retained reader builds its own cache over outputs the state does not
    // hold, so only the compact projection is stored here.
    if let ToolOutputMode::Compact = tool_output {
        state.tool_diffs.borrow_mut().finish_projection();
        *state.transcript_cache.borrow_mut() = Some(TranscriptTextCache {
            revision,
            width,
            theme: theme.clone(),
            roots: state.path_roots.clone(),
            full_thinking: state.show_full_thinking,
            message_day: day,
            active,
            dashboard_available,
            text: projected.0.clone(),
            groups: projected.1.clone(),
        });
    }
    projected
}

/// Project and wrap without touching the cache. Selection extraction passes a
/// placeholder theme, so it reads this rather than evicting the painted text.
pub(super) fn project_transcript(
    state: &StructuredViewState,
    theme: &Theme,
    width: u16,
    tool_output: ToolOutputMode,
    active: bool,
    dashboard_available: bool,
) -> Text<'static> {
    project_transcript_rows(
        state,
        theme,
        width,
        tool_output,
        active,
        dashboard_available,
    )
    .0
}

fn project_transcript_rows(
    state: &StructuredViewState,
    theme: &Theme,
    width: u16,
    tool_output: ToolOutputMode,
    active: bool,
    dashboard_available: bool,
) -> (Text<'static>, Vec<Option<String>>) {
    let now = crate::time::Timestamp::now();
    let zone = state.message_times.as_ref().map(MessageClock::zone);
    let text = transcript_lines(
        &state.transcript,
        theme,
        state.path_roots.as_ref(),
        ProjectionHints {
            full_thinking: state.show_full_thinking,
            active,
            dashboard_available,
            session_id: state.session_id.clone(),
        },
        tool_output,
        zone.as_ref().map(|zone| (zone, now)),
        &state.tool_diffs,
    );
    let mut wrapped: Vec<Line<'static>> = Vec::with_capacity(text.lines.len());
    let mut groups: Vec<Option<String>> = Vec::with_capacity(text.lines.len());
    for (line, group) in text.lines.into_iter().zip(text.groups) {
        wrap_line_into(own_line(line), width, &mut wrapped);
        groups.resize(wrapped.len(), group);
    }
    (Text::from(wrapped), groups)
}

/// Transcript rows paired with the identity each row's lines came from.
struct TranscriptText {
    lines: Vec<Line<'static>>,
    groups: Vec<Option<String>>,
    current: Option<String>,
}

impl TranscriptText {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            groups: Vec::new(),
            current: None,
        }
    }

    /// Lines pushed from here belong to the transcript row `key` names.
    fn row_of(&mut self, key: String) {
        self.current = Some(key);
    }

    fn push(&mut self, line: Line<'static>) {
        self.lines.push(line);
        self.groups.push(self.current.clone());
    }

    fn extend(&mut self, lines: impl IntoIterator<Item = Line<'static>>) {
        for line in lines {
            self.push(line);
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

fn plan_summary_line(plan: &[super::reducer::PlanLine], theme: &Theme) -> Line<'static> {
    use crate::acp::state::PlanStepStatus;

    let done = plan
        .iter()
        .filter(|step| {
            matches!(
                step.status,
                PlanStepStatus::Done | PlanStepStatus::Cancelled
            )
        })
        .count();
    let current = plan
        .iter()
        .find(|step| matches!(step.status, PlanStepStatus::InProgress))
        .or_else(|| {
            plan.iter()
                .find(|step| matches!(step.status, PlanStepStatus::Pending))
        });
    let complete = done == plan.len();
    let marker = if complete { "✓" } else { "◐" };
    let color = if complete { theme.running } else { theme.title };
    let mut spans = vec![Span::styled(
        format!(" {marker} Plan · {done}/{}", plan.len()),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )];
    if let Some(step) = current {
        spans.push(Span::styled(
            format!(" · {}", step.title),
            Style::default().fg(theme.hint),
        ));
    } else if complete {
        spans.push(Span::styled(" · complete", Style::default().fg(theme.hint)));
    }
    Line::from(spans)
}

fn own_line(line: Line<'_>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|s| Span::styled(s.content.into_owned(), s.style))
        .collect();
    Line::from(spans).style(line.style)
}

/// Keep each grapheme in its first scalar's style without copying unaffected spans.
fn join_split_graphemes(line: &mut Line<'static>) {
    use std::borrow::Cow;
    use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

    let spans = &line.spans;
    if spans.len() < 2 {
        return;
    }
    let total = spans.iter().map(|span| span.content.len()).sum();
    let Some(mut chunk) = spans.iter().position(|span| !span.content.is_empty()) else {
        return;
    };
    let mut cursor = GraphemeCursor::new(0, total, true);
    let mut chunk_start = 0;
    let mut previous_chunk = chunk;
    let mut first = chunk;
    let mut crossings = Vec::new();
    let mut bridge = [0; 8];
    let mut bridge_len = 0;
    let mut bridge_start = 0;
    let mut backward_context = None;
    loop {
        let (text, start) = if bridge_len == 0 {
            (spans[chunk].content.as_ref(), chunk_start)
        } else {
            (
                std::str::from_utf8(&bridge[..bridge_len]).expect("encoded scalars"),
                bridge_start,
            )
        };
        match cursor.next_boundary(text, start) {
            Ok(Some(end)) => {
                backward_context = None;
                bridge_len = 0;
                let (last, prefix) = if end == chunk_start {
                    (previous_chunk, spans[previous_chunk].content.len())
                } else {
                    (chunk, end - chunk_start)
                };
                if first != last {
                    crossings.push((first, last, prefix));
                }
                first = chunk;
                if end == chunk_start + spans[chunk].content.len() {
                    first += 1;
                    while first < spans.len() && spans[first].content.is_empty() {
                        first += 1;
                    }
                }
            }
            Ok(None) => break,
            Err(GraphemeIncomplete::NextChunk) => {
                backward_context = None;
                if bridge_len != 0 {
                    bridge_len = 0;
                } else {
                    let previous = spans[chunk]
                        .content
                        .chars()
                        .next_back()
                        .expect("nonempty span");
                    previous_chunk = chunk;
                    chunk_start += spans[chunk].content.len();
                    chunk += 1;
                    while spans[chunk].content.is_empty() {
                        chunk += 1;
                    }
                    let next = spans[chunk].content.chars().next().expect("nonempty span");
                    // Overlap prevents chunk-start pre-context from recounting cached scalars.
                    previous.encode_utf8(&mut bridge);
                    next.encode_utf8(&mut bridge[previous.len_utf8()..]);
                    bridge_len = previous.len_utf8() + next.len_utf8();
                    bridge_start = chunk_start - previous.len_utf8();
                }
            }
            Err(GraphemeIncomplete::PreContext(end)) => {
                let (mut context, mut start) = backward_context
                    .filter(|(_, start)| end <= *start)
                    .unwrap_or((chunk, chunk_start));
                while start >= end {
                    context -= 1;
                    start -= spans[context].content.len();
                }
                cursor.provide_context(&spans[context].content[..end - start], start);
                backward_context = Some((context, start));
            }
            Err(error) => unreachable!("valid span cursor: {error:?}"),
        }
    }
    if crossings.is_empty() {
        return;
    }
    for (first, last, prefix) in crossings {
        let extra = line.spans[first + 1..last]
            .iter()
            .map(|span| span.content.len())
            .sum::<usize>()
            + prefix;
        let (before, after) = line.spans.split_at_mut(first + 1);
        let target = &mut before[first].content;
        match target {
            Cow::Borrowed(text) => {
                let mut joined = String::with_capacity(text.len() + extra);
                joined.push_str(text);
                *target = Cow::Owned(joined);
            }
            Cow::Owned(text) => text.reserve(extra),
        }
        let target = target.to_mut();
        for span in &mut after[..last - first - 1] {
            target.push_str(&std::mem::take(&mut span.content));
        }
        let tail = &mut after[last - first - 1].content;
        match std::mem::take(tail) {
            Cow::Borrowed(text) => {
                target.push_str(&text[..prefix]);
                *tail = Cow::Borrowed(&text[prefix..]);
            }
            Cow::Owned(mut text) => {
                target.push_str(&text[..prefix]);
                text.drain(..prefix);
                *tail = Cow::Owned(text);
            }
        }
    }
    line.spans.retain(|span| !span.content.is_empty());
}

/// Text whose graphemes all sit inside one span and paint one cell each. Most
/// transcript text is this, and it needs no grapheme walk to measure or split.
fn is_plain_ascii(text: &str) -> bool {
    text.is_ascii() && !text.bytes().any(|byte| byte.is_ascii_control())
}

fn painted_cells(text: &str) -> usize {
    if is_plain_ascii(text) {
        return text.len();
    }
    crate::tui::components::text::rendered_width(text)
}

pub(super) fn wrap_line_into(mut line: Line<'static>, width: u16, out: &mut Vec<Line<'static>>) {
    use ratatui::buffer::CellWidth;
    use unicode_segmentation::UnicodeSegmentation;

    // A grapheme can only span a span boundary when a span ends inside one, so
    // plain ASCII (which has no combining or joined clusters) skips the join.
    let plain = line.spans.iter().all(|span| is_plain_ascii(&span.content));
    if plain {
        line.spans.retain(|span| !span.content.is_empty());
    } else {
        join_split_graphemes(&mut line);
    }
    let width = width.max(1) as usize;
    let painted_width: usize = line
        .spans
        .iter()
        .map(|span| painted_cells(&span.content))
        .sum();
    if painted_width <= width {
        out.push(line);
        return;
    }
    let emit = |glyphs: &[(usize, std::ops::Range<usize>, usize)], out: &mut Vec<Line<'static>>| {
        if glyphs.is_empty() {
            return;
        }
        let mut spans = Vec::new();
        let mut i = 0;
        while i < glyphs.len() {
            let source = glyphs[i].0;
            let start = glyphs[i].1.start;
            let mut end = glyphs[i].1.end;
            i += 1;
            while i < glyphs.len() && glyphs[i].0 == source {
                end = glyphs[i].1.end;
                i += 1;
            }
            spans.push(Span::styled(
                line.spans[source].content[start..end].to_owned(),
                line.spans[source].style,
            ));
        }
        let mut wrapped = Line::from(spans).style(line.style);
        wrapped.alignment = line.alignment;
        out.push(wrapped);
    };
    let mut row: Vec<(usize, std::ops::Range<usize>, usize)> = Vec::new();
    let mut row_width = 0;
    let mut last_space = None;
    let mut push = |span_index: usize,
                    range: std::ops::Range<usize>,
                    cells: usize,
                    is_space: bool,
                    out: &mut Vec<Line<'static>>| {
        while row_width + cells > width && row_width > 0 {
            if let Some(cut) = last_space {
                emit(&row[..cut], out);
                row.drain(..=cut);
            } else {
                emit(&row, out);
                row.clear();
            }
            row_width = row.iter().map(|glyph| glyph.2).sum();
            last_space = row
                .iter()
                .rposition(|(index, range, _)| &line.spans[*index].content[range.clone()] == " ");
        }
        if is_space {
            last_space = Some(row.len());
        }
        row.push((span_index, range, cells));
        row_width += cells;
        if cells > width {
            emit(&row, out);
            row.clear();
            row_width = 0;
            last_space = None;
        }
    };
    for (span_index, span) in line.spans.iter().enumerate() {
        if plain {
            for (byte, glyph) in span.content.bytes().enumerate() {
                push(span_index, byte..byte + 1, 1, glyph == b' ', out);
            }
            continue;
        }
        for (byte, grapheme) in span.content.grapheme_indices(true) {
            let cells = if grapheme.contains(char::is_control) {
                0
            } else {
                grapheme.cell_width() as usize
            };
            push(
                span_index,
                byte..byte + grapheme.len(),
                cells,
                grapheme == " ",
                out,
            );
        }
    }
    drop(push);
    emit(&row, out);
}

/// One-line, clipped text for a status badge.
fn badge_text(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(24) {
        Some((end, _)) => format!("{}...", &flat[..end]),
        None => flat,
    }
}

/// Badges for open background tasks, workflow runs, a pending wakeup and an
/// armed monitor.
fn lifecycle_badges(t: &super::reducer::AcpTranscript, now: crate::time::Timestamp) -> Vec<String> {
    let mut badges = Vec::new();
    match t.background_task_count {
        0 => {}
        1 => badges.push("1 task".to_string()),
        n => badges.push(format!("{n} tasks")),
    }
    match t.lifecycle_runs.as_slice() {
        [] => {}
        [run] => {
            let mut badge = "workflow".to_string();
            if let Some(p) = &run.progress {
                if let Some(label) = p.label.as_deref().filter(|l| !l.is_empty()) {
                    badge = format!("{badge} {}", badge_text(label));
                }
                if let (Some(done), Some(total)) = (p.completed, p.total) {
                    badge = format!("{badge} {done}/{total}");
                }
            }
            badges.push(badge);
        }
        runs => badges.push(format!("{} workflows", runs.len())),
    }
    if let Some(w) = t.pending_wakeup.as_ref().filter(|w| w.at > now) {
        let mins = ((w.at - now).whole_seconds() + 59) / 60;
        let mut badge = format!("wakeup in {mins}m");
        if let Some(reason) = w.reason.as_deref().filter(|r| !r.is_empty()) {
            badge = format!("{badge}: {}", badge_text(reason));
        }
        badges.push(badge);
    }
    if let Some(m) = &t.armed_monitor {
        badges.push(match m.description.as_deref().filter(|d| !d.is_empty()) {
            Some(d) => format!("monitor: {}", badge_text(d)),
            None => "monitor".to_string(),
        });
    }
    badges
}

fn render_status(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    dashboard_available: bool,
) {
    let mut spans: Vec<Span> = Vec::new();
    // The preview has no keys to act on a toast, and the status line below
    // already states a pending request.
    if let Some(toast) = state.toast.as_ref().filter(|_| active) {
        let color = match toast.kind {
            super::state::ToastKind::Info => theme.title,
            super::state::ToastKind::Error => theme.error,
        };
        spans.push(Span::styled(
            format!(" {} ", toast.text),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    let pending_url = state.transcript.pending_elicitations.iter().any(|p| {
        matches!(
            p.kind,
            crate::acp::elicitations::ElicitationKind::Url { .. }
        )
    });
    // A preview without Web must keep the attach command whole even on a narrow
    // terminal, so the right-aligned hint and usage yield to it.
    let attach_takes_priority = !active && pending_url && !dashboard_available;
    if pending_url {
        let text = if active {
            "link request pending, a to review".to_string()
        } else {
            crate::tui::home::pending_link_hint_for(&state.session_id, dashboard_available)
        };
        spans.push(Span::styled(
            format!(" {text} "),
            Style::default().fg(theme.title),
        ));
    }
    spans.push(Span::styled(
        format!(" {} ", state.session_id),
        Style::default().fg(theme.accent),
    ));
    if let Some(roots) = state.path_roots.as_ref() {
        spans.push(Span::styled(
            format!("· {} ", roots.project_path),
            Style::default().fg(theme.branch),
        ));
    }
    if let Some(agent) = state.transcript.agent_name.as_deref() {
        spans.push(Span::styled(
            format!("· {agent} "),
            Style::default().fg(theme.hint),
        ));
    }
    if let Some(mode) = state.transcript.current_mode.as_deref() {
        spans.push(Span::styled(
            format!("· {mode} "),
            Style::default().fg(theme.title),
        ));
    }
    for toggle in state.transcript.toggles() {
        let on = toggle.current_value == "on";
        spans.push(Span::styled(
            format!("· {} {} ", toggle.name, if on { "on" } else { "off" }),
            Style::default().fg(if on { theme.title } else { theme.hint }),
        ));
    }
    // Label only: the payload can carry the account email, which has no place
    // in a status bar that lives in screenshots and recordings.
    if let Some(auth) = state.transcript.auth_status.as_ref() {
        let color = if auth.kind == AuthStatusKind::None {
            theme.error
        } else {
            theme.hint
        };
        spans.push(Span::styled(
            format!("· {} ", auth.label),
            Style::default().fg(color),
        ));
    }
    if state.ws.is_none() {
        spans.push(Span::styled(
            "· ○ Disconnected ",
            Style::default().fg(theme.error),
        ));
    } else if state.transcript.connection_unavailable.is_some() {
        spans.push(Span::styled(
            "· ○ Cannot send to agent ",
            Style::default().fg(theme.error),
        ));
    } else if state.host_prompt_intent().is_some() && !state.transcript.turn_active {
        spans.push(Span::styled(
            "· ○ Sending your message ",
            Style::default().fg(theme.hint),
        ));
    } else if !state.native_input_available() {
        let label = if state.can_submit_prompt_intent() {
            "· ○ Agent asleep, send to wake it "
        } else {
            "· ○ Waiting for agent "
        };
        spans.push(Span::styled(label, Style::default().fg(theme.hint)));
    } else if !state.is_working() {
        spans.push(Span::styled(
            "· ● Ready ",
            Style::default().fg(theme.running),
        ));
    }
    if state.is_working() {
        let banner = state.transcript.status_text.as_deref().unwrap_or("working");
        spans.push(Span::styled(
            format!("· {} {banner} ", working_glyph()),
            Style::default().fg(theme.running),
        ));
    }
    if state.transcript.context_primer_pending() {
        spans.push(Span::styled(
            " context lost; include needed context ",
            Style::default().fg(theme.error),
        ));
    }
    if compaction_reminder_due(state) {
        spans.push(Span::styled(
            " context filling; /compact ",
            Style::default().fg(theme.error),
        ));
    }
    if active && state.scroll_offset.get() != u16::MAX {
        spans.push(Span::styled(
            " · G latest ",
            Style::default().fg(theme.hint),
        ));
    }
    for badge in lifecycle_badges(&state.transcript, crate::time::Timestamp::now()) {
        spans.push(Span::styled(
            format!("· {badge} "),
            Style::default().fg(theme.hint),
        ));
    }
    // Plugin status-bar segments and this session's badges; icons, tooltips,
    // and links have no terminal surface.
    let chips = |slot| plugin_ui::by_order(plugin_ui::global_entries(&state.plugin_ui, slot));
    let detail = plugin_ui::by_order(plugin_ui::session_entries(
        &state.plugin_ui,
        UiSlot::DetailBadge,
        &state.session_id,
    ));
    for entry in chips(UiSlot::HeaderStart)
        .into_iter()
        .chain(chips(UiSlot::StatusBar))
        .chain(detail)
    {
        if let Some(text) = plugin_ui::entry_text(entry) {
            spans.push(Span::styled(
                format!(" {text} "),
                plugin_ui::tone_style(plugin_ui::entry_tone(entry), theme),
            ));
        }
    }
    // Right-aligned in its own slice so a long hint can't push it off-screen.
    let mut left_area = area;
    if let Some(usage) = state
        .transcript
        .usage
        .as_ref()
        .filter(|_| !attach_takes_priority)
    {
        let text = format!(" {} ", format_usage(usage));
        let width = text.chars().count() as u16;
        if area.width > width {
            let pct = usage_percent(usage);
            let color = if pct >= USAGE_WARN_PERCENT {
                theme.error
            } else {
                theme.hint
            };
            let meter_area = Rect {
                x: area.x + area.width - width,
                y: area.y,
                width,
                height: area.height,
            };
            left_area.width = area.width - width;
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(text, Style::default().fg(color)))),
                meter_area,
            );
        }
    }
    let hint = if attach_takes_priority {
        ""
    } else if state.choice.is_some() && !state.can_accept_choice() {
        " The agent is not ready for an answer · Esc dismiss · Ctrl+Q exit "
    } else if active
        && state.host_prompt_intent().is_some()
        && matches!(state.focus, Focus::Composer | Focus::Transcript)
    {
        " Ctrl+C stops pending message · Ctrl+Q exit "
    } else if active {
        help_hint(
            state.focus,
            selected_approval_is_choice(state),
            state.visible_notices().next().is_some(),
            if state.focus == Focus::Approval {
                state
                    .selected_approval
                    .as_deref()
                    .is_some_and(|nonce| state.can_decide(nonce))
            } else {
                state.native_input_available()
            },
            state.can_submit_prompt_intent(),
            state.prompt_above.get().is_some(),
        )
    } else {
        " wheel scrolls history "
    };
    let hint_width = hint.chars().count() as u16;
    if left_area.width > hint_width.saturating_add(24) {
        let hint_area = Rect {
            x: left_area.x + left_area.width - hint_width,
            y: left_area.y,
            width: hint_width,
            height: left_area.height,
        };
        left_area.width -= hint_width;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.hint),
            ))),
            hint_area,
        );
    }
    let para = Paragraph::new(Line::from(spans));
    frame.render_widget(para, left_area);
}

/// The banner's frame cadence, as on the home list's running spinner.
const WORKING_GLYPH: Duration = Duration::from_millis(220);

/// Columns the prefixed working hint needs. The chrome row neither wraps nor
/// scrolls, so a narrower composer keeps the half that acts on Enter.
const HINT_WIDTH: u16 = 32;

/// A ticking frame rather than a static dot, so a turn that streams nothing for
/// a while still reads as running. The view repaints while working (see
/// `next_wake`).
fn working_glyph() -> &'static str {
    spinners::dots().set_interval(WORKING_GLYPH).current_frame()
}

const USAGE_WARN_PERCENT: u64 = 90;

/// Rounded context-fill percentage, capped at 100 since agents can report
/// `used > size` transiently (#2927).
fn usage_percent(usage: &SessionUsage) -> u64 {
    if usage.size == 0 {
        return 0;
    }
    (((usage.used as f64 / usage.size as f64) * 100.0).round() as u64).min(100)
}

/// Nudge toward `/compact` at the configured fill, except mid-compaction.
fn compaction_reminder_due(state: &StructuredViewState) -> bool {
    let Some(threshold) = state.compaction_reminder_percent else {
        return false;
    };
    if state.transcript.compacting {
        return false;
    }
    state
        .transcript
        .usage
        .as_ref()
        .is_some_and(|usage| usage.size > 0 && usage_percent(usage) >= u64::from(threshold))
}

/// `12.3k/200k (6%) · $0.42`, matching the web composer.
fn format_usage(usage: &SessionUsage) -> String {
    let mut out = format!(
        "{}/{} ({}%)",
        format_tokens(usage.used),
        format_tokens(usage.size),
        usage_percent(usage)
    );
    if let Some(cost) = &usage.cost {
        let precision = if cost.amount < 1.0 { 4 } else { 2 };
        if cost.currency == "USD" {
            out.push_str(&format!(" · ${:.precision$}", cost.amount));
        } else {
            out.push_str(&format!(" · {:.precision$} {}", cost.amount, cost.currency));
        }
    }
    out
}

fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        let precision = usize::from(n < 10_000);
        format!("{:.precision$}k", n as f64 / 1_000.0)
    } else {
        let precision = if n < 10_000_000 { 2 } else { 1 };
        format!("{:.precision$}M", n as f64 / 1_000_000.0)
    }
}

fn render_composer(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    state: &StructuredViewState,
    active: bool,
    dashboard_available: bool,
) {
    let context: String = if let Some(recall) = &state.recall {
        let total = state.queue.len();
        let pos = total.saturating_sub(recall.index);
        format!(
            "Editing queued message {pos} of {total} (Enter=save, Esc=restore draft, ↑/↓=browse)"
        )
    } else if active && state.is_working() && state.transcript.turn_active {
        // Steering and queueing both stay available mid-turn; say so where the
        // user is typing instead of leaving the composer looking inert. Only a
        // main turn steers or queues: with a background sub-agent alone Enter
        // starts a new turn. The chrome row neither wraps nor scrolls, so a
        // narrower composer keeps the half that names Enter.
        if area.width >= HINT_WIDTH {
            "Working · Enter steers or queues"
        } else {
            "Enter steers or queues"
        }
        .to_string()
    } else if let Some(pending) = state
        .transcript
        .pending_elicitations
        .iter()
        .find(|p| {
            matches!(
                p.kind,
                crate::acp::elicitations::ElicitationKind::Form { .. }
            )
        })
        .filter(|_| !active)
    {
        // Inactive is the Home preview: the composer takes no keys there, so it
        // names the destination that can answer the question.
        crate::tui::home::pending_question_hint_for(
            &state.session_id,
            dashboard_available,
            super::answerable_standalone(&pending.kind),
        )
    } else {
        String::new()
    };
    let chrome_rows = COMPOSER_CHROME_ROWS.min(area.height);
    if !context.is_empty() && chrome_rows > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                context,
                Style::default().fg(if state.recall.is_some() {
                    theme.title
                } else {
                    theme.hint
                }),
            ))),
            Rect {
                height: chrome_rows,
                ..area
            },
        );
    }
    let inner = Rect {
        y: area.y.saturating_add(chrome_rows),
        height: area.height.saturating_sub(chrome_rows),
        ..area
    };
    let prompt_width = inner.width.min(2);
    let prompt_area = Rect {
        width: prompt_width,
        ..inner
    };
    let input_area = Rect {
        x: inner.x.saturating_add(prompt_width),
        width: inner.width.saturating_sub(prompt_width),
        ..inner
    };
    let prompt_color = if state.recall.is_some() {
        theme.waiting
    } else if active {
        theme.title
    } else {
        theme.hint
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "› ",
            Style::default()
                .fg(prompt_color)
                .add_modifier(Modifier::BOLD),
        ))),
        prompt_area,
    );
    if input_area.width > 0 {
        // The preview takes no keys, so its placeholder would advertise typing.
        if active || !state.composer.is_empty() {
            frame.render_widget(&state.composer, input_area);
        }
    }
    // A preview must not plant a caret where the keyboard isn't routed.
    if active
        && matches!(state.focus, Focus::Composer)
        && input_area.width > 0
        && input_area.height > 0
    {
        let cursor = state.composer.screen_cursor();
        let max_x = input_area
            .x
            .saturating_add(input_area.width.saturating_sub(1));
        let max_y = input_area
            .y
            .saturating_add(input_area.height.saturating_sub(1));
        let cursor_x = input_area.x.saturating_add(cursor.col as u16).min(max_x);
        let cursor_y = input_area.y.saturating_add(cursor.row as u16).min(max_y);
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

/// A prompt's text, with where it came from.
fn prompt_text(row: &TranscriptRow) -> String {
    let text = match (&row.origin_plugin, &row.origin_session) {
        (Some(plugin), _) => format!("[plugin {plugin}] {}", row.text),
        (None, Some(session)) => {
            let short: String = session.chars().take(8).collect();
            format!("[session {short}] {}", row.text)
        }
        (None, None) => row.text.clone(),
    };
    if row.attachments.is_empty() {
        return text;
    }
    // So an image-only prompt doesn't look empty.
    format!("{text} [{} attachment(s)]", row.attachments.len())
}

fn user_message_lines<'a>(text: &str, theme: &Theme) -> Vec<Line<'a>> {
    text.split('\n')
        .enumerate()
        .map(|(index, line)| {
            Line::from(vec![
                Span::styled(
                    if index == 0 { "› " } else { "  " },
                    Style::default()
                        .fg(theme.title)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(line.to_string(), Style::default().fg(theme.text)),
            ])
        })
        .collect()
}

fn agent_message_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    render_agent_message_lines(text)
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            line.spans.insert(
                0,
                Span::styled(
                    if index == 0 { "• " } else { "  " },
                    Style::default().fg(theme.hint),
                ),
            );
            line
        })
        .collect()
}

/// Agent reply as theme-neutral markdown, or `…` when it renders empty.
fn render_agent_message_lines(text: &str) -> Vec<Line<'static>> {
    let body = crate::tui::markdown::render(text);
    if text.trim().is_empty() || body.is_empty() {
        return vec![Line::from("…".to_string())];
    }
    body
}

/// The zone and day a cached projection's message times were built in.
pub(super) fn message_day(
    state: &StructuredViewState,
) -> Option<(jiff::tz::TimeZone, jiff::civil::Date)> {
    let zone = state.message_times.as_ref()?.zone();
    let day = crate::tui::message_time::day(&zone, crate::time::Timestamp::now());
    Some((zone, day))
}

/// A row the dashboard shows as the user's own message.
fn is_user_turn_row(kind: TranscriptRowKind) -> bool {
    matches!(
        kind,
        TranscriptRowKind::UserPrompt
            | TranscriptRowKind::UserDiffComments
            | TranscriptRowKind::ElicitationAnswered
    )
}

/// A visible top-level agent reply row.
fn is_agent_reply_row(row: &TranscriptRow, starts: &HashSet<&str>) -> bool {
    match row.kind {
        TranscriptRowKind::Message | TranscriptRowKind::Thinking => true,
        TranscriptRowKind::ToolStart => in_window_parent(row, starts).is_none(),
        _ => false,
    }
}

/// The time line above a message, when message times are on. Imported history has none:
/// the log only knows when it was loaded.
fn message_time_line(
    times: Option<(&jiff::tz::TimeZone, crate::time::Timestamp)>,
    row: &TranscriptRow,
    theme: &Theme,
) -> Option<Line<'static>> {
    let (zone, now) = times.filter(|_| !row.imported)?;
    Some(Line::from(Span::styled(
        format!("  {}", crate::tui::message_time::label(zone, row.at, now)),
        Style::default().fg(theme.dimmed),
    )))
}

/// Per-frame projection switches: whether thinking is expanded, whether key
/// hints are for the interactive view or the Home preview, and where a preview
/// hint sends the user when the Web dashboard is unavailable.
#[derive(Clone)]
struct ProjectionHints {
    full_thinking: bool,
    active: bool,
    dashboard_available: bool,
    session_id: String,
}

/// Project the daemon's transcript rows to lines. Approvals are control state
/// shown in the shelf, not here.
fn transcript_lines(
    transcript: &AcpTranscript,
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
    hints: ProjectionHints,
    tool_output: ToolOutputMode,
    times: Option<(&jiff::tz::TimeZone, crate::time::Timestamp)>,
    tool_diffs: &RefCell<DiffMemo>,
) -> TranscriptText {
    let full_thinking = hints.full_thinking;
    let rows = transcript.rows();
    // One card per tool call at its start row; the last terminal row wins.
    let mut completions: HashMap<&str, &TranscriptRow> = HashMap::new();
    for row in rows {
        if is_tool_terminal(row.kind) {
            if let Some(id) = row.tool_call_id.as_deref() {
                completions.insert(id, row);
            }
        }
    }

    // Child tool calls nest under a parent card present in the window; others
    // stay at top level.
    let starts: HashSet<&str> = rows
        .iter()
        .filter(|row| row.kind == TranscriptRowKind::ToolStart)
        .filter_map(|row| row.tool_call_id.as_deref())
        .collect();
    let mut children: HashMap<&str, Vec<&TranscriptRow>> = HashMap::new();
    for row in rows
        .iter()
        .filter(|r| r.kind == TranscriptRowKind::ToolStart)
    {
        if let Some(parent) = in_window_parent(row, &starts) {
            children.entry(parent).or_default().push(row);
        }
    }
    let blocks = ToolBlocks {
        completions: &completions,
        children: &children,
        subagents: transcript.subagents(),
        theme,
        path_roots,
        tool_output,
        tool_diffs,
        hints: &hints,
    };

    let mut out = TranscriptText::new();
    // The agent's side of a turn carries one time, from its first row, as on the web.
    let mut reply_time_due = true;
    let mut unprompted_turn = None;
    let mut i = 0;
    while i < rows.len() {
        let row = &rows[i];
        out.row_of(group_key(row));
        // A Turn no prompt opened gets its own time too.
        if row.unprompted_turn.is_some() && row.unprompted_turn != unprompted_turn {
            unprompted_turn = row.unprompted_turn;
            reply_time_due = true;
        }
        if is_user_turn_row(row.kind) {
            reply_time_due = true;
            out.extend(message_time_line(times, row, theme));
        } else if reply_time_due && is_agent_reply_row(row, &starts) {
            reply_time_due = false;
            out.extend(message_time_line(times, row, theme));
        }
        match row.kind {
            TranscriptRowKind::Message => {
                // Consecutive chunks of one group form one bubble.
                let group = &row.group_id;
                let mut text = String::new();
                while i < rows.len()
                    && rows[i].kind == TranscriptRowKind::Message
                    && &rows[i].group_id == group
                {
                    rows[i].push_message_text(&mut text);
                    i += 1;
                }
                out.extend(agent_message_lines(&text, theme));
                out.push(Line::default());
                continue;
            }
            TranscriptRowKind::Thinking => {
                let group = &row.group_id;
                let mut text = String::new();
                while i < rows.len()
                    && rows[i].kind == TranscriptRowKind::Thinking
                    && &rows[i].group_id == group
                {
                    text.push_str(&rows[i].text);
                    i += 1;
                }
                if full_thinking {
                    out.extend(thinking_lines(&text, theme));
                } else {
                    out.push(thinking_preview_line(&text));
                }
                out.push(Line::default());
                continue;
            }
            TranscriptRowKind::UserPrompt => {
                out.extend(user_message_lines(&prompt_text(row), theme));
                if let Some(failure) = &row.handoff_failure {
                    let (label, color) = match failure.outcome {
                        PromptHandoffOutcome::Refused => ("Not sent", theme.error),
                        PromptHandoffOutcome::Unknown => ("Outcome unknown", theme.waiting),
                    };
                    out.push(Line::from(vec![
                        Span::styled(format!("  {label}"), Style::default().fg(color)),
                        Span::styled(
                            format!(" ({})", failure.reason.replace('\n', " ")),
                            Style::default().fg(theme.hint),
                        ),
                    ]));
                }
                out.push(Line::default());
            }
            TranscriptRowKind::UserDiffComments => {
                // The assembled markdown the agent received reads as a prompt.
                out.extend(user_message_lines(&row.text, theme));
                out.push(Line::default());
            }
            TranscriptRowKind::ToolStart => {
                if in_window_parent(row, &starts).is_none() {
                    out.extend(blocks.lines(row));
                    out.push(Line::default());
                }
            }
            TranscriptRowKind::ToolComplete
            | TranscriptRowKind::ToolError
            | TranscriptRowKind::ToolStopped => {
                // Rendered with their `tool_start`, which the server or the row merge provides.
            }
            TranscriptRowKind::ElicitationAnswered => {
                if row.elicitation_answers.is_empty() {
                    out.extend(user_message_lines(&row.text, theme));
                } else {
                    for answer in &row.elicitation_answers {
                        out.extend(user_message_lines(
                            &format!("{}: {}", answer.question, answer.answer),
                            theme,
                        ));
                    }
                }
                out.push(Line::default());
            }
            // Empty until the summary arrives; the row only anchors its position.
            TranscriptRowKind::CompactionSummary => {
                if !row.text.is_empty() {
                    out.push(note_line(NoteKind::Info, "Compaction summary"));
                    out.extend(agent_message_lines(&row.text, theme));
                    out.push(Line::default());
                }
            }
            TranscriptRowKind::ContextReset
            | TranscriptRowKind::SessionCleared
            | TranscriptRowKind::Compacted
            | TranscriptRowKind::Summary
            | TranscriptRowKind::Notice
            | TranscriptRowKind::Advisory => {
                let kind = match row.kind {
                    // Failures the user must see.
                    TranscriptRowKind::Notice => NoteKind::Error,
                    TranscriptRowKind::ContextReset | TranscriptRowKind::SessionCleared => {
                        NoteKind::Warning
                    }
                    _ => NoteKind::Info,
                };
                out.push(note_line(kind, &row.text));
                out.push(Line::default());
            }
        }
        i += 1;
    }
    if let ToolOutputMode::Retained(outputs) = tool_output {
        for output in outputs {
            out.push(Line::styled(
                format!(
                    "Retained tool output · completion unavailable · {}",
                    output.tool_call_id
                ),
                Style::default().fg(theme.hint),
            ));
            out.extend(styled_output_lines(&output.text));
            out.push(Line::default());
        }
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "(no events yet, waiting for the agent…)",
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    out
}

/// The identity a transcript row's lines belong to: the group its chunks share,
/// so one bubble stays one anchor, or the row's own id, which a Client may have chosen.
fn group_key(row: &TranscriptRow) -> String {
    match row.kind {
        TranscriptRowKind::Message | TranscriptRowKind::Thinking => {
            format!("group {}", row.group_id)
        }
        _ => format!("row {}", row.id),
    }
}

/// The spawning tool call of `row`, when its card is in the window.
fn in_window_parent<'a>(row: &'a TranscriptRow, starts: &HashSet<&str>) -> Option<&'a str> {
    let parent = row.tool.as_ref()?.parent_tool_call_id.as_deref()?;
    (starts.contains(parent) && row.tool_call_id.as_deref() != Some(parent)).then_some(parent)
}

/// What nested tool rendering needs, shared across the recursion.
struct ToolBlocks<'a> {
    completions: &'a HashMap<&'a str, &'a TranscriptRow>,
    children: &'a HashMap<&'a str, Vec<&'a TranscriptRow>>,
    subagents: &'a [SubagentRecord],
    theme: &'a Theme,
    path_roots: Option<&'a SessionPathRoots>,
    tool_output: ToolOutputMode<'a>,
    tool_diffs: &'a RefCell<DiffMemo>,
    hints: &'a ProjectionHints,
}

impl ToolBlocks<'_> {
    /// A tool card, then its child calls indented below it.
    fn lines(&self, row: &TranscriptRow) -> Vec<Line<'static>> {
        let id = row.tool_call_id.as_deref();
        let record = id.and_then(|id| {
            self.subagents
                .iter()
                .find(|record| record.parent_tool_call_id.as_deref() == Some(id))
        });
        let mut lines = if matches!(self.tool_output, ToolOutputMode::Retained(_)) {
            let completion = id.and_then(|id| self.completions.get(id)).copied();
            retained_tool_lines(row, completion, self.theme, self.path_roots)
        } else {
            let mut card = tool_card_from_rows(row, self.completions);
            // The roster, not the launch call, says whether the child is still
            // active: a stop at turn end must not close a running child's card,
            // and an idle child may never send a reply.
            if let Some(record) = record {
                let stopped = matches!(
                    &card.completed,
                    Some(c) if c.outcome == ToolOutcome::Stopped
                );
                match record.state {
                    SubagentState::Running | SubagentState::RequiresAction if stopped => {
                        card.completed = None;
                    }
                    SubagentState::Idle if card.completed.is_none() || stopped => {
                        card.completed = Some(ToolCompletion {
                            outcome: match record.stop_reason.as_deref() {
                                Some("error") => ToolOutcome::Error,
                                Some("cancelled") => ToolOutcome::Stopped,
                                _ => ToolOutcome::Ok,
                            },
                            content: String::new(),
                            output_redacted: false,
                        });
                    }
                    _ => {}
                }
            }
            if let Some(title) = record
                .and_then(|r| r.title.as_ref())
                .filter(|t| !t.is_empty())
            {
                card.name = title.clone();
            }
            render_tool_lines(
                &card,
                self.theme,
                self.path_roots,
                self.tool_diffs,
                self.hints,
            )
        };
        if let (Some(record), Some(header)) = (record, lines.first_mut()) {
            header.spans.push(subagent_badge(record.state, self.theme));
        }
        for child in id
            .and_then(|id| self.children.get(id))
            .into_iter()
            .flatten()
        {
            for mut line in self.lines(child) {
                line.spans.insert(0, Span::raw("  "));
                lines.push(line);
            }
        }
        lines
    }
}

fn subagent_badge(state: SubagentState, theme: &Theme) -> Span<'static> {
    let (text, color) = match state {
        SubagentState::Running => ("running", theme.running),
        SubagentState::RequiresAction => ("waiting on you", theme.waiting),
        SubagentState::Idle => ("idle", theme.hint),
        SubagentState::Unknown => ("unknown", theme.hint),
    };
    Span::styled(format!(" · {text}"), Style::default().fg(color))
}

/// A thought in full, dimmed so it never competes with the agent's answer.
fn thinking_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    // A thought is quoted, not formatted: markup the parser would swallow as
    // HTML still reads as the model wrote it.
    let body = crate::tui::markdown::render_keeping_html(text);
    if text.trim().is_empty() || body.is_empty() {
        return vec![Line::from(Span::styled(
            "· Thinking: …",
            Style::default()
                .fg(theme.hint)
                .add_modifier(Modifier::DIM | Modifier::ITALIC),
        ))];
    }
    body.into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            line.spans.insert(
                0,
                Span::styled(
                    if index == 0 { "· " } else { "  " },
                    Style::default().fg(theme.hint),
                ),
            );
            line.style = line.style.add_modifier(Modifier::DIM);
            for span in &mut line.spans {
                span.style = span.style.add_modifier(Modifier::DIM);
            }
            line
        })
        .collect()
}

/// One dim preview per thought, for when the transcript is collapsed.
fn thinking_preview_line(text: &str) -> Line<'static> {
    const MAX_CHARS: usize = 120;
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut preview: String = first.chars().take(MAX_CHARS).collect();
    if preview.len() < text.trim().len() {
        preview.push('…');
    }
    Line::from(Span::styled(
        format!("· Thinking: {preview}"),
        Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC),
    ))
}

fn is_tool_terminal(kind: TranscriptRowKind) -> bool {
    matches!(
        kind,
        TranscriptRowKind::ToolComplete
            | TranscriptRowKind::ToolError
            | TranscriptRowKind::ToolStopped
    )
}

fn note_line(kind: NoteKind, text: &str) -> Line<'static> {
    let modifier = match kind {
        NoteKind::Info => Modifier::DIM,
        NoteKind::Warning | NoteKind::Error => Modifier::BOLD,
    };
    Line::from(Span::styled(
        format!("· {text}"),
        Style::default().add_modifier(modifier),
    ))
}

fn retained_tool_lines(
    start: &TranscriptRow,
    completion: Option<&TranscriptRow>,
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
) -> Vec<Line<'static>> {
    let marker = match completion.map(|row| row.kind) {
        Some(TranscriptRowKind::ToolComplete) => "✓ ",
        Some(TranscriptRowKind::ToolError) => "✗ ",
        Some(TranscriptRowKind::ToolStopped) => "◼ ",
        _ => "",
    };
    let mut lines = vec![Line::styled(
        format!("tool {marker}· {}", start.text),
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
    )];
    if let Some(tool) = &start.tool {
        lines.extend(styled_output_lines(&tool.args_preview));
        for diff in &tool.diffs {
            let path = relative_display_path(&diff.path, path_roots);
            if let Some(before) = &diff.old_text {
                lines.push(Line::from(format!("Before: {path}")));
                lines.extend(styled_output_lines(before));
            }
            if let Some(after) = &diff.new_text {
                lines.push(Line::from(format!("After: {path}")));
                lines.extend(styled_output_lines(after));
            }
        }
    }
    if let Some(completion) = completion {
        if completion.async_subagent {
            lines.push(Line::from("runs in background"));
            if completion.output_redacted {
                lines.extend(styled_output_lines(&completion.text));
            }
        } else if completion.output.is_empty() {
            lines.extend(styled_output_lines(&completion.text));
        } else {
            let has_text = completion.output.iter().any(|block| match block {
                ToolOutputBlock::Text { text }
                | ToolOutputBlock::Resource {
                    text: Some(text), ..
                } => !text.is_empty(),
                _ => false,
            });
            if !has_text && !completion.text.is_empty() {
                lines.extend(styled_output_lines(&completion.text));
            }
            lines.extend(styled_output_lines(&summarize_output_blocks(
                &completion.output,
            )));
        }
    }
    lines
}

fn tool_card_from_rows(
    start: &TranscriptRow,
    completions: &HashMap<&str, &TranscriptRow>,
) -> ToolCallRow {
    let tool = start.tool.as_ref();
    let completed = start
        .tool_call_id
        .as_deref()
        .and_then(|id| completions.get(id))
        .map(|term| tool_completion_from_row(term));
    ToolCallRow {
        name: tool
            .map(|t| t.name.clone())
            .unwrap_or_else(|| start.text.clone()),
        kind: tool.map(|t| t.kind.clone()).unwrap_or_default(),
        args: tool.map(|t| t.args_preview.clone()).unwrap_or_default(),
        diffs: tool.map(|t| t.diffs.clone()).unwrap_or_default(),
        presentation: tool.and_then(|t| t.tool_presentation.clone()),
        completed,
    }
}

/// Only `tool_complete` is ok. An async sub-agent launch hides its internal id.
fn tool_completion_from_row(term: &TranscriptRow) -> ToolCompletion {
    let content = if term.async_subagent {
        "runs in background".to_string()
    } else if term.output.is_empty() {
        term.text.clone()
    } else {
        summarize_output_blocks(&term.output)
    };
    ToolCompletion {
        outcome: match term.kind {
            TranscriptRowKind::ToolComplete => ToolOutcome::Ok,
            TranscriptRowKind::ToolStopped => ToolOutcome::Stopped,
            _ => ToolOutcome::Error,
        },
        content,
        output_redacted: term.output_redacted,
    }
}

/// Text summary of output blocks; media becomes a placeholder.
fn summarize_output_blocks(blocks: &[ToolOutputBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            ToolOutputBlock::Text { text } => text.clone(),
            ToolOutputBlock::Image { mime_type, .. } => format!("[image {mime_type}]"),
            ToolOutputBlock::Audio { mime_type, .. } => format!("[audio {mime_type}]"),
            ToolOutputBlock::ResourceLink { name, uri, .. } => format!("[link {name}: {uri}]"),
            ToolOutputBlock::Resource {
                uri,
                text: Some(text),
                ..
            } => format!("{text}\n[resource {uri}]"),
            ToolOutputBlock::Resource {
                uri, text: None, ..
            } => format!("[resource {uri}]"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first `max_chars` chars, or `None` when already short enough.
fn truncate_chars(s: &str, max_chars: usize) -> Option<String> {
    s.char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| s[..byte_idx].to_string())
}

/// Edit payload variants shared with the web tool cards.
const OLD_KEYS: &[&str] = &["old_string", "oldString", "old_str"];
const NEW_KEYS: &[&str] = &["new_string", "newString", "new_str", "content"];

const TOOL_DIFF_MAX_LINES: usize = 20;
const TOOL_PREVIEW_MAX_LINES: usize = 12;

/// Successful tools collapse to one line; others get a per-kind body, or the
/// generic fallback for unknown kinds and unparsable args.
fn render_tool_lines(
    tool: &ToolCallRow,
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
    tool_diffs: &RefCell<DiffMemo>,
    hints: &ProjectionHints,
) -> Vec<Line<'static>> {
    if tool
        .completed
        .as_ref()
        .is_some_and(|completion| completion.outcome == ToolOutcome::Ok)
    {
        return vec![compact_tool_line(tool, theme, path_roots, tool_diffs)];
    }
    let mut lines = Vec::new();
    let mut header = format!(
        "tool {} · {}",
        match tool.completed.as_ref() {
            None => "▶",
            Some(c) => match c.outcome {
                ToolOutcome::Ok => "✓",
                ToolOutcome::Stopped => "◼",
                ToolOutcome::Error => "✗",
            },
        },
        tool_title(tool)
    );
    if let Some(primary) = presented_primary(tool) {
        header.push_str(&format!(" · {primary}"));
    }
    for chip in presentation(tool).into_iter().flat_map(|p| &p.chips) {
        header.push_str(&format!(" [{chip}]"));
    }
    lines.push(Line::from(Span::styled(
        header,
        Style::default().add_modifier(Modifier::BOLD),
    )));

    // Structured per-file diffs win over args-derived diffs.
    if !tool.diffs.is_empty() {
        lines.extend(render_structured_diffs(
            &tool.diffs,
            theme,
            path_roots,
            tool_diffs,
            hints,
        ));
        return lines;
    }

    let args = parse_args_object(&tool.args);
    let body = match tool.kind.as_str() {
        "edit" | "write" => render_edit_body(args.as_ref(), theme, path_roots, tool_diffs, hints),
        "execute" => render_execute_body(args.as_ref(), tool, hints),
        "read" => render_read_body(args.as_ref(), tool, path_roots, hints),
        "delete" => render_delete_body(args.as_ref(), path_roots),
        _ => None,
    };
    lines.extend(body.unwrap_or_else(|| render_generic_body(tool, hints)));
    lines
}

fn compact_tool_line(
    tool: &ToolCallRow,
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
    tool_diffs: &RefCell<DiffMemo>,
) -> Line<'static> {
    let args = parse_args_object(&tool.args);
    let target = if let Some(primary) = presented_primary(tool) {
        Some(primary.to_string())
    } else if let Some(diff) = tool.diffs.first() {
        Some(relative_display_path(&diff.path, path_roots))
    } else {
        display_tool_target(&tool.kind, args.as_ref(), path_roots)
    };
    let mut spans = vec![
        Span::styled("✓ ", Style::default().fg(theme.running)),
        Span::styled(
            tool_title(tool),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(target) = target.filter(|target| !target.is_empty()) {
        spans.push(Span::styled(
            format!(" · {target}"),
            Style::default().fg(theme.hint),
        ));
    }
    let (added, removed) = tool_diff_counts(tool, args.as_ref(), tool_diffs);
    if added > 0 || removed > 0 {
        spans.push(Span::styled(
            format!(" · +{added} -{removed}"),
            Style::default().fg(theme.hint),
        ));
    }
    for chip in presentation(tool).into_iter().flat_map(|p| &p.chips) {
        spans.push(Span::styled(
            format!(" [{chip}]"),
            Style::default().fg(theme.dimmed),
        ));
    }
    if tool.completed.as_ref().is_some_and(|c| c.output_redacted) {
        spans.push(Span::styled(
            " [reply withheld]",
            Style::default().fg(theme.dimmed),
        ));
    }
    Line::from(spans)
}

/// Only an "other" call takes a header; every other kind keeps its own rendering.
fn presentation(tool: &ToolCallRow) -> Option<&crate::acp::state::ToolPresentation> {
    tool.presentation.as_ref().filter(|_| tool.kind == "other")
}

fn tool_title(tool: &ToolCallRow) -> String {
    presentation(tool)
        .and_then(|p| p.label.as_deref())
        .filter(|label| !label.is_empty())
        .unwrap_or(&tool.name)
        .to_string()
}

fn presented_primary(tool: &ToolCallRow) -> Option<&str> {
    presentation(tool)
        .and_then(|p| p.primary.as_deref())
        .filter(|primary| !primary.is_empty())
}

struct ToolDiff {
    added: usize,
    removed: usize,
    shown: Vec<(bool, String)>,
    hidden: usize,
}

impl ToolDiff {
    fn compute(old: &str, new: &str) -> Self {
        let mut diff = Self {
            added: 0,
            removed: 0,
            shown: Vec::new(),
            hidden: 0,
        };
        for change in TextDiff::from_lines(old, new).iter_all_changes() {
            let inserted = match change.tag() {
                ChangeTag::Insert => {
                    diff.added += 1;
                    true
                }
                ChangeTag::Delete => {
                    diff.removed += 1;
                    false
                }
                ChangeTag::Equal => continue,
            };
            if diff.shown.len() >= TOOL_DIFF_MAX_LINES {
                diff.hidden += 1;
                continue;
            }
            let text = change.value();
            let text = text.strip_suffix('\n').unwrap_or(text);
            diff.shown.push((inserted, text.to_string()));
        }
        diff
    }
}

type DiffKey = (u64, usize, usize);

/// Line diffs keyed by edit text. A projection keeps only the entries it
/// looked up.
#[derive(Default)]
pub(super) struct DiffMemo {
    current: HashMap<DiffKey, ToolDiff>,
    previous: HashMap<DiffKey, ToolDiff>,
    #[cfg(test)]
    misses: usize,
}

impl DiffMemo {
    pub(super) fn start_projection(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    pub(super) fn finish_projection(&mut self) {
        self.previous.clear();
    }

    fn get(&mut self, old: &str, new: &str) -> &ToolDiff {
        let mut hasher = DefaultHasher::new();
        old.hash(&mut hasher);
        new.hash(&mut hasher);
        let key = (hasher.finish(), old.len(), new.len());
        self.current.entry(key).or_insert_with(|| {
            self.previous.remove(&key).unwrap_or_else(|| {
                #[cfg(test)]
                {
                    self.misses += 1;
                }
                ToolDiff::compute(old, new)
            })
        })
    }
}

fn tool_diff_counts(
    tool: &ToolCallRow,
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    tool_diffs: &RefCell<DiffMemo>,
) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    let mut count = |old: &str, new: &str| {
        let mut memo = tool_diffs.borrow_mut();
        let diff = memo.get(old, new);
        added += diff.added;
        removed += diff.removed;
    };
    if tool.diffs.is_empty() {
        if let Some(new) = pick_str(args, NEW_KEYS) {
            count(pick_str(args, OLD_KEYS).unwrap_or(""), new);
        }
    } else {
        for diff in &tool.diffs {
            count(
                diff.old_text.as_deref().unwrap_or(""),
                diff.new_text.as_deref().unwrap_or(""),
            );
        }
    }
    (added, removed)
}

fn render_structured_diffs(
    diffs: &[crate::acp::state::DiffPreview],
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
    tool_diffs: &RefCell<DiffMemo>,
    hints: &ProjectionHints,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for diff in diffs {
        let path = relative_display_path(&diff.path, path_roots);
        out.push(Line::from(format!("  {path}")));
        out.extend(diff_lines(
            diff.old_text.as_deref().unwrap_or(""),
            diff.new_text.as_deref().unwrap_or(""),
            theme,
            tool_diffs,
            hints,
        ));
    }
    out
}

/// `None` for non-object or truncated payloads, like the web `parseJsonObject`.
fn parse_args_object(args: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(serde_json::Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn pick_str<'a>(
    args: Option<&'a serde_json::Map<String, serde_json::Value>>,
    keys: &[&str],
) -> Option<&'a str> {
    let args = args?;
    keys.iter().find_map(|k| match args.get(*k) {
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        _ => None,
    })
}

/// `None` without an after-text arg, so the generic renderer takes over.
fn render_edit_body(
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    theme: &Theme,
    path_roots: Option<&SessionPathRoots>,
    tool_diffs: &RefCell<DiffMemo>,
    hints: &ProjectionHints,
) -> Option<Vec<Line<'static>>> {
    let new = pick_str(args, NEW_KEYS)?;
    let old = pick_str(args, OLD_KEYS).unwrap_or("");
    if old.is_empty() && new.is_empty() {
        return None;
    }
    let path = relative_display_path(
        pick_str(args, PATH_KEYS).unwrap_or("(unknown file)"),
        path_roots,
    );
    let mut lines = vec![Line::from(format!("  {path}"))];
    lines.extend(diff_lines(old, new, theme, tool_diffs, hints));
    Some(lines)
}

/// Full-output hint: the interactive view opens the detail with `o`, while the
/// Home preview takes no keys and names the destination that has it.
fn full_output_hint(hints: &ProjectionHints) -> String {
    if hints.active {
        "press `o` for full".to_string()
    } else if hints.dashboard_available {
        "open the Web dashboard for full output".to_string()
    } else {
        format!("`aoe acp attach {}` for full output", hints.session_id)
    }
}

/// Only changed lines, capped at `TOOL_DIFF_MAX_LINES`.
fn diff_lines(
    old: &str,
    new: &str,
    theme: &Theme,
    tool_diffs: &RefCell<DiffMemo>,
    hints: &ProjectionHints,
) -> Vec<Line<'static>> {
    let mut memo = tool_diffs.borrow_mut();
    let diff = memo.get(old, new);
    let mut out: Vec<Line<'static>> = diff
        .shown
        .iter()
        .map(|(inserted, text)| {
            let (sign, color) = if *inserted {
                ("+", theme.diff_add)
            } else {
                ("-", theme.diff_delete)
            };
            Line::from(Span::styled(
                format!("  {sign} {text}"),
                Style::default().fg(color),
            ))
        })
        .collect();
    if diff.hidden > 0 {
        out.push(Line::from(Span::styled(
            format!(
                "  … +{} more diff lines; {}",
                diff.hidden,
                full_output_hint(hints)
            ),
            Style::default().fg(theme.dimmed),
        )));
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "  (no textual changes)",
            Style::default().fg(theme.dimmed),
        )));
    }
    out
}

fn render_execute_body(
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    tool: &ToolCallRow,
    hints: &ProjectionHints,
) -> Option<Vec<Line<'static>>> {
    let command = pick_str(args, CMD_KEYS)?;
    let cmd_lines: Vec<&str> = command.lines().collect();
    let mut lines = vec![Line::from(format!(
        "  $ {}",
        cmd_lines.first().copied().unwrap_or("")
    ))];
    if cmd_lines.len() > 1 {
        lines.push(Line::from(Span::styled(
            format!("    (+{} more command lines)", cmd_lines.len() - 1),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    lines.extend(output_preview_lines(tool, hints));
    Some(lines)
}

fn render_read_body(
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    tool: &ToolCallRow,
    path_roots: Option<&SessionPathRoots>,
    hints: &ProjectionHints,
) -> Option<Vec<Line<'static>>> {
    let path = relative_display_path(pick_str(args, PATH_KEYS)?, path_roots);
    let mut lines = vec![Line::from(format!("  {path}"))];
    lines.extend(output_preview_lines(tool, hints));
    Some(lines)
}

fn render_delete_body(
    args: Option<&serde_json::Map<String, serde_json::Value>>,
    path_roots: Option<&SessionPathRoots>,
) -> Option<Vec<Line<'static>>> {
    let path = relative_display_path(pick_str(args, PATH_KEYS)?, path_roots);
    Some(vec![Line::from(format!("  {path}"))])
}

/// A stopped call was closed by the turn-end sweep, not a failure.
fn empty_output_note(completion: &ToolCompletion, hints: &ProjectionHints) -> String {
    match completion.outcome {
        ToolOutcome::Ok => "  (no output)".to_string(),
        ToolOutcome::Stopped => "  (stopped when the turn ended)".to_string(),
        ToolOutcome::Error if hints.active => "  (tool failed; press `o` for details)".to_string(),
        ToolOutcome::Error if hints.dashboard_available => {
            "  (tool failed; open the Web dashboard for details)".to_string()
        }
        ToolOutcome::Error => format!(
            "  (tool failed; `aoe acp attach {}` for details)",
            hints.session_id
        ),
    }
}

fn output_preview_lines(tool: &ToolCallRow, hints: &ProjectionHints) -> Vec<Line<'static>> {
    let Some(completion) = &tool.completed else {
        return vec![Line::from(Span::styled(
            "  (running…)",
            Style::default().add_modifier(Modifier::DIM),
        ))];
    };
    if completion.content.is_empty() {
        return vec![Line::from(empty_output_note(completion, hints))];
    }
    let mut out = Vec::new();
    let styled = styled_output_lines(&completion.content);
    let total = styled.len();
    for mut line in styled.into_iter().take(TOOL_PREVIEW_MAX_LINES) {
        line.spans.insert(0, Span::raw("  "));
        out.push(line);
    }
    if total > TOOL_PREVIEW_MAX_LINES {
        out.push(Line::from(Span::styled(
            format!(
                "  … +{} more lines; {}",
                total - TOOL_PREVIEW_MAX_LINES,
                full_output_hint(hints)
            ),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    out
}

/// Tool output lines with ANSI SGR styling applied, raw text on parse failure.
fn styled_output_lines(content: &str) -> Vec<Line<'static>> {
    if content.contains('\u{1b}') {
        if let Ok(text) = content.into_text() {
            return text.lines;
        }
    }
    content.lines().map(|l| Line::from(l.to_string())).collect()
}

/// Fallback for unknown kinds: truncated args and output.
fn render_generic_body(tool: &ToolCallRow, hints: &ProjectionHints) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !tool.args.is_empty() {
        let truncated = match truncate_chars(&tool.args, 200) {
            Some(head) => format!("  $ {head}…"),
            None => format!("  $ {}", tool.args),
        };
        lines.push(Line::from(truncated));
    }
    if let Some(completion) = &tool.completed {
        if completion.content.is_empty() {
            lines.push(Line::from(empty_output_note(completion, hints)));
        } else {
            let (body, truncated) = match truncate_chars(&completion.content, 400) {
                Some(head) => (head, true),
                None => (completion.content.clone(), false),
            };
            for mut line in styled_output_lines(&body) {
                line.spans.insert(0, Span::raw("  "));
                lines.push(line);
            }
            if truncated {
                lines.push(Line::from(format!(
                    "  … (output truncated; {})",
                    full_output_hint(hints)
                )));
            }
        }
    }
    lines
}

fn selected_approval_is_choice(state: &StructuredViewState) -> bool {
    let Some(selected) = state.selected_approval.as_deref() else {
        return false;
    };
    state
        .transcript
        .pending_approvals
        .iter()
        .any(|pending| pending.nonce == selected && pending.choice && !pending.options.is_empty())
}

fn help_hint(
    focus: Focus,
    approval_is_choice: bool,
    has_notices: bool,
    native_available: bool,
    prompt_eligible: bool,
    prompt_above: bool,
) -> &'static str {
    match focus {
        Focus::Composer if !prompt_eligible => " Agent not ready, draft kept · Ctrl+Q to exit ",
        Focus::Composer if !native_available => {
            " Enter to wake the agent and send · Ctrl+Q to exit "
        }
        Focus::Composer => " Enter to send · Ctrl+Q to exit ",
        // `render_status` drops the hint unless it has `len + 24` spare columns,
        // so keep these short.
        Focus::Transcript if has_notices => " x dismiss · scroll · p pane · Ctrl+Q exit ",
        Focus::Transcript if prompt_above => " u prompt · p pane · Ctrl+Q exit ",
        Focus::Transcript => " scroll · p pane · Ctrl+Q exit ",
        Focus::Approval if !native_available => " Cannot answer · Ctrl+Q exit ",
        Focus::Approval if approval_is_choice => " a answer · d deny · Esc stop ",
        Focus::Approval => " a allow · A always · d deny · Esc stop ",
        Focus::Pane => " scroll to read · Esc to close ",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::client::HttpClient;
    use crate::acp::state::Event;
    use crate::daemon::{DaemonEndpoint, Source};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn test_state() -> StructuredViewState {
        let endpoint = DaemonEndpoint::new("http://127.0.0.1:8080".into(), None, Source::Env);
        let http = HttpClient::new(endpoint.clone()).unwrap();
        StructuredViewState::new("s-1".into(), endpoint, http, None)
    }

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn joined(lines: &[Line]) -> String {
        lines.iter().map(line_text).collect::<Vec<_>>().join("\n")
    }

    fn render_rows(state: &StructuredViewState, w: u16, h: u16, active: bool) -> Vec<String> {
        render_rows_with(state, w, h, active, true)
    }

    fn render_rows_with(
        state: &StructuredViewState,
        w: u16,
        h: u16,
        active: bool,
        dashboard_available: bool,
    ) -> Vec<String> {
        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal
            .draw(|f| {
                render(
                    f,
                    f.area(),
                    &theme,
                    state,
                    active,
                    false,
                    dashboard_available,
                );
            })
            .expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(w as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    fn render_dump(state: &StructuredViewState, w: u16, h: u16) -> String {
        render_rows(state, w, h, true).concat()
    }

    /// Render once and report where the transcript landed, so a test can check
    /// the row the pane starts on.
    fn render_geometry(state: &StructuredViewState, w: u16, h: u16) -> TranscriptGeometry {
        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        let mut geometry = None;
        terminal
            .draw(|f| {
                geometry = Some(render(f, f.area(), &theme, state, true, false, true));
            })
            .expect("draw");
        geometry.expect("geometry")
    }

    fn server_rows(events: &[Event]) -> Vec<TranscriptRow> {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        let metadata = crate::acp::event_sender::EventMetadata::history();
        for (index, event) in events.iter().enumerate() {
            model.apply_scoped_event(index as u64 + 1, event, &metadata);
        }
        model.rows().to_vec()
    }

    #[test]
    fn certified_clear_keeps_new_prefix_after_marker_without_hiding_history() {
        let message = |text: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(text.into()),
        };
        for cut in [Some(1), None] {
            let mut rows = server_rows(&[
                message("old history"),
                message("new handshake prefix"),
                Event::SessionCleared,
                message("new followup"),
            ]);
            rows[2].clear_after_seq = cut;
            let prefix_id = rows[1].id.clone();
            let mut state = test_state();
            state.transcript.merge_server_rows(rows.clone());
            state.transcript.merge_server_rows(rows);
            let out = render_dump(&state, 100, 30);
            let clear = out.find("Conversation cleared").unwrap();
            let prefix = out.find("new handshake prefix").unwrap();
            assert!(out.find("old history").unwrap() < clear, "{out}");
            assert_eq!(clear < prefix, cut.is_some(), "{out}");
            assert!(prefix < out.find("new followup").unwrap(), "{out}");
            assert_eq!(out.matches("new handshake prefix").count(), 1);
            assert_eq!(
                state.transcript.rows()[if cut.is_some() { 2 } else { 1 }].id,
                prefix_id
            );
        }
    }

    #[test]
    fn a_prompt_whose_handoff_failed_says_so() {
        use crate::acp::state::PromptHandoffFailure;
        for (outcome, want) in [
            (PromptHandoffOutcome::Refused, "  Not sent (worker gone)"),
            (
                PromptHandoffOutcome::Unknown,
                "  Outcome unknown (worker gone)",
            ),
        ] {
            let mut state = test_state();
            state.transcript.set_rows(server_rows(&[
                crate::acp::state::test_support::prompt("do it"),
                Event::PromptHandoffFailed {
                    row_id: "user-seq-1".into(),
                    failure: PromptHandoffFailure {
                        outcome,
                        reason: "worker\ngone".into(),
                        attempt: 1,
                    },
                },
            ]));
            let rendered = project(&state, ToolOutputMode::Compact);
            assert!(rendered.contains(&format!("› do it\n{want}")), "{rendered}");
        }
    }

    #[tokio::test]
    async fn the_prompt_being_answered_stays_in_view() {
        use crate::acp::state::{test_support::prompt, PromptHandoffFailure};
        use crossterm::event::{Event as TerminalEvent, KeyCode};
        let answer = |id: &str| Event::AgentMessageChunk {
            text: "Working on it.\n\n".repeat(10),
            message_id: Some(id.into()),
        };
        let row_id = "user-seq-3".to_string();
        let failure = PromptHandoffFailure {
            outcome: PromptHandoffOutcome::Refused,
            reason: "worker gone".into(),
            attempt: 3,
        };
        let mut state = test_state();
        state.transcript.set_rows(server_rows(&[
            prompt("Fix the build\nand the tests"),
            answer("a-1"),
            prompt("Never sent"),
            Event::PromptHandoffFailed { row_id, failure },
            answer("a-2"),
            prompt("Write it down"),
            answer("a-3"),
        ]));

        // The row right above the transcript, each time that it changes on the way down.
        let mut above = Vec::new();
        render_geometry(&state, 60, 24);
        for line in 0..=state.last_scroll_max.get() {
            state.scroll_offset.set(line);
            let view = render_geometry(&state, 60, 24);
            let top = view.text_area.y as usize;
            assert_eq!(view.first_line - line as usize, top - 7, "a line moved");
            let row = render_rows(&state, 60, 24, true).swap_remove(top - 1);
            if above.last().is_none_or(|(_, last)| *last != row) {
                above.push((line, row));
            }
        }
        let above = above.iter().map(|(line, row)| (*line, row.trim()));
        let want = [
            (0, ""),
            (2, "› Fix the build"),
            // Else "Not sent" would stand below that.
            (23, ""),
            (25, "› Fix the build"),
            (45, ""),
            (47, "› Write it down"),
        ];
        assert_eq!(above.collect::<Vec<_>>(), want);

        state.focus = Focus::Transcript;
        let key = TerminalEvent::Key(KeyCode::Char('u').into());
        super::super::handle_terminal_event(&mut state, key, &mut None)
            .await
            .unwrap();
        assert_eq!(state.scroll_offset.get(), 46);

        // A page of a lower pane would skip the line under the row.
        state.scroll_offset.set(10);
        render_geometry(&state, 60, 20);
        assert_eq!(state.prompt_above.get(), None);
    }

    #[test]
    fn a_held_queue_shows_the_recovery_hint() {
        let mut state = test_state();
        state.queue.push("queued before restart".into());
        let mut row = state.queue.entries()[0].clone();
        row.held = true;
        state.set_queue_snapshot(vec![row]);

        let rendered = render_dump(&state, 80, 24);
        assert!(rendered.contains("Delivery unconfirmed"), "{rendered}");
        assert!(rendered.contains("Ctrl+X clear all"), "{rendered}");
    }

    /// The Home preview takes no keys: a pending question and the queue, jump
    /// and tool hints point at the Web dashboard instead of advertising keys.
    #[test]
    fn an_inactive_preview_points_questions_and_hints_to_the_web_dashboard() {
        let mut state = test_state();
        // A web-form question never opens the native picker.
        state.transcript.pending_elicitations.push(
            crate::tui::structured_view::reducer::PendingElicitation {
                nonce: "n-1".into(),
                message: "Sign in".into(),
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: vec![crate::acp::elicitations::ElicitationQuestion {
                        field_key: "q0".into(),
                        title: Some("Email".into()),
                        description: None,
                        required: true,
                        kind: crate::acp::elicitations::ElicitationFieldKind::FreeText,
                        options: Vec::new(),
                        min_items: None,
                        max_items: None,
                        min_length: None,
                        max_length: None,
                        pattern: None,
                        format: None,
                        minimum: None,
                        maximum: None,
                        default: None,
                        other_for: None,
                    }],
                },
            },
        );
        let mut deadline = None;
        super::super::auto_present_elicitation(&mut state, &mut deadline);
        assert!(state.choice.is_none());
        state.queue.push("queued before restart".into());
        let mut row = state.queue.entries()[0].clone();
        row.held = true;
        state.set_queue_snapshot(vec![row]);
        state.scroll_offset.set(0);

        let rendered = render_rows(&state, 120, 24, false).concat();
        for advertised in ["Enter=pick", "Esc=dismiss", "Ctrl+X", "Ctrl+O", "G latest"] {
            assert!(!rendered.contains(advertised), "{advertised}: {rendered}");
        }
        assert!(
            rendered.contains("The agent has a question. This form needs the Web dashboard."),
            "{rendered}"
        );
        assert!(
            rendered.contains("clear in the Web dashboard"),
            "{rendered}"
        );
    }

    fn form_question(
        title: &str,
        kind: crate::acp::elicitations::ElicitationFieldKind,
        options: &[&str],
    ) -> crate::acp::elicitations::ElicitationQuestion {
        crate::acp::elicitations::ElicitationQuestion {
            field_key: "q0".into(),
            title: Some(title.into()),
            description: None,
            required: true,
            kind,
            options: options
                .iter()
                .map(|label| crate::acp::elicitations::ElicitationOption {
                    value: (*label).into(),
                    label: (*label).into(),
                    description: None,
                    preview: None,
                })
                .collect(),
            min_items: None,
            max_items: None,
            min_length: None,
            max_length: None,
            pattern: None,
            format: None,
            minimum: None,
            maximum: None,
            default: None,
            other_for: None,
        }
    }

    fn pending_form(
        questions: Vec<crate::acp::elicitations::ElicitationQuestion>,
    ) -> crate::tui::structured_view::reducer::PendingElicitation {
        crate::tui::structured_view::reducer::PendingElicitation {
            nonce: "n-1".into(),
            message: "Question".into(),
            kind: crate::acp::elicitations::ElicitationKind::Form { questions },
        }
    }

    /// With Web disabled, the preview's answerable cases route to the standalone
    /// client with the full Session ID, even at narrow widths, and a richer form
    /// says it needs the unavailable Web dashboard.
    #[test]
    fn an_inactive_preview_without_web_gives_the_attach_route() {
        use crate::acp::elicitations::ElicitationFieldKind as Field;
        let id = "12345678-1234-1234-1234-123456789abc";
        let attach = format!("`aoe acp attach {id}`");
        let cases = [
            (
                crate::tui::structured_view::reducer::PendingElicitation {
                    nonce: "u-1".into(),
                    message: "Sign in".into(),
                    kind: crate::acp::elicitations::ElicitationKind::Url {
                        url: "https://example.com".into(),
                        elicitation_id: "el-1".into(),
                    },
                },
                attach.clone(),
            ),
            (
                pending_form(vec![form_question(
                    "Proceed?",
                    Field::SingleSelect,
                    &["Yes", "No"],
                )]),
                attach.clone(),
            ),
            (
                pending_form(vec![form_question("Email", Field::FreeText, &[])]),
                "This form needs the Web dashboard. It is unavailable here.".to_string(),
            ),
        ];
        for (pending, want) in cases {
            let mut state = test_state();
            state.session_id = id.into();
            state.transcript.pending_elicitations.push(pending);
            let rendered = render_rows_with(&state, 60, 24, false, false).concat();
            assert!(rendered.contains(&want), "{want}: {rendered}");
            assert!(
                !rendered.contains("Answer it in the Web dashboard"),
                "{rendered}"
            );
        }
    }

    #[test]
    fn approval_actions_and_hints() {
        use crate::acp::protocol::ApprovalDecisionWire as Decision;

        // Each clickable span must cover exactly its hint and fire its key's
        // intent; a (choice, want) row per shelf variant.
        for (choice, want) in [
            (
                false,
                vec![
                    ("a allow once", Intent::ResolveApproval(Decision::Allow)),
                    ("A always", Intent::ResolveApproval(Decision::AllowAlways)),
                    ("d deny", Intent::ResolveApproval(Decision::Deny)),
                    ("Esc stop", Intent::CancelInFlight),
                ],
            ),
            // A question offers answering instead of the permission vocabulary (#3741).
            (
                true,
                vec![
                    ("a answer", Intent::ResolveApproval(Decision::Allow)),
                    ("d deny", Intent::ResolveApproval(Decision::Deny)),
                    ("Esc stop", Intent::CancelInFlight),
                ],
            ),
        ] {
            let (line, buttons) =
                approval_actions_line(&Theme::default(), true, choice, false, true, "sess-1", true);
            let text = line_text(&line);
            assert!(
                !text.contains('[') && !text.contains(']'),
                "button chrome: {text:?}"
            );
            let got: Vec<(String, Intent)> = buttons
                .into_iter()
                .map(|(offset, width, intent)| {
                    let label = text
                        .chars()
                        .skip(offset as usize)
                        .take(width as usize)
                        .collect();
                    (label, intent)
                })
                .collect();
            let want: Vec<(String, Intent)> =
                want.into_iter().map(|(l, i)| (l.to_string(), i)).collect();
            assert_eq!(got, want, "choice={choice}");
        }
        // The preview shelf has no keyboard, so nothing is clickable; it names
        // Home's real approval binding and sends choice requests to the available
        // destination.
        for (strict, choice, dashboard, want) in [
            (false, false, true, "a to respond"),
            (true, false, true, "A to respond"),
            (false, true, true, "Answer in the Web dashboard"),
            (false, true, false, "`aoe acp attach sess-1` to answer"),
        ] {
            let (line, buttons) = approval_actions_line(
                &Theme::default(),
                false,
                choice,
                strict,
                true,
                "sess-1",
                dashboard,
            );
            assert!(buttons.is_empty());
            assert!(
                line_text(&line).contains(want),
                "{strict} {choice} {dashboard}: {line:?}"
            );
        }
        assert!(help_hint(Focus::Approval, true, false, true, true, false).contains("a answer"));
        assert!(!help_hint(Focus::Approval, true, false, true, true, false).contains("always"));
        assert!(help_hint(Focus::Approval, false, false, true, true, false).contains("A always"));
    }

    /// The wrapped transcript is cached across frames, so it must never serve
    /// text older than its rows or narrower than the frame it paints into.
    #[test]
    fn transcript_cache_follows_rows_and_width() {
        let chunk = |text: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some("m-1".into()),
        };
        let mut state = test_state();
        state.transcript.set_rows(server_rows(&[chunk("alpha")]));
        assert!(render_dump(&state, 60, 12).contains("alpha"));

        state.transcript.set_rows(server_rows(&[chunk("beta")]));
        let dump = render_dump(&state, 60, 12);
        assert!(
            dump.contains("beta") && !dump.contains("alpha"),
            "a replaced transcript must not reuse the cached text: {dump}"
        );

        state
            .transcript
            .set_rows(server_rows(&[chunk(&"wide ".repeat(20))]));
        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        let rows = |width| {
            wrapped_transcript(&state, &theme, width, ToolOutputMode::Compact, true, true)
                .lines
                .len()
        };
        let wide = rows(60);
        assert!(rows(30) > wide, "a narrower frame must re-wrap");
    }

    /// A child's state turns its parent's card on and off with no row delta, so
    /// the roster alone has to invalidate the cached transcript.
    #[test]
    fn transcript_cache_follows_the_subagent_roster() {
        use crate::acp::state::{SubagentRecord, SubagentState};
        let record = |state| SubagentRecord {
            session_id: "child".into(),
            parent_session_id: "s-1".into(),
            parent_tool_call_id: Some("msg-1".into()),
            title: Some("Explore repo".into()),
            description: None,
            state,
            stop_reason: None,
            error: None,
            cancel_capable: true,
            model: None,
            background: false,
            provenance: None,
            runs: 0,
        };
        let mut state = test_state();
        state
            .transcript
            .set_rows(server_rows(&[tool_event("msg-1", "Explore repo", None)]));
        state
            .transcript
            .set_subagents(vec![record(SubagentState::Running)]);
        assert!(
            render_dump(&state, 80, 20).contains("Explore repo · running"),
            "the roster badges the card"
        );

        state
            .transcript
            .set_subagents(vec![record(SubagentState::Idle)]);
        let dump = render_dump(&state, 80, 20);
        assert!(
            dump.contains("Explore repo · idle") && !dump.contains("running"),
            "a roster change must not reuse the cached badges: {dump}"
        );
    }

    #[test]
    fn truncate_chars_is_char_safe() {
        assert_eq!(truncate_chars("hi", 10), None);
        // Byte slicing used to panic on a multi-byte boundary.
        assert_eq!(truncate_chars("abc😀def😀", 4).as_deref(), Some("abc😀"));
        assert_eq!(
            truncate_chars("日本語のテスト", 3).as_deref(),
            Some("日本語")
        );
    }

    #[test]
    fn url_picker_shows_a_long_link_in_full() {
        use super::super::state::{ChoicePicker, ChoicePurpose};
        let url = format!("https://example.com/{}", "a".repeat(280));
        let mut state = test_state();
        state.choice = Some(ChoicePicker {
            title: " Open this link? ".into(),
            context: Some("Sign in".into()),
            options: vec![
                ("open".into(), "Open link".into()),
                ("decline".into(), "Decline".into()),
            ],
            details: Vec::new(),
            selected: 0,
            purpose: ChoicePurpose::ElicitationUrl {
                nonce: "n-1".into(),
                url: url.clone(),
            },
        });
        let dump = render_dump(&state, 80, 40);
        let shown: String = dump
            .lines()
            .flat_map(|line| line.chars())
            .filter(|c| *c == 'a')
            .collect();
        assert!(shown.len() >= 281, "link was cut:\n{dump}");
    }

    #[test]
    fn open_link_is_withheld_until_the_whole_link_fits() {
        use super::super::state::{ChoicePicker, ChoicePurpose};
        let url = format!("https://example.com/{}", "a".repeat(280));
        let mut state = test_state();
        state.choice = Some(ChoicePicker {
            title: " Open this link? ".into(),
            context: Some("Sign in".into()),
            options: vec![
                ("open".into(), "Open link".into()),
                ("decline".into(), "Decline".into()),
            ],
            details: Vec::new(),
            selected: 0,
            purpose: ChoicePurpose::ElicitationUrl {
                nonce: "n-1".into(),
                url,
            },
        });
        let dump = render_dump(&state, 80, 10);
        assert!(dump.contains("Terminal too small"), "{dump}");
        assert!(dump.contains("Decline"), "{dump}");
        assert!(super::super::open_withheld(&state));
        state.choice.as_mut().unwrap().selected = 1;
        assert!(!super::super::open_withheld(&state));
        state.choice.as_mut().unwrap().selected = 0;

        render_dump(&state, 80, 40);
        assert!(!super::super::open_withheld(&state));
    }

    /// The approval shelf has to show the request itself: the tool name and an
    /// elided target in the title are not enough to decide on a command.
    #[tokio::test]
    async fn approval_shelf_shows_the_request_payload() {
        let mut state = test_state();
        state.mark_native_ready_for_test();
        state.transcript.pending_approvals = vec![PendingApproval {
            nonce: "n-1".into(),
            title: "Bash".into(),
            kind: "execute".into(),
            args: r#"{"command":"rm -rf build && make","description":"clean the tree"}"#.into(),
            destructive: true,
            options: Vec::new(),
            choice: false,
        }];
        state.selected_approval = Some("n-1".into());
        state.focus = Focus::Approval;
        let dump = render_dump(&state, 80, 24);
        for want in [
            "$ rm -rf build && make",
            "description: clean the tree",
            "destructive",
            "allow once",
        ] {
            assert!(dump.contains(want), "missing {want:?}:\n{dump}");
        }

        // A payload longer than the shelf keeps the head and counts the rest.
        state.transcript.pending_approvals[0].args = serde_json::json!({
            "command": (0..40)
                .map(|i| format!("step-{i}"))
                .collect::<Vec<_>>()
                .join(" && "),
        })
        .to_string();
        let dump = render_dump(&state, 40, 24);
        assert!(dump.contains("step-0"), "{dump}");
        assert!(dump.contains(" more"), "the rest is counted: {dump}");

        // A shelf clamped by a short terminal clips the paragraph, so the count
        // has to come from the height it really has.
        let dump = render_dump(&state, 40, 12);
        assert!(
            dump.contains(" more"),
            "a clipped body still counts what it dropped: {dump}"
        );
    }

    /// A command that runs over several lines is shown as it will run, not run
    /// together the way a single wrapped line would show it.
    #[test]
    fn approval_shelf_keeps_the_lines_of_a_multiline_command() {
        let mut state = test_state();
        state.transcript.pending_approvals = vec![PendingApproval {
            nonce: "n-1".into(),
            title: "Bash".into(),
            kind: "execute".into(),
            args: serde_json::json!({ "command": "echo ok\nrm -rf build" }).to_string(),
            destructive: false,
            options: Vec::new(),
            choice: false,
        }];
        state.selected_approval = Some("n-1".into());
        state.focus = Focus::Approval;
        let lines = render_rows(&state, 80, 24, true);
        let dump = lines.join("\n");
        assert!(
            lines.iter().any(|line| line.contains("$ echo ok")),
            "the command's pilot line is missing:\n{dump}"
        );
        assert!(
            lines.iter().any(|line| line.contains("rm -rf build")),
            "the command's second line is missing:\n{dump}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("echo ok") && line.contains("rm -rf build")),
            "the command's lines ran together:\n{dump}"
        );
    }

    /// A command's control characters are shown, not dropped: a tab would
    /// otherwise join the words either side of it, and DEL would reach the
    /// terminal as a digit-like glyph.
    #[test]
    fn approval_shelf_shows_control_characters_in_the_command() {
        let cases = [
            ("\t", "echo\u{2409}ok", "the tab is shown as one cell"),
            ("\u{7f}", "echo\u{2421}ok", "DEL is the delete symbol"),
            ("\u{9b}", "echo\u{fffd}ok", "a C1 control is replaced"),
        ];
        for (byte, expected, why) in cases {
            let mut state = test_state();
            state.transcript.pending_approvals = vec![PendingApproval {
                nonce: "n-1".into(),
                title: "Bash".into(),
                kind: "execute".into(),
                args: serde_json::json!({ "command": format!("echo{byte}ok") }).to_string(),
                destructive: false,
                options: Vec::new(),
                choice: false,
            }];
            state.selected_approval = Some("n-1".into());
            state.focus = Focus::Approval;
            let lines = render_rows(&state, 80, 24, true);
            let dump = lines.join("\n");
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "{why} ({expected:?} missing):\n{dump}"
            );
        }
    }

    /// The kind decides the leading argument: a path-based call that also
    /// carries a command string must not promote that string over the path.
    #[test]
    fn approval_body_entries_lead_with_the_kinds_own_target() {
        let row = PendingApproval {
            nonce: "n-1".into(),
            title: "Edit".into(),
            kind: "edit".into(),
            args: serde_json::json!({ "command": "touch /tmp/x", "path": "src/a.rs" }).to_string(),
            destructive: false,
            options: Vec::new(),
            choice: false,
        };
        let target = ToolTarget::Path("src/a.rs");
        let entries = approval_body_entries(&row, Some(&target));
        assert_eq!(
            entries
                .first()
                .map(|(text, primary)| (text.as_str(), *primary)),
            Some(("src/a.rs", true)),
            "the edited path leads: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|(text, primary)| !*primary && text.contains("touch /tmp/x")),
            "the command stays a detail: {entries:?}"
        );
    }

    /// Prompts, answers, and visible agent turns carry one time each.
    /// A stop without output adds no label.
    #[test]
    fn message_times_label_each_prompt_and_turn_once() {
        use crate::acp::approvals::Nonce;
        use crate::acp::elicitations::{ElicitationAnswer, ElicitationOutcome};
        use crate::acp::state::test_support::{chunk, prompt, stopped};
        let answered = Event::ElicitationResolved {
            nonce: Nonce("e-1".into()),
            outcome: ElicitationOutcome::Accepted,
            answers: vec![ElicitationAnswer {
                question: "Proceed?".into(),
                answer: "Yes".into(),
            }],
        };
        let mut model = crate::acp::transcript::TranscriptModel::new();
        for (seq, event) in [
            prompt("Hello."),
            chunk("Looking."),
            Event::ThinkingStarted,
            chunk("Done."),
            answered,
            chunk("Continuing."),
            stopped("prompt_complete"),
            prompt("/usage"),
            stopped("prompt_complete"),
            chunk("The build failed."),
        ]
        .iter()
        .enumerate()
        {
            let at = format!("2001-02-03T04:{:02}:00Z", seq + 5);
            let at = crate::time::Timestamp::parse_rfc3339(&at).ok();
            model.apply_recorded_event(
                seq as u64 + 1,
                event,
                at,
                &crate::acp::event_sender::EventMetadata::history(),
            );
        }
        let mut state = test_state();
        let mut imported = model.into_rows();
        state.transcript.set_rows(imported.clone());
        state.message_times = Some(MessageClock::fixed(jiff::tz::TimeZone::UTC));
        let rows = render_rows(&state, 80, 40, true);
        let labels: Vec<_> = rows
            .iter()
            .filter_map(|r| r.trim().strip_prefix("Feb 3, 2001, "))
            .collect();
        assert_eq!(
            labels,
            ["04:05", "04:06", "04:09", "04:10", "04:12", "04:14"],
            "{rows:?}"
        );

        // Imported history has no send time to show.
        imported.iter_mut().for_each(|row| row.imported = true);
        state.transcript.set_rows(imported);
        let rows = render_rows(&state, 80, 40, true);
        assert!(!rows.iter().any(|r| r.contains("2001")), "{rows:?}");
    }

    /// Two agent messages render as two bubbles; one streamed message
    /// stays whole.
    #[test]
    fn agent_messages_with_different_ids_render_apart() {
        let chunk = |text: &str, id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let mut t = AcpTranscript::new("s-1");
        t.set_rows(server_rows(&[
            chunk("for #4656.", "m-a"),
            chunk("", "m-b"),
            chunk("The waiter has the lock.", "m-b"),
            Event::ThinkingStarted,
            chunk("Build", "m-c"),
            chunk("ing now", "m-c"),
        ]));
        let out = joined(
            &transcript_lines(
                &t,
                &Theme::default(),
                None,
                ProjectionHints {
                    full_thinking: false,
                    active: true,
                    dashboard_available: true,
                    session_id: "s-1".into(),
                },
                ToolOutputMode::Compact,
                None,
                &RefCell::default(),
            )
            .lines,
        );
        assert!(!out.contains("#4656.The waiter"), "{out:?}");
        assert!(
            out.contains("for #4656.") && out.contains("The waiter has the lock."),
            "{out:?}"
        );
        assert!(out.contains("Building now"), "{out:?}");
    }

    /// #5088: each thought renders as one truncated preview line.
    #[test]
    fn thoughts_render_one_preview_line_each() {
        let thought = |text: &str, id: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let long = "é".repeat(130);
        let mut t = AcpTranscript::new("s-1");
        t.set_rows(server_rows(&[
            thought("Weighing ", "t-a"),
            thought("options\nsecond line", "t-a"),
            thought(&long, "t-b"),
        ]));
        let lines: Vec<String> = transcript_lines(
            &t,
            &Theme::default(),
            None,
            ProjectionHints {
                full_thinking: false,
                active: true,
                dashboard_available: true,
                session_id: "s-1".into(),
            },
            ToolOutputMode::Compact,
            None,
            &RefCell::default(),
        )
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .filter(|line: &String| !line.is_empty())
        .collect();
        assert_eq!(
            lines,
            [
                "· Thinking: Weighing options…".to_string(),
                format!("· Thinking: {}…", "é".repeat(120)),
            ]
        );

        // Expanded, the same thoughts render whole: every line, no elision.
        let expanded: Vec<String> = transcript_lines(
            &t,
            &Theme::default(),
            None,
            ProjectionHints {
                full_thinking: true,
                active: true,
                dashboard_available: true,
                session_id: "s-1".into(),
            },
            ToolOutputMode::Compact,
            None,
            &RefCell::default(),
        )
        .lines
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .filter(|line: &String| !line.trim().is_empty())
        .collect();
        let body = expanded.join("\n");
        assert!(body.contains("Weighing options"), "{body:?}");
        assert!(body.contains("second line"), "{body:?}");
        assert!(
            body.contains(&long),
            "the full thought, not a preview: {body:?}"
        );
    }

    /// A thought is a quote, not formatted output: markup inside it must not be
    /// swallowed by the parser and leave the thought looking empty.
    #[test]
    fn an_expanded_thought_keeps_markup_it_quotes() {
        let thought = |text: &str, id: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let mut t = AcpTranscript::new("s-1");
        t.set_rows(server_rows(&[thought(
            "<div>\nCompare both alternatives.\n</div>",
            "t-a",
        )]));
        let body = joined(
            &transcript_lines(
                &t,
                &Theme::default(),
                None,
                ProjectionHints {
                    full_thinking: true,
                    active: true,
                    dashboard_available: true,
                    session_id: "s-1".into(),
                },
                ToolOutputMode::Compact,
                None,
                &RefCell::default(),
            )
            .lines,
        );
        assert!(body.contains("Compare both alternatives."), "{body:?}");
    }

    /// Expanding a thought above the reader grows the transcript under them, so
    /// the row they were reading has to stay at the top of the pane.
    #[test]
    fn expanding_a_thought_keeps_the_reader_on_their_row() {
        let chunk = |text: &str, id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let thought = |text: &str, id: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        let mut state = test_state();
        let mut events = vec![thought(
            "first thought\nweighing the options\nchecking the second one\nsettling on one",
            "t-a",
        )];
        for index in 0..12 {
            events.push(chunk(
                &format!("reply number {index}"),
                &format!("m-{index}"),
            ));
        }
        state.transcript.set_rows(server_rows(&events));

        // Scroll back into the replies, then expand the thought above them. The
        // projection separates rows with blanks, so land on a reply rather than
        // one of them.
        state.scroll_offset.set(2);
        let before = render_geometry(&state, 60, 20);
        let top_before = render_rows(&state, 60, 20, true)[before.text_area.y as usize]
            .trim()
            .to_string();
        assert!(!top_before.is_empty(), "the pane must start on a row");

        state.anchor_scroll_to_top_line();
        state.show_full_thinking = true;
        let after = render_geometry(&state, 60, 20);
        let top_after = render_rows(&state, 60, 20, true)[after.text_area.y as usize]
            .trim()
            .to_string();
        assert_eq!(
            top_after, top_before,
            "the reader keeps the row they were on"
        );
    }

    #[test]
    fn transcript_projection() {
        use crate::acp::approvals::Nonce;
        use crate::acp::elicitations::{ElicitationAnswer, ElicitationOutcome};

        let mut t = AcpTranscript::new("s-1");
        let answer = |question: &str, answer: &str| ElicitationAnswer {
            question: question.into(),
            answer: answer.into(),
        };
        // Approvals are control state: a pending one never leaks into the body.
        t.pending_approvals.push(PendingApproval {
            nonce: "internal-pending".into(),
            title: "Read file".into(),
            kind: "read".into(),
            args: r#"{"path":"src/lib.rs"}"#.into(),
            destructive: false,
            options: Vec::new(),
            choice: false,
        });
        t.set_rows(server_rows(&[
            Event::AgentMessageChunk {
                text: "working on it".into(),
                message_id: None,
            },
            Event::ElicitationResolved {
                nonce: Nonce("e-1".into()),
                outcome: ElicitationOutcome::Accepted,
                answers: vec![answer("Proceed?", "Yes"), answer("Mode", "Fast")],
            },
            Event::ConversationCompactionSummary {
                compaction_id: "c-1".into(),
                text: "kept the codeword".into(),
            },
            Event::ConversationCompactionSummary {
                compaction_id: "c-2".into(),
                text: String::new(),
            },
        ]));
        let out = joined(
            &transcript_lines(
                &t,
                &Theme::default(),
                None,
                ProjectionHints {
                    full_thinking: false,
                    active: true,
                    dashboard_available: true,
                    session_id: "s-1".into(),
                },
                ToolOutputMode::Compact,
                None,
                &RefCell::default(),
            )
            .lines,
        );
        assert_eq!(out.matches("Compaction summary").count(), 1, "{out:?}");
        for want in [
            "working on it",
            "› Proceed?: Yes",
            "› Mode: Fast",
            "· Compaction summary",
            "kept the codeword",
        ] {
            assert!(out.contains(want), "{out:?}");
        }
        assert!(
            !out.contains("Read file") && !out.contains("internal-"),
            "{out:?}"
        );
    }

    #[test]
    fn presentation_replaces_the_tool_name_and_target() {
        let tool = ToolCallRow {
            name: "mcp__x__do".into(),
            kind: "other".into(),
            args: "{}".into(),
            diffs: Vec::new(),
            presentation: Some(crate::acp::state::ToolPresentation {
                label: Some("Search".into()),
                primary: Some("needle".into()),
                chips: vec!["3 hits".into()],
                ..Default::default()
            }),
            completed: Some(ToolCompletion {
                outcome: ToolOutcome::Ok,
                content: String::new(),
                output_redacted: true,
            }),
        };
        let memo = RefCell::new(DiffMemo::default());
        let line = compact_tool_line(&tool, &Theme::default(), None, &memo);
        assert_eq!(
            line_text(&line),
            "✓ Search · needle [3 hits] [reply withheld]"
        );
        let edit = ToolCallRow {
            kind: "edit".into(),
            ..tool
        };
        let line = compact_tool_line(&edit, &Theme::default(), None, &memo);
        assert_eq!(line_text(&line), "✓ mcp__x__do [reply withheld]");
    }

    fn tool_event(id: &str, name: &str, parent: Option<&str>) -> Event {
        Event::ToolCallStarted {
            tool_call: crate::acp::state::ToolCall {
                id: id.into(),
                name: name.into(),
                kind: "other".into(),
                args_preview: String::new(),
                prompt: None,
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: parent.map(Into::into),
                memory_recall: None,
                tool_presentation: None,
                diffs: Vec::new(),
            },
        }
    }

    fn edit_call(n: usize, old: &str, new: &str, done: bool) -> Vec<TranscriptRow> {
        let call_id = format!("tc-{n}");
        let mut start = bench_row(n * 2, n * 2, TranscriptRowKind::ToolStart, "Edit".into());
        start.tool_call_id = Some(call_id.clone());
        start.tool = Some(crate::acp::state::ToolCall {
            id: call_id.clone(),
            name: "Edit".into(),
            kind: "edit".into(),
            args_preview: String::new(),
            prompt: None,
            started_at: crate::time::Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: None,
            diffs: vec![crate::acp::state::DiffPreview {
                path: format!("src/f{n}.rs"),
                old_text: Some(old.into()),
                new_text: Some(new.into()),
                created_at: crate::time::Timestamp::now(),
            }],
        });
        let mut rows = vec![start];
        if done {
            let mut end = bench_row(
                n * 2 + 1,
                n * 2,
                TranscriptRowKind::ToolComplete,
                "ok".into(),
            );
            end.tool_call_id = Some(call_id);
            rows.push(end);
        }
        rows
    }

    fn project(state: &StructuredViewState, mode: ToolOutputMode) -> String {
        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        joined(&wrapped_transcript(state, &theme, 100, mode, true, true).lines)
    }

    fn memo_stats(state: &StructuredViewState) -> (usize, usize) {
        let memo = state.tool_diffs.borrow();
        (memo.misses, memo.current.len() + memo.previous.len())
    }

    fn three_edits() -> Vec<TranscriptRow> {
        [
            edit_call(0, "a\n", "b\n", true),
            edit_call(1, "c\n", "d\n", true),
            edit_call(2, "e\n", "f\n", false),
        ]
        .concat()
    }

    #[test]
    fn compact_projection_diffs_only_edit_texts_it_has_not_seen() {
        let mut state = test_state();
        state.transcript.set_rows(three_edits());
        project(&state, ToolOutputMode::Compact);
        assert_eq!(
            memo_stats(&state),
            (3, 3),
            "first projection diffs each edit"
        );

        for row in edit_call(3, "g\n", "h\n", true) {
            state
                .transcript
                .apply_transcript_delta(1, crate::acp::transcript::TranscriptDelta::Append(row));
        }
        project(&state, ToolOutputMode::Compact);
        assert_eq!(
            memo_stats(&state),
            (4, 4),
            "only the appended edit is diffed"
        );

        let patched = edit_call(2, "e\n", "gamma\n", false).remove(0);
        let delta = crate::acp::transcript::TranscriptDelta::Patch {
            id: patched.id.clone(),
            row: patched,
        };
        state.transcript.apply_transcript_delta(2, delta);
        let text = project(&state, ToolOutputMode::Compact);
        assert!(text.contains("+ gamma") && !text.contains("+ f"), "{text}");
        assert_eq!(
            memo_stats(&state),
            (5, 4),
            "the replaced texts drop their old entry"
        );
    }

    #[test]
    fn retained_projection_and_cache_hits_leave_the_diff_memo_alone() {
        let mut state = test_state();
        let all = three_edits();
        state.transcript.set_rows(all.clone());
        project(&state, ToolOutputMode::Compact);
        assert_eq!(memo_stats(&state), (3, 3));

        state.transcript.set_rows(all[..2].to_vec());
        project(&state, ToolOutputMode::Retained(&[]));
        assert_eq!(
            memo_stats(&state),
            (3, 3),
            "a retained projection never sweeps"
        );

        state.transcript.set_rows(all.clone());
        project(&state, ToolOutputMode::Compact);
        let revision = state.transcript.projection_revision();
        assert!(state
            .transcript_cache
            .borrow()
            .as_ref()
            .is_some_and(|cache| cache.revision == revision));
        project(&state, ToolOutputMode::Compact);
        assert_eq!(memo_stats(&state), (3, 3), "every entry is still reused");

        state.transcript.set_rows(all[..2].to_vec());
        project(&state, ToolOutputMode::Compact);
        assert_eq!(
            memo_stats(&state),
            (3, 1),
            "a row that left the transcript is dropped"
        );
    }

    #[test]
    fn tool_diff_header_and_body_match_the_line_diff() {
        let many: String = (0..25).map(|i| format!("l{i}\n")).collect();
        let mut twenty: Vec<String> = (0..20).map(|i| format!("  + l{i}")).collect();
        twenty.push("  … +5 more diff lines; press `o` for full".into());
        let cases = [
            (
                "a\nb\nc\n",
                "a\nB\nc\nd\n",
                " · +2 -1",
                vec!["  - b".into(), "  + B".into(), "  + d".into()],
            ),
            ("", many.as_str(), " · +25 -0", twenty),
            (
                "same\n",
                "same\n",
                "",
                vec!["  (no textual changes)".to_string()],
            ),
        ];
        for ((old, new, header, want_body), via_args) in
            cases.iter().flat_map(|c| [(c, false), (c, true)])
        {
            let rows = |done| {
                let mut rows = edit_call(0, old, new, done);
                if via_args {
                    let tool = rows[0].tool.as_mut().expect("tool");
                    tool.diffs.clear();
                    tool.args_preview = serde_json::json!({"file_path": "src/f0.rs", "old_string": old, "new_string": new}).to_string();
                }
                rows
            };
            let mut state = test_state();
            state.transcript.set_rows(rows(true));
            let text = project(&state, ToolOutputMode::Compact);
            assert_eq!(text.contains(" · +"), !header.is_empty(), "{text}");
            assert!(text.contains(header), "{text}");

            state.transcript.set_rows(rows(false));
            let text = project(&state, ToolOutputMode::Compact);
            let body: Vec<&str> = text
                .lines()
                .skip_while(|l| *l != "  src/f0.rs")
                .skip(1)
                .filter(|l| !l.trim().is_empty())
                .collect();
            assert_eq!(body, *want_body, "{old:?} via_args={via_args}");
        }
    }

    fn bench_row(id: usize, group: usize, kind: TranscriptRowKind, text: String) -> TranscriptRow {
        TranscriptRow {
            id: format!("r-{id}"),
            seq: id as u64,
            clear_after_seq: None,
            group_id: format!("g-{group}"),
            kind,
            at: crate::time::Timestamp::now(),
            text,
            tool_call_id: None,
            tool: None,
            output: Vec::new(),
            attachments: Vec::new(),
            origin_plugin: None,
            origin_session: None,
            merged_prompt_ids: Vec::new(),
            prompt_seq: None,
            handoff_failure: None,
            diff_comments: None,
            elicitation_answers: Vec::new(),
            async_subagent: false,
            output_redacted: false,
            message_start: false,
            unprompted_turn: None,
            imported: false,
        }
    }

    #[test]
    fn a_retained_async_launch_says_its_reply_was_withheld() {
        let start = bench_row(0, 0, TranscriptRowKind::ToolStart, "Task".into());
        let mut done = bench_row(1, 0, TranscriptRowKind::ToolComplete, "not shared".into());
        done.async_subagent = true;
        for redacted in [false, true] {
            done.output_redacted = redacted;
            let text = retained_tool_lines(&start, Some(&done), &Theme::default(), None)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("runs in background"), "{text}");
            assert_eq!(text.contains("not shared"), redacted, "{text}");
        }
    }

    /// 60% message chunks (groups of 50), 20% tool start/complete pairs (half
    /// Edit calls with 200-line diffs), 10% thinking, 10% user prompts.
    fn bench_rows(n: usize) -> Vec<TranscriptRow> {
        let diff_text = |tag: &str| {
            (0..200)
                .map(|i| format!("line {i} {tag}\n"))
                .collect::<String>()
        };
        let mut rows = Vec::with_capacity(n);
        let (mut msg, mut tool) = (0, 0);
        while rows.len() < n {
            let id = rows.len();
            match id % 10 {
                0..=5 => {
                    let group = msg / 50;
                    let mut row = bench_row(
                        id,
                        group,
                        TranscriptRowKind::Message,
                        format!("chunk {msg} of the agent reply with some words\n"),
                    );
                    row.message_start = msg % 50 == 0;
                    msg += 1;
                    rows.push(row);
                }
                6 | 7 => {
                    let call_id = format!("tc-{tool}");
                    let edit = tool % 2 == 0;
                    let mut start = bench_row(
                        id,
                        id,
                        TranscriptRowKind::ToolStart,
                        if edit { "Edit" } else { "Bash" }.into(),
                    );
                    start.tool_call_id = Some(call_id.clone());
                    start.tool = Some(crate::acp::state::ToolCall {
                        id: call_id.clone(),
                        name: if edit { "Edit" } else { "Bash" }.into(),
                        kind: if edit { "edit" } else { "execute" }.into(),
                        args_preview: String::new(),
                        prompt: None,
                        started_at: crate::time::Timestamp::now(),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        tool_presentation: None,
                        diffs: if edit {
                            vec![crate::acp::state::DiffPreview {
                                path: format!("src/file_{tool}.rs"),
                                old_text: Some(diff_text("old")),
                                new_text: Some(diff_text("new")),
                                created_at: crate::time::Timestamp::now(),
                            }]
                        } else {
                            Vec::new()
                        },
                    });
                    let mut done =
                        bench_row(id + 1, id, TranscriptRowKind::ToolComplete, "ok".into());
                    done.tool_call_id = Some(call_id);
                    tool += 1;
                    rows.push(start);
                    rows.push(done);
                }
                8 => rows.push(bench_row(
                    id,
                    id,
                    TranscriptRowKind::Thinking,
                    "weighing the options".into(),
                )),
                _ => rows.push(bench_row(
                    id,
                    id,
                    TranscriptRowKind::UserPrompt,
                    "please continue".into(),
                )),
            }
        }
        rows.truncate(n);
        rows
    }

    /// One user prompt then one completed Edit per step. Every `big_every`th
    /// edit carries 16 KiB per side, the `cap_diff_text` limit; the rest about
    /// ten lines.
    fn bench_edit_rows(edits: usize, big_every: usize) -> Vec<TranscriptRow> {
        let text = |lines: usize, edit: usize, changed: bool| {
            (0..lines)
                .map(|i| {
                    let tag = if changed && i % 4 == 0 { "new" } else { "old" };
                    format!("    let v{i} = {tag}_{edit}({i});\n")
                })
                .collect::<String>()
        };
        let mut rows = Vec::with_capacity(edits * 3);
        for edit in 0..edits {
            let id = edits * 2 + edit;
            rows.push(bench_row(
                id,
                id,
                TranscriptRowKind::UserPrompt,
                "please continue".into(),
            ));
            let lines = if edit % big_every == 0 {
                16 * 1024 / 30
            } else {
                10
            };
            rows.extend(edit_call(
                edit,
                &text(lines, edit, false),
                &text(lines, edit, true),
                true,
            ));
        }
        rows
    }

    fn time_cache_misses(
        state: &StructuredViewState,
        theme: &Theme,
        frames: usize,
    ) -> (std::time::Duration, std::time::Duration) {
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).expect("terminal");
        let mut times: Vec<_> = (0..frames)
            .map(|_| {
                *state.transcript_cache.borrow_mut() = None;
                let start = std::time::Instant::now();
                terminal
                    .draw(|f| {
                        render(f, f.area(), theme, state, true, false, true);
                    })
                    .expect("draw");
                start.elapsed()
            })
            .collect();
        times.sort();
        (times[frames / 2], times[frames * 99 / 100])
    }

    /// `cargo test --profile dev-release --lib bench_structured_render -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_structured_render() {
        use std::time::Instant;
        const FRAMES: usize = 200;
        let theme = crate::tui::styles::load_theme_with_mode("empire", false);
        for n in [2_000, 20_000] {
            let mut state = test_state();
            state.transcript.set_rows(bench_rows(n));
            let mut terminal = Terminal::new(TestBackend::new(160, 50)).expect("terminal");
            let mut draw = || {
                terminal
                    .draw(|f| {
                        render(f, f.area(), &theme, &state, true, false, true);
                    })
                    .expect("draw");
            };
            draw();
            let mut times: Vec<_> = (0..FRAMES)
                .map(|_| {
                    let start = Instant::now();
                    draw();
                    start.elapsed()
                })
                .collect();
            times.sort();
            println!(
                "render cache-hit rows={n} p50={:?} p99={:?}",
                times[FRAMES / 2],
                times[FRAMES * 99 / 100]
            );
            let (p50, p99) = time_cache_misses(&state, &theme, FRAMES);
            println!("render cache-miss rows={n} p50={p50:?} p99={p99:?}");
        }
        for (edits, big_every) in [(200, 10), (100, 1)] {
            let mut state = test_state();
            state.transcript.set_rows(bench_edit_rows(edits, big_every));
            let (p50, p99) = time_cache_misses(&state, &theme, 50);
            println!("render cache-miss edits={edits} p50={p50:?} p99={p99:?}");
            *state.tool_diffs.borrow_mut() = DiffMemo::default();
            let (cold, _) = time_cache_misses(&state, &theme, 1);
            println!("render cold-memo edits={edits} took={cold:?}");
        }

        let rows = bench_rows(20_000);
        let mut transcript = AcpTranscript::new("s-1");
        let start = Instant::now();
        transcript.merge_server_rows(rows);
        println!("merge_server_rows rows=20000 took={:?}", start.elapsed());
    }
}
