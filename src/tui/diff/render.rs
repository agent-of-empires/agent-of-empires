//! Rendering for the diff view

use ratatui::{
    buffer::CellWidth,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState,
    },
    Frame,
};
use similar::ChangeTag;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{BranchPickerMouse, DiffView};
use crate::git::diff::FileStatus;
use crate::tui::styles::Theme;

/// Display width as the renderer measures it: per grapheme cluster, with graphemes
/// containing control characters dropped.
fn grapheme_width(g: &str) -> usize {
    if g.contains(char::is_control) {
        return 0;
    }
    g.cell_width() as usize
}

/// Truncate a string from the left by display width, adding an ellipsis prefix if it
/// doesn't fit. Never splits a grapheme cluster.
fn truncate_left(s: &str, max_width: usize) -> String {
    if s.graphemes(true).map(grapheme_width).sum::<usize>() <= max_width {
        return s.to_string();
    }
    if max_width <= 1 {
        return ".".to_string();
    }
    let budget = max_width - 1;
    let mut used = 0;
    let mut start = s.len();
    for (idx, g) in s.grapheme_indices(true).rev() {
        used += grapheme_width(g);
        if used > budget {
            break;
        }
        start = idx;
    }
    let skip = s[start..]
        .graphemes(true)
        .take_while(|g| grapheme_width(g) == 0)
        .map(str::len)
        .sum::<usize>();
    let tail = &s[start + skip..];
    format!("\u{2026}{tail}")
}

impl DiffView {
    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        frame.render_widget(Clear, area);
        if self.branch_select.is_some() {
            self.render_with_branch_dialog(frame, area, theme);
        } else {
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Min(10),
                    Constraint::Length(3),
                ])
                .split(area);
            self.render_header(frame, layout[0], theme);
            self.render_content(frame, layout[1], theme);
            self.render_footer(frame, layout[2], theme);
            if self.show_help {
                self.render_help(frame, area, theme);
            }
        }
        if let Some(dialog) = &mut self.warning_dialog {
            dialog.render(frame, area, theme);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block = Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(theme.border));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        let file_count = self.files.len();
        let additions: usize = self.files.iter().map(|f| f.additions).sum();
        let deletions: usize = self.files.iter().map(|f| f.deletions).sum();

        // Get repo name from path
        let repo_name = self
            .repo_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");

        let header = Line::from(vec![
            Span::styled(
                format!("  {} ", repo_name),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("vs ", Style::default().fg(theme.dimmed)),
            Span::styled(&self.base_branch, Style::default().fg(theme.accent)),
            Span::styled(
                if self.base_save.is_some()
                    && self.base_save_branch.as_deref() != Some(self.base_branch.as_str())
                {
                    " [not saved; prior save pending]"
                } else if self.base_save.is_some() {
                    " [saving]"
                } else if self.base_unsaved {
                    " [not saved]"
                } else {
                    ""
                },
                Style::default().fg(theme.waiting),
            ),
            Span::styled("  |  ", Style::default().fg(theme.border)),
            Span::styled(
                format!("{} changed", file_count),
                Style::default().fg(theme.dimmed),
            ),
            Span::styled("  ", Style::default()),
            Span::styled(
                format!("+{}", additions),
                Style::default().fg(theme.diff_add),
            ),
            Span::styled(" ", Style::default()),
            Span::styled(
                format!("-{}", deletions),
                Style::default().fg(theme.diff_delete),
            ),
        ]);

        frame.render_widget(Paragraph::new(header), inner);
    }

    fn render_content(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Split into file list (left) and diff content (right)
        // On small screens, cap file list width so the diff pane gets adequate space
        let effective_file_list_width = self
            .file_list_width
            .min(area.width.saturating_sub(40))
            .max(5);
        let layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(effective_file_list_width),
                Constraint::Min(40),
            ])
            .split(area);

        self.render_file_list(frame, layout[0], theme);
        self.render_diff_content(frame, layout[1], theme);
    }

    fn render_file_list(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block = Block::default()
            .title(" Files ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border))
            .padding(Padding::horizontal(1));

        let inner = block.inner(area);
        self.file_list_inner = inner;
        frame.render_widget(block, area);

        if self.files.is_empty() {
            let msg = Paragraph::new("No changes").style(Style::default().fg(theme.dimmed));
            frame.render_widget(msg, inner);
            return;
        }

        self.ensure_selected_file_visible_in_list(inner.height as usize);
        let start = self.file_list_scroll_offset;
        let visible_rows = inner.height as usize;

        // Available width for the file path text (subtract borders, padding, prefix, status)
        let max_path_width = inner.width.saturating_sub(4) as usize; // "  M " = 4 chars

        let items: Vec<ListItem> = self
            .files
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
            .map(|(i, file)| {
                let is_selected = i == self.selected_file;

                let status_color = match file.status {
                    FileStatus::Added => theme.diff_add,
                    FileStatus::Modified => theme.diff_modified,
                    FileStatus::Deleted => theme.diff_delete,
                    FileStatus::Renamed => theme.diff_header,
                    FileStatus::Copied => theme.diff_header,
                    FileStatus::Untracked => theme.dimmed,
                    FileStatus::Conflicted => theme.diff_modified,
                };

                let style = if is_selected {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.dimmed)
                };

                let prefix = if is_selected { "> " } else { "  " };

                let display_path = if is_selected {
                    // Selected: show full path, truncate from left with ellipsis
                    let full = file.path.to_string_lossy();
                    truncate_left(&full, max_path_width)
                } else {
                    // Not selected: show filename only
                    file.path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("?")
                        .to_string()
                };

                let line = Line::from(vec![
                    Span::styled(prefix, style),
                    Span::styled(
                        format!("{} ", file.status.indicator()),
                        Style::default().fg(status_color),
                    ),
                    Span::styled(display_path, style),
                ]);

                ListItem::new(line)
            })
            .collect();

        let list = List::new(items);
        frame.render_widget(list, inner);
    }

    /// Build one side of a split row: right-justified line number, a +/-/space
    /// marker, and content truncated to `content_w` columns. `None` renders an
    /// empty cell of the same width.
    fn split_cell(
        line: Option<&crate::git::diff::DiffLine>,
        is_left: bool,
        num_width: usize,
        content_w: usize,
        theme: &Theme,
    ) -> Vec<Span<'static>> {
        // Every cell occupies exactly this width (line number + space + marker
        // + padded content) so both columns line up and the divider draws as a
        // straight vertical line regardless of content length.
        let cell_w = num_width + 2 + content_w;
        match line {
            None => vec![Span::raw(" ".repeat(cell_w))],
            Some(l) => {
                let (prefix, style) = match l.tag {
                    ChangeTag::Delete => ("-", Style::default().fg(theme.diff_delete)),
                    ChangeTag::Insert => ("+", Style::default().fg(theme.diff_add)),
                    ChangeTag::Equal => (" ", Style::default().fg(theme.dimmed)),
                };
                let num = if is_left {
                    l.old_line_num
                } else {
                    l.new_line_num
                };
                let num_str = num
                    .map(|n| format!("{:>w$}", n, w = num_width))
                    .unwrap_or_else(|| " ".repeat(num_width));
                // Measure and pad by terminal column width, not scalar count,
                // so wide (CJK/emoji) characters keep the two columns aligned.
                let raw = l.content.trim_end_matches('\n');
                let mut content = if UnicodeWidthStr::width(raw) > content_w {
                    let budget = content_w.saturating_sub(1);
                    let mut used = 0usize;
                    let mut truncated = String::new();
                    for ch in raw.chars() {
                        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                        if used + cw > budget {
                            break;
                        }
                        used += cw;
                        truncated.push(ch);
                    }
                    truncated.push('\u{2026}');
                    truncated
                } else {
                    raw.to_string()
                };
                let used = UnicodeWidthStr::width(content.as_str());
                if used < content_w {
                    content.push_str(&" ".repeat(content_w - used));
                }
                vec![
                    Span::styled(format!("{} ", num_str), Style::default().fg(theme.dimmed)),
                    Span::styled(prefix.to_string(), style),
                    Span::styled(content, style),
                ]
            }
        }
    }

    fn render_diff_content(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let markdown_mode = self
            .markdown_available()
            .then_some(if self.markdown_rendered {
                "Rendered"
            } else {
                "Raw"
            });
        let title = self
            .selected_file()
            .map(|f| match markdown_mode {
                Some(mode) => format!(" {} · {mode} ", f.path.display()),
                None => format!(" {} ", f.path.display()),
            })
            .unwrap_or_else(|| " Diff ".to_string());

        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        let markdown_lines = self
            .current_markdown_source()
            .map(|source| crate::tui::markdown::render_wrapped(source, inner.width));
        if let Some(lines) = markdown_lines {
            self.render_scrollable_lines(frame, area, inner, lines);
            return;
        }

        if let Some(file) = self.files.get(self.selected_file) {
            if let Some(diff) = self.diff_cache.get(&file.path) {
                if diff.is_binary {
                    let msg =
                        Paragraph::new("Binary file").style(Style::default().fg(theme.dimmed));
                    frame.render_widget(msg, inner);
                    return;
                }

                // Compute max line number for dynamic width
                let max_line_num = diff
                    .hunks
                    .iter()
                    .flat_map(|h| &h.lines)
                    .flat_map(|l| l.old_line_num.into_iter().chain(l.new_line_num))
                    .max()
                    .unwrap_or(0);
                let num_width = max_line_num.max(1).ilog10() as usize + 1;
                let blank: String = " ".repeat(num_width);

                let split = self.split_view && inner.width >= 80;
                let half_content_w =
                    ((inner.width as usize).saturating_sub(2) / 2).saturating_sub(num_width + 3);

                // Build all diff lines
                let mut lines: Vec<Line> = Vec::new();

                for hunk in &diff.hunks {
                    let header = format!(
                        "@@ -{},{} +{},{} @@",
                        hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
                    );
                    lines.push(Line::from(Span::styled(
                        header,
                        Style::default().fg(theme.diff_header),
                    )));

                    if split {
                        for row in super::split::build_split_rows(hunk) {
                            let mut spans =
                                Self::split_cell(row.left, true, num_width, half_content_w, theme);
                            spans.push(Span::styled(
                                " \u{2502} ",
                                Style::default().fg(theme.border),
                            ));
                            spans.extend(Self::split_cell(
                                row.right,
                                false,
                                num_width,
                                half_content_w,
                                theme,
                            ));
                            lines.push(Line::from(spans));
                        }
                    } else {
                        for line in &hunk.lines {
                            let (prefix, style) = match line.tag {
                                ChangeTag::Delete => ("-", Style::default().fg(theme.diff_delete)),
                                ChangeTag::Insert => ("+", Style::default().fg(theme.diff_add)),
                                ChangeTag::Equal => (" ", Style::default().fg(theme.dimmed)),
                            };

                            let old_num = line
                                .old_line_num
                                .map(|n| format!("{:>w$}", n, w = num_width))
                                .unwrap_or_else(|| blank.clone());
                            let new_num = line
                                .new_line_num
                                .map(|n| format!("{:>w$}", n, w = num_width))
                                .unwrap_or_else(|| blank.clone());

                            let content = line.content.trim_end_matches('\n');

                            lines.push(Line::from(vec![
                                Span::styled(
                                    format!("{} {} ", old_num, new_num),
                                    Style::default().fg(theme.dimmed),
                                ),
                                Span::styled(prefix, style),
                                Span::styled(content.to_string(), style),
                            ]));
                        }
                    }

                    lines.push(Line::from(""));
                }

                self.render_scrollable_lines(frame, area, inner, lines);
            } else {
                let msg =
                    Paragraph::new("Loading diff...").style(Style::default().fg(theme.dimmed));
                frame.render_widget(msg, inner);
            }
        } else {
            let msg = Paragraph::new("No file selected").style(Style::default().fg(theme.dimmed));
            frame.render_widget(msg, inner);
        }
    }

    fn render_scrollable_lines<'a>(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        inner: Rect,
        lines: Vec<Line<'a>>,
    ) {
        let total_lines = lines.len();
        let visible_lines = inner.height as usize;
        self.total_lines = total_lines.min(u16::MAX as usize) as u16;
        self.visible_lines = inner.height;

        let max_scroll = total_lines.saturating_sub(visible_lines);
        if (self.scroll_offset as usize) > max_scroll {
            self.scroll_offset = max_scroll.min(u16::MAX as usize) as u16;
        }

        let scroll = self.scroll_offset as usize;
        let visible: Vec<Line> = lines.into_iter().skip(scroll).take(visible_lines).collect();
        frame.render_widget(Paragraph::new(visible), inner);

        if total_lines > visible_lines {
            let scrollbar_area = Rect {
                x: area.x + area.width - 1,
                y: area.y + 1,
                width: 1,
                height: area.height.saturating_sub(2),
            };
            let mut scrollbar_state = ScrollbarState::new(max_scroll + 1).position(scroll);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"));
            frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
        }
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(theme.border));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        // Show error or success message, or help text
        let content = if let Some(ref error) = self.error_message {
            Line::from(Span::styled(error, Style::default().fg(theme.error)))
        } else if let Some(ref success) = self.success_message {
            Line::from(Span::styled(success, Style::default().fg(theme.diff_add)))
        } else {
            Line::from(vec![
                Span::styled("j/k", Style::default().fg(theme.accent)),
                Span::styled(": files  ", Style::default().fg(theme.dimmed)),
                Span::styled("h/l", Style::default().fg(theme.accent)),
                Span::styled(": resize  ", Style::default().fg(theme.dimmed)),
                Span::styled("scroll", Style::default().fg(theme.accent)),
                Span::styled(": diff  ", Style::default().fg(theme.dimmed)),
                Span::styled(
                    if self.markdown_available() { "m" } else { "" },
                    Style::default().fg(theme.accent),
                ),
                Span::styled(
                    if self.markdown_available() {
                        if self.markdown_rendered {
                            ": raw  "
                        } else {
                            ": rendered  "
                        }
                    } else {
                        ""
                    },
                    Style::default().fg(theme.dimmed),
                ),
                Span::styled("e/Enter", Style::default().fg(theme.accent)),
                Span::styled(": edit  ", Style::default().fg(theme.dimmed)),
                Span::styled("b", Style::default().fg(theme.accent)),
                Span::styled(": branch  ", Style::default().fg(theme.dimmed)),
                Span::styled("y", Style::default().fg(theme.accent)),
                Span::styled(": copy path  ", Style::default().fg(theme.dimmed)),
                Span::styled("s", Style::default().fg(theme.accent)),
                // Name the layout `s` switches TO, so the hint stays correct
                // once you are already in split view.
                Span::styled(
                    if self.split_view {
                        ": unified  "
                    } else {
                        ": split  "
                    },
                    Style::default().fg(theme.dimmed),
                ),
                Span::styled("?", Style::default().fg(theme.accent)),
                Span::styled(": help  ", Style::default().fg(theme.dimmed)),
                Span::styled("q/Esc", Style::default().fg(theme.accent)),
                Span::styled(": close", Style::default().fg(theme.dimmed)),
            ])
        };

        let paragraph = Paragraph::new(content).alignment(ratatui::layout::Alignment::Center);
        frame.render_widget(paragraph, inner);
    }

    fn render_with_branch_dialog(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Render the normal diff view first
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(10),
                Constraint::Length(3),
            ])
            .split(area);

        self.render_header(frame, layout[0], theme);
        self.render_content(frame, layout[1], theme);
        self.render_footer(frame, layout[2], theme);

        // Render branch selection dialog overlay
        let Some(state) = &self.branch_select else {
            return;
        };

        // Center the dialog. Height caps at 20 but grows to fit when fewer branches;
        // when branches overflow, scroll indicators handle the remainder.
        let dialog_width = 40u16;
        let dialog_height = (state.branches.len() as u16 + 2).clamp(3, 20);
        let dialog_x = (area.width.saturating_sub(dialog_width)) / 2;
        let dialog_y = (area.height.saturating_sub(dialog_height)) / 2;

        let dialog_area = Rect {
            x: area.x + dialog_x,
            y: area.y + dialog_y,
            width: dialog_width,
            height: dialog_height,
        };

        frame.render_widget(Clear, dialog_area);
        let mut mouse = BranchPickerMouse {
            dialog: dialog_area,
            hover: std::mem::take(&mut self.branch_mouse.hover),
            ..Default::default()
        };

        let block = Block::default()
            .title(" Select Branch ")
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .style(Style::default().bg(theme.background));

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let scroll = crate::tui::components::scroll::calculate_scroll(
            state.branches.len(),
            state.selected,
            inner.height as usize,
        );

        let mut lines: Vec<Line> = Vec::new();

        let row_at = |line: usize| Rect::new(inner.x, inner.y + line as u16, inner.width, 1);
        if scroll.has_more_above {
            mouse.more_above = row_at(lines.len());
            lines.push(Line::from(Span::styled(
                format!("  [{} more above]", scroll.scroll_offset),
                Style::default().fg(theme.dimmed),
            )));
        }

        for (i, branch) in state
            .branches
            .iter()
            .enumerate()
            .skip(scroll.scroll_offset)
            .take(scroll.list_visible)
        {
            let is_selected = i == state.selected;
            let is_current = branch == &self.base_branch;

            let style = if is_selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };

            let prefix = if is_selected { "> " } else { "  " };
            let suffix = if is_current { " (current)" } else { "" };

            mouse.rows.push((i, row_at(lines.len())));
            lines.push(Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(branch.as_str(), style),
                Span::styled(suffix, Style::default().fg(theme.dimmed)),
            ]));
        }

        if scroll.has_more_below {
            let remaining = state
                .branches
                .len()
                .saturating_sub(scroll.scroll_offset + scroll.list_visible);
            mouse.more_below = row_at(lines.len());
            lines.push(Line::from(Span::styled(
                format!("  [{} more below]", remaining),
                Style::default().fg(theme.dimmed),
            )));
        }

        frame.render_widget(Paragraph::new(lines), inner);
        if let Some(rect) = mouse.hover.current_in(&mouse.rects()) {
            crate::tui::components::hover::paint_hover_bg(frame, rect, theme.selection);
        }
        self.branch_mouse = mouse;

        // Render scrollbar when branches overflow, matching the diff content pane style
        if state.branches.len() > inner.height as usize {
            let max_scroll = state.branches.len().saturating_sub(inner.height as usize);
            let scrollbar_area = Rect {
                x: dialog_area.x + dialog_area.width - 1,
                y: dialog_area.y + 1,
                width: 1,
                height: dialog_area.height.saturating_sub(2),
            };
            let mut scrollbar_state =
                ScrollbarState::new(max_scroll + 1).position(scroll.scroll_offset);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"));
            frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
        }
    }

    fn render_help(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let dialog_width = 55u16;
        let dialog_height = 21u16;

        let x = area.x + (area.width.saturating_sub(dialog_width)) / 2;
        let y = area.y + (area.height.saturating_sub(dialog_height)) / 2;

        let dialog_area = Rect {
            x,
            y,
            width: dialog_width.min(area.width),
            height: dialog_height.min(area.height),
        };

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .style(Style::default().bg(theme.background))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border))
            .title(" Diff View Help ")
            .title_style(
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            );

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let shortcuts = vec![
            (
                "Navigation",
                vec![
                    ("j/k, ↑/↓", "Navigate between files"),
                    ("PgUp/Dn", "Page up / down in diff"),
                    ("Ctrl+u/d", "Half-page up / down"),
                    ("g/G", "Go to top / bottom of diff"),
                    ("h/l, ←/→", "Shrink / grow file list"),
                ],
            ),
            (
                "Actions",
                vec![
                    ("e/Enter", "Edit file in external editor"),
                    ("b", "Select base branch"),
                    ("r", "Refresh diff"),
                    ("y", "Copy file path to clipboard"),
                    ("s", "Toggle side-by-side (split) layout"),
                    ("m", "Toggle Markdown rendered/raw"),
                ],
            ),
            (
                "Other",
                vec![("?", "Toggle this help"), ("q/Esc", "Close diff view")],
            ),
        ];

        let mut lines: Vec<Line> = Vec::new();

        for (section, keys) in shortcuts {
            lines.push(Line::from(Span::styled(
                section,
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )));
            for (key, desc) in keys {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {:14}", key), Style::default().fg(theme.help_key)),
                    Span::styled(desc, Style::default().fg(theme.text)),
                ]));
            }
            lines.push(Line::from(""));
        }

        let paragraph = Paragraph::new(lines);
        frame.render_widget(paragraph, inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::diff::{DiffFile, DiffHunk, DiffLine, FileContents, FileDiff};
    use crate::tui::diff::BranchSelectState;
    use crate::tui::styles::load_theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::path::PathBuf;

    #[test]
    fn truncate_left_cuts_on_display_width_and_char_boundaries() {
        // (input, max_width, expected)
        let cases = [
            ("src/main.rs", 20, "src/main.rs"),
            ("src/main.rs", 8, "\u{2026}main.rs"),
            ("src/main.rs", 1, "."),
            (
                "\u{65e5}\u{672c}\u{8a9e}/\u{30d5}\u{30a1}\u{30a4}\u{30eb}.rs",
                8,
                "\u{2026}\u{30a4}\u{30eb}.rs",
            ),
            (
                "dir/\u{1f980}\u{1f980}\u{1f980}.rs",
                6,
                "\u{2026}\u{1f980}.rs",
            ),
            // A combining mark is never left orphaned at the cut.
            ("abce\u{301}f", 2, "\u{2026}f"),
            (
                "abc/e\u{301}e\u{301}e\u{301}",
                4,
                "\u{2026}e\u{301}e\u{301}e\u{301}",
            ),
            (
                "abc/e\u{301}e\u{301}e\u{301}",
                3,
                "\u{2026}e\u{301}e\u{301}",
            ),
            // A VS16 emoji sequence widens only as a whole.
            ("dir/\u{2764}\u{fe0f}.rs", 5, "\u{2026}.rs"),
            // Renderer counts each halfwidth voiced mark as a cell: fits by whole-string
            // width (4) but needs 8 cells, so it must truncate.
            (
                "\u{ff76}\u{ff9e}\u{ff77}\u{ff9e}\u{ff78}\u{ff9e}\u{ff79}\u{ff9e}",
                7,
                "\u{2026}\u{ff77}\u{ff9e}\u{ff78}\u{ff9e}\u{ff79}\u{ff9e}",
            ),
            // Control characters are dropped by the renderer, so they measure as zero.
            ("a\tb.rs", 8, "a\tb.rs"),
            ("dir/long\tname.rs", 8, "\u{2026}name.rs"),
            ("dir/\u{2d4f}\u{2d7f}\u{2d3e}.rs", 5, "\u{2026}\u{2d3e}.rs"),
        ];
        for (input, max, expected) in cases {
            let got = truncate_left(input, max);
            assert_eq!(got, expected, "{input:?} at {max}");
            assert!(
                got.graphemes(true).map(grapheme_width).sum::<usize>() <= max.max(1),
                "{input:?} at {max}: {got:?}"
            );
        }
    }

    fn render_to_string(view: &mut DiffView, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let theme = load_theme("empire");
        terminal
            .draw(|f| {
                let area = f.area();
                view.render(f, area, &theme);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn branch_dialog(branches: Vec<String>) -> String {
        let mut view = DiffView::test_default();
        view.branch_select = Some(BranchSelectState {
            branches,
            selected: 0,
        });
        render_to_string(&mut view, 80, 24)
    }

    fn diff_file(path: &str) -> DiffFile {
        DiffFile {
            path: PathBuf::from(path),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
        }
    }

    /// A one-hunk diff over `lines`, each `(tag, old_line_num, new_line_num,
    /// content)`; the trailing newline is added here.
    fn file_diff(
        file: DiffFile,
        lines: Vec<(ChangeTag, Option<usize>, Option<usize>, &str)>,
    ) -> FileDiff {
        let old_lines = lines.iter().filter(|l| l.1.is_some()).count();
        let new_lines = lines.iter().filter(|l| l.2.is_some()).count();
        FileDiff {
            file,
            hunks: vec![DiffHunk {
                old_start: 1,
                old_lines,
                new_start: 1,
                new_lines,
                lines: lines
                    .into_iter()
                    .map(|(tag, old_line_num, new_line_num, content)| DiffLine {
                        tag,
                        old_line_num,
                        new_line_num,
                        content: format!("{content}\n"),
                    })
                    .collect(),
            }],
            is_binary: false,
        }
    }

    /// A view with `file` selected and its diff already cached.
    fn view_showing(file: DiffFile, diff: FileDiff) -> DiffView {
        let mut view = DiffView::test_default();
        view.diff_cache.insert(file.path.clone(), diff);
        view.files = vec![file];
        view.selected_file = 0;
        view
    }

    fn markdown_contents(path: &str, status: FileStatus, old: &str, new: &str) -> FileContents {
        FileContents {
            path: PathBuf::from(path),
            old_path: None,
            status,
            old_content: old.to_string(),
            new_content: new.to_string(),
            patch: String::new(),
            is_binary: false,
        }
    }

    /// A branch list that fits shows no indicators; one that overflows shows
    /// "more below" until the cursor walks down, and then "more above" with the
    /// selection still on screen.
    #[test]
    fn branch_select_indicators_track_the_cursor() {
        let out = branch_dialog((0..3).map(|i| format!("br-{i}")).collect());
        assert!(!out.contains("more above") && !out.contains("more below"));
        for want in ["br-0", "br-1", "br-2"] {
            assert!(out.contains(want), "got:\n{out}");
        }

        let branches: Vec<String> = (0..40).map(|i| format!("branch-{i:02}")).collect();
        let out = branch_dialog(branches.clone());
        assert!(out.contains("more below"), "got:\n{out}");
        assert!(!out.contains("more above"));

        let mut view = DiffView::test_default();
        view.branch_select = Some(BranchSelectState {
            branches,
            selected: 0,
        });
        for _ in 0..39 {
            view.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        }
        let out = render_to_string(&mut view, 80, 24);
        assert!(out.contains("more above"), "got:\n{out}");
        assert!(!out.contains("more below"));
        assert!(
            out.contains("branch-39"),
            "selection must stay visible:\n{out}"
        );
    }

    #[test]
    fn branch_picker_rows_indicators_and_outside_take_clicks() {
        use crate::tui::dialogs::test_render::{draw, find};
        let open = || {
            let mut view = DiffView::test_default();
            view.branch_select = Some(BranchSelectState {
                branches: (0..40).map(|i| format!("branch-{i:02}")).collect(),
                selected: 0,
            });
            view
        };

        let mut view = open();
        let buf = draw(80, 24, |f, theme| view.render(f, f.area(), theme));
        let (x, y) = find(&buf, "branch-02");
        assert!(view.handle_hover(x, y));
        assert_eq!(
            view.branch_select.as_ref().unwrap().selected,
            0,
            "hover only tints"
        );
        view.handle_click(x, y);
        assert!(view.branch_select.is_none());
        assert_eq!(view.base_branch, "branch-02", "a row applies like Enter");

        let mut view = open();
        let buf = draw(80, 24, |f, theme| view.render(f, f.area(), theme));
        let (x, y) = find(&buf, "more below");
        view.handle_click(x, y);
        assert_eq!(view.branch_select.as_ref().unwrap().selected, 1);
        view.handle_click(0, 0);
        assert!(view.branch_select.is_none(), "outside closes like Esc");
        assert_eq!(view.base_branch, "main");
    }

    /// Markdown files render as prose by default, with the source markers gone,
    /// and a deleted one falls back to its base content.
    #[test]
    fn markdown_files_render_formatted_by_default() {
        let mut view = DiffView::test_default();
        view.files = vec![diff_file("README.md")];
        view.file_contents_cache.insert(
            PathBuf::from("README.md"),
            markdown_contents(
                "README.md",
                FileStatus::Modified,
                "",
                "# Preview\n\n- first item\n\n**bold** and `code`",
            ),
        );
        let out = render_to_string(&mut view, 120, 24);
        for want in [
            "README.md \u{b7} Rendered",
            "Preview",
            "\u{2022} first item",
        ] {
            assert!(out.contains(want), "got:\n{out}");
        }
        for leaked in ["# Preview", "**bold**", "`"] {
            assert!(!out.contains(leaked), "{leaked} leaked:\n{out}");
        }

        let mut file = diff_file("removed.markdown");
        file.status = FileStatus::Deleted;
        let mut view = DiffView::test_default();
        view.files = vec![file];
        view.file_contents_cache.insert(
            PathBuf::from("removed.markdown"),
            markdown_contents(
                "removed.markdown",
                FileStatus::Deleted,
                "# Before deletion",
                "",
            ),
        );
        let out = render_to_string(&mut view, 120, 24);
        assert!(out.contains("Before deletion"), "got:\n{out}");
        assert!(!out.contains("# Before deletion"), "got:\n{out}");
    }

    #[test]
    fn raw_markdown_mode_renders_the_ordinary_diff() {
        let file = diff_file("README.md");
        let diff = file_diff(
            file.clone(),
            vec![(ChangeTag::Insert, None, Some(1), "# Raw heading")],
        );
        let mut view = view_showing(file, diff);
        view.markdown_rendered = false;
        view.file_contents_cache.insert(
            PathBuf::from("README.md"),
            markdown_contents("README.md", FileStatus::Modified, "", "# Raw heading"),
        );

        let out = render_to_string(&mut view, 120, 24);
        for want in ["README.md \u{b7} Raw", "# Raw heading", "@@ -1,0 +1,1 @@"] {
            assert!(out.contains(want), "got:\n{out}");
        }
    }

    #[test]
    fn file_list_keeps_the_selected_file_visible_after_scroll() {
        let selected = diff_file("src/file_14.rs");
        let diff = file_diff(
            selected.clone(),
            vec![(
                ChangeTag::Equal,
                Some(1),
                Some(1),
                "selected file diff content",
            )],
        );
        let mut view = DiffView::test_default();
        view.diff_cache.insert(selected.path.clone(), diff);
        view.files = (0..20)
            .map(|i| diff_file(&format!("src/file_{i:02}.rs")))
            .collect();
        view.selected_file = 14;

        let out = render_to_string(&mut view, 100, 16);
        assert!(out.contains("> M src/file_14.rs"), "got:\n{out}");
        assert!(out.contains("selected file diff content"), "got:\n{out}");
    }

    #[test]
    fn split_view_renders_both_sides_around_one_divider() {
        let file = diff_file("example.txt");
        let diff = file_diff(
            file.clone(),
            vec![
                (ChangeTag::Delete, Some(1), None, "OLDCONTENT"),
                (ChangeTag::Insert, None, Some(1), "NEWCONTENT"),
            ],
        );
        let mut view = view_showing(file, diff);
        view.split_view = true;

        let out = render_to_string(&mut view, 120, 24);
        for want in ["\u{2502}", "OLDCONTENT", "NEWCONTENT"] {
            assert!(out.contains(want), "got:\n{out}");
        }
    }

    /// Deliberately varied left-content lengths: an unpadded column would put
    /// the divider at different offsets. The divider is " | " (spaces on both
    /// sides), which panel borders never are, so the search finds only splits.
    #[test]
    fn split_view_aligns_every_divider_into_one_column() {
        let file = diff_file("a.txt");
        let diff = file_diff(
            file.clone(),
            vec![
                (ChangeTag::Equal, Some(1), Some(1), "short"),
                (
                    ChangeTag::Delete,
                    Some(2),
                    None,
                    "a considerably longer line of content",
                ),
                (ChangeTag::Insert, None, Some(2), "x"),
                (ChangeTag::Equal, Some(3), Some(3), "mid length"),
            ],
        );
        let mut view = view_showing(file, diff);
        view.split_view = true;

        let out = render_to_string(&mut view, 200, 20);
        let cols: Vec<usize> = out.lines().filter_map(|l| l.find(" \u{2502} ")).collect();
        assert!(
            cols.len() >= 3,
            "expected a divider per split row: {cols:?}"
        );
        assert!(
            cols.iter().all(|&c| c == cols[0]),
            "dividers must align: {cols:?}\n{out}"
        );
    }
}
