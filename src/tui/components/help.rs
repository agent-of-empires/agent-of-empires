//! Help overlay component.
//!
//! The overlay claims most of the viewport, flows the shortcut sections
//! across as many columns as the width allows, and scrolls vertically
//! when even a single column does not fit. Sizing is driven by viewport
//! dimensions so the same render path works on a 24-row phone and a
//! 60-row desktop.

use ratatui::prelude::*;
use ratatui::widgets::*;
use unicode_width::UnicodeWidthStr;

use crate::session::config::SortOrder;
use crate::tui::styles::Theme;

/// Width of the key column, in cells. 11 fits the longest key strings
/// in either keymap (`Home/End/G`, `Shift+drag` = 10 cells) with one
/// cell of padding before the description.
const KEY_FIELD_WIDTH: usize = 11;
/// Cells of left indent before each shortcut row.
const ROW_INDENT: usize = 2;
/// Space between adjacent columns.
const COLUMN_GAP: u16 = 3;
/// Horizontal padding inside the dialog border.
const INNER_PADDING_X: u16 = 1;
/// Below this viewport width the overlay drops its margins and uses the
/// whole area; otherwise a tiny phone viewport loses too many cells to
/// chrome.
const SMALL_VIEWPORT_WIDTH: u16 = 40;
/// Same idea for height: drop top/bottom margin below this.
const SMALL_VIEWPORT_HEIGHT: u16 = 16;

/// `(key, description)` literals as the owned rows a section holds.
fn owned<const N: usize>(rows: [(&str, &str); N]) -> Vec<(String, String)> {
    rows.map(|(key, desc)| (key.to_string(), desc.to_string()))
        .to_vec()
}

fn shortcuts(strict: bool, live_on_enter: bool) -> Vec<(&'static str, Vec<(String, String)>)> {
    use crate::tui::home::bindings::{self, HelpSection as Sec};

    let (enter_desc, tab_desc) = if live_on_enter {
        ("Live mode (send keys to agent)", "Attach to tmux session")
    } else {
        ("Attach to tmux session", "Live mode (send keys to agent)")
    };

    // Action rows are generated from the shared keybinding registry, bucketed
    // by section in table order, so the help labels can never drift from the
    // actual bindings. `label` formats each chord for the active mode.
    let mut actions: Vec<(String, String)> = Vec::new();
    let mut attention: Vec<(String, String)> = Vec::new();
    let mut views: Vec<(String, String)> = Vec::new();
    let mut other: Vec<(String, String)> = Vec::new();
    for b in bindings::BINDINGS {
        let Some(help) = &b.help else { continue };
        // The unread toggle is fully removed when the feature is off, so the
        // help overlay shouldn't advertise a dead key (unlike the sort-gated
        // Attention rows, which stay listed because that's a transient view
        // state, not a disabled feature).
        if b.id == bindings::ActionId::ToggleUnread && !crate::session::unread_enabled() {
            continue;
        }
        let label = bindings::label(b.id, strict);
        if label.is_empty() {
            continue;
        }
        let row = (label, help.desc.to_string());
        match help.section {
            Sec::Actions => actions.push(row),
            Sec::Attention => attention.push(row),
            Sec::Views => views.push(row),
            Sec::Other => other.push(row),
        }
    }

    // The activation keys lead the Actions section and swap descriptions with the attach mode.
    let mut actions_rows: Vec<(String, String)> = [
        (bindings::ActionId::Activate, enter_desc),
        (bindings::ActionId::ActivateAlt, tab_desc),
    ]
    .into_iter()
    .map(|(id, desc)| (bindings::label(id, strict), desc.to_string()))
    .filter(|(label, _)| !label.is_empty())
    .collect();
    actions_rows.append(&mut actions);

    // Rows with no single registry binding. Tips has no global hotkey at all
    // (it is palette / badge driven), so `?` would not document it otherwise.
    views.push(("< >".to_string(), "Resize list panel".to_string()));
    other.extend(owned([
        ("Shift+drag", "Select text in preview"),
        ("Drag", "Select + copy preview (live mode)"),
        ("Click link", "Open underlined preview link or URL"),
        ("\u{1f4a1}", "Tips (badge, or Ctrl+K \u{2192} \"tips\")"),
    ]));

    // Bare `h` snoozes on a session row and collapses on a group header, so the
    // collapse row can advertise it in both modes.
    let nav_collapse = "h/\u{2190}";
    let navigation = owned([
        ("j/\u{2193}", "Move down"),
        ("k/\u{2191}", "Move up"),
        (nav_collapse, "Collapse group"),
        ("l/\u{2192}", "Expand group"),
        ("Home/End/G", "Go to top / bottom"),
        ("PgUp/Dn", "Move 10 (also Shift+\u{2191}/\u{2193}, { })"),
    ]);

    let actions_title = if strict {
        "Actions (strict mode)"
    } else {
        "Actions"
    };
    let attention_title = "Attention";
    vec![
        ("Navigation", navigation),
        (actions_title, actions_rows),
        (attention_title, attention),
        ("Views", views),
        ("Other", other),
    ]
}

struct HelpSection {
    title: &'static str,
    rows: Vec<(String, String)>,
}

fn build_sections(strict: bool, sort_order: SortOrder, live_on_enter: bool) -> Vec<HelpSection> {
    let raw = shortcuts(strict, live_on_enter);
    let sort_label = format!("(current sort: {})", sort_order.label());
    raw.into_iter()
        .map(|(title, keys)| {
            let mut rows: Vec<(String, String)> = keys;
            if title == "Views" {
                rows.push((String::new(), sort_label.clone()));
            }
            HelpSection { title, rows }
        })
        .collect()
}

/// Minimum width a column needs to render every row of every section
/// without truncating the description.
fn min_column_width(sections: &[HelpSection]) -> u16 {
    let row_width = sections
        .iter()
        .flat_map(|s| s.rows.iter().map(|(_, d)| d.width()))
        .max()
        .unwrap_or(0)
        + ROW_INDENT
        + KEY_FIELD_WIDTH;
    let title_width = sections.iter().map(|s| s.title.width()).max().unwrap_or(0);
    row_width.max(title_width) as u16
}

/// Pick a column count that fits `inner_width` while giving each column
/// at least `min_col` cells. Capped at `max_cols` so we never produce
/// more columns than there are sections.
fn pick_columns(inner_width: u16, min_col: u16, max_cols: usize) -> usize {
    if max_cols == 0 {
        return 0;
    }
    let mut n = 1usize;
    while n < max_cols {
        let candidate = (n + 1) as u16;
        let gaps = COLUMN_GAP.saturating_mul(candidate - 1);
        let total = candidate.saturating_mul(min_col).saturating_add(gaps);
        if total <= inner_width {
            n += 1;
        } else {
            break;
        }
    }
    n
}

/// Spread `n` sections across `n_cols` columns, preserving reading
/// order. Returns one Vec of section indices per column.
///
/// The split is by section count rather than by height: with the small
/// number of sections in the help (currently 4) and similar densities,
/// count-based balancing keeps left-to-right reading intact and
/// produces close-to-equal column heights in practice. Height-based
/// bin-packing would have to reorder sections to do better.
fn distribute_sections(n: usize, n_cols: usize) -> Vec<Vec<usize>> {
    if n == 0 {
        return vec![Vec::new(); n_cols.max(1)];
    }
    let n_cols = n_cols.clamp(1, n);
    let per_col = n / n_cols;
    let extra = n % n_cols;
    let mut cols: Vec<Vec<usize>> = Vec::with_capacity(n_cols);
    let mut idx = 0;
    for c in 0..n_cols {
        let count = per_col + if c < extra { 1 } else { 0 };
        cols.push((idx..idx + count).collect());
        idx += count;
    }
    cols
}

fn render_column_lines(
    sections: &[HelpSection],
    indices: &[usize],
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    for (i, &si) in indices.iter().enumerate() {
        let section = &sections[si];
        lines.push(Line::from(Span::styled(
            section.title.to_string(),
            Style::default().fg(theme.accent).bold(),
        )));
        for (key, desc) in &section.rows {
            let pad = KEY_FIELD_WIDTH.saturating_sub(key.width());
            let key_cell = format!("{}{}{}", " ".repeat(ROW_INDENT), key, " ".repeat(pad));
            lines.push(Line::from(vec![
                Span::styled(key_cell, Style::default().fg(theme.waiting)),
                Span::styled(desc.clone(), Style::default().fg(theme.text)),
            ]));
        }
        if i + 1 != indices.len() {
            lines.push(Line::from(""));
        }
    }
    lines
}

fn compute_dialog_area(area: Rect) -> Rect {
    // Reserve a small constant margin so the overlay almost fills the
    // viewport but still leaves a visual frame around it on every
    // sensible terminal size. On a 100-cell-wide terminal that leaves
    // 96 cells for the dialog, which is enough for the canonical 2-col
    // layout (two ~43-cell columns plus borders and gap).
    let margin_x = if area.width < SMALL_VIEWPORT_WIDTH {
        0
    } else {
        (area.width / 40).clamp(1, 4)
    };
    let margin_y = if area.height < SMALL_VIEWPORT_HEIGHT {
        0
    } else {
        (area.height / 30).clamp(1, 2)
    };
    Rect {
        x: area.x + margin_x,
        y: area.y + margin_y,
        width: area.width.saturating_sub(2 * margin_x),
        height: area.height.saturating_sub(2 * margin_y),
    }
}

fn split_footer(inner: Rect) -> (Rect, Option<Rect>) {
    if inner.height < 3 {
        return (inner, None);
    }
    let lines_area = Rect {
        height: inner.height - 1,
        ..inner
    };
    let footer = Rect {
        x: inner.x,
        y: inner.y + inner.height - 1,
        width: inner.width,
        height: 1,
    };
    (lines_area, Some(footer))
}

pub struct HelpOverlay;

impl HelpOverlay {
    /// Render the help overlay. `scroll` is mutated in place: it is
    /// clamped to the valid range so that overshoot from input handlers
    /// (for example, treating `End` as `u16::MAX`) is naturally
    /// corrected on the next paint.
    pub fn render(
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        sort_order: SortOrder,
        strict_hotkeys: bool,
        live_on_enter: bool,
        scroll: &mut u16,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let dialog_area = compute_dialog_area(area);
        frame.render_widget(Clear, dialog_area);

        let sections = build_sections(strict_hotkeys, sort_order, live_on_enter);

        let version = format!(" Agent of Empires v{} ", env!("CARGO_PKG_VERSION"));
        let block = Block::default()
            .style(Style::default().bg(theme.background))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border))
            .title(Line::styled(
                " Keyboard Shortcuts ",
                Style::default().fg(theme.title).bold(),
            ))
            .title_bottom(Line::styled(version, Style::default().fg(theme.dimmed)).right_aligned());

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let (content_area, footer_area) = split_footer(inner);
        let usable_width = content_area.width.saturating_sub(2 * INNER_PADDING_X);

        let min_col = min_column_width(&sections);
        let n_cols = pick_columns(usable_width, min_col, sections.len()).max(1);
        let distribution = distribute_sections(sections.len(), n_cols);
        let columns: Vec<Vec<Line>> = distribution
            .iter()
            .map(|idxs| render_column_lines(&sections, idxs, theme))
            .collect();

        let max_col_height = columns.iter().map(|c| c.len()).max().unwrap_or(0) as u16;
        let max_scroll = max_col_height.saturating_sub(content_area.height);
        *scroll = (*scroll).min(max_scroll);
        let scroll_offset = *scroll;

        if n_cols > 0 && usable_width > 0 {
            let total_gap = COLUMN_GAP.saturating_mul(n_cols as u16 - 1);
            let base = usable_width.saturating_sub(total_gap) / n_cols as u16;
            let extra = usable_width.saturating_sub(total_gap) % n_cols as u16;

            let mut x = content_area.x + INNER_PADDING_X;
            for (i, lines) in columns.into_iter().enumerate() {
                let w = base + if (i as u16) < extra { 1 } else { 0 };
                if w == 0 {
                    continue;
                }
                let col_area = Rect {
                    x,
                    y: content_area.y,
                    width: w,
                    height: content_area.height,
                };
                let paragraph = Paragraph::new(lines).scroll((scroll_offset, 0));
                frame.render_widget(paragraph, col_area);
                x = x.saturating_add(w).saturating_add(COLUMN_GAP);
            }
        }

        if let Some(footer) = footer_area {
            let mut hint = String::from("?/q/Esc close");
            if max_scroll > 0 {
                hint.push_str(&format!(
                    "    ↑/↓ scroll  PgUp/PgDn page  g/G top/bottom  [{}/{}]",
                    scroll_offset, max_scroll
                ));
            }
            let footer_para = Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.dimmed),
            )));
            let footer_inner = Rect {
                x: footer.x + INNER_PADDING_X,
                y: footer.y,
                width: footer.width.saturating_sub(2 * INNER_PADDING_X),
                height: footer.height,
            };
            frame.render_widget(footer_para, footer_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_section_groups_triage_bindings() {
        // The Attention section bundles snooze/archive/pin so users see them
        // together instead of scattered across Navigation and Actions.
        for strict in [false, true] {
            let all = shortcuts(strict, false);
            let attention = all
                .iter()
                .find(|(name, _)| name.starts_with("Attention"))
                .expect("Attention section should exist");
            let (_, keys) = attention;
            for needle in ["Toggle pin", "Snooze", "Archive"] {
                assert!(
                    keys.iter().any(|(_, desc)| desc.contains(needle)),
                    "Attention section should mention {needle} (strict={strict})"
                );
            }
            // And those should no longer live in Actions or Navigation.
            for other_section in ["Navigation", "Actions", "Actions (strict mode)"] {
                if let Some((_, other)) = all.iter().find(|(n, _)| *n == other_section) {
                    for needle in ["Toggle pin", "Snooze", "Archive"] {
                        assert!(
                            !other.iter().any(|(_, desc)| desc.contains(needle)),
                            "{other_section} should not still contain {needle} \
                             (strict={strict})"
                        );
                    }
                }
            }
        }
    }
}
