//! Rendering for NewSessionDialog

use ratatui::prelude::*;
use ratatui::widgets::*;
use tui_input::Input;
use unicode_width::UnicodeWidthChar;

use super::{NewSessionDialog, FIELD_HELP, HELP_DIALOG_WIDTH, WT_WORKSPACE_FIELD};
use crate::tui::components::{
    focused_input_spans, input_scroll, profile_cycler_spans, render_text_field,
    render_text_field_with_ghost, render_tool_config_overlay, rendered_width,
    set_prefixed_input_cursor_position, tool_cycler_spans, tool_row_suffix_spans,
    truncate_to_width, visible_slice, ListPicker,
};
use crate::tui::styles::Theme;

/// What [`NewSessionDialog::render_list_field`] needs to draw one editable
/// list: the two it serves differ only in wording and whether the add/edit
/// input offers a ghost completion.
struct ListField<'a> {
    label: &'static str,
    /// Plural noun in the collapsed `[N <unit>]` summary.
    unit: &'static str,
    hint: &'static str,
    empty_hint: &'static str,
    entries: &'a [String],
    selected: usize,
    expanded: bool,
    editing: Option<&'a Input>,
    adding_new: bool,
    ghost: Option<String>,
    focused: bool,
}

/// The first row of a field's rect: fields reserve a spacer row below their
/// content, which the hover tint leaves alone.
fn label_row(rect: Rect) -> Rect {
    Rect {
        height: rect.height.min(1),
        ..rect
    }
}

/// A main-form toggle: `Label: [x] text`, accented while on.
fn checkbox_line(
    label: &'static str,
    on: bool,
    text: &'static str,
    focused: bool,
    theme: &Theme,
) -> Line<'static> {
    let label_style = if focused {
        Style::default().fg(theme.accent).underlined()
    } else {
        Style::default().fg(theme.text)
    };
    let (checkbox, checkbox_style, text_style) = if on {
        (
            "[x]",
            Style::default().fg(theme.accent).bold(),
            Style::default().fg(theme.accent),
        )
    } else {
        (
            "[ ]",
            Style::default().fg(theme.dimmed),
            Style::default().fg(theme.dimmed),
        )
    };
    Line::from(vec![
        Span::styled(label, label_style),
        Span::raw(" "),
        Span::styled(checkbox, checkbox_style),
        Span::styled(text, text_style),
    ])
}

/// Hoverable rows of a config overlay: list entries first, since the list
/// field's own rect spans them, then each field's label row.
fn overlay_hover_rects(entries: &[(usize, Rect)], fields: &[(usize, Rect)]) -> Vec<Rect> {
    entries
        .iter()
        .map(|(_, r)| *r)
        .chain(fields.iter().map(|(_, r)| label_row(*r)))
        .collect()
}

const PROMPT_MAX_ROWS: usize = 4;
/// The Ctrl+O editor is as wide as the New Session dialog it opens over.
const PROMPT_EDITOR_WIDTH: u16 = 80;

/// Splits `text` into rows of at most `cols` display cells, as `(index of
/// the row's first char, row text)`. A newline starts a row; a long line
/// breaks after its last space that fits, else mid-word. A row that fills
/// the width is followed by an empty one, which is where the cursor goes.
/// Untrusted characters show as in [`prompt_display`], one char per char.
pub(super) fn wrap_prompt(text: &str, cols: usize) -> Vec<(usize, String)> {
    let cols = cols.max(1);
    let cells = |row: &[char]| row.iter().map(|c| c.width().unwrap_or(0)).sum::<usize>();
    let mut rows: Vec<(usize, Vec<char>)> = vec![(0, Vec::new())];
    let mut count = 0;
    for (index, ch) in text.chars().enumerate() {
        count = index + 1;
        if ch == '\n' {
            rows.push((index + 1, Vec::new()));
            continue;
        }
        let ch = prompt_display_char(ch);
        let width = ch.width().unwrap_or(0);
        let (first, row) = rows.last_mut().expect("one row");
        if !row.is_empty() && cells(row) + width > cols {
            let after_space = row.iter().rposition(|c| *c == ' ').map(|p| p + 1);
            let split = after_space
                .filter(|&p| cells(&row[p..]) + width <= cols)
                .unwrap_or(row.len());
            let carried = row.split_off(split);
            let next = *first + split;
            rows.push((next, carried));
        }
        rows.last_mut().expect("one row").1.push(ch);
    }
    if rows.last().is_some_and(|(_, row)| cells(row) >= cols) {
        rows.push((count, Vec::new()));
    }
    rows.into_iter()
        .map(|(first, row)| (first, row.into_iter().collect()))
        .collect()
}

/// Provider text is untrusted: one cell per char, with newlines shown as `⏎`
/// and other control or bidi characters replaced, so nothing can move the
/// terminal or reorder the line.
fn prompt_display(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' => '⏎',
            c => prompt_display_char(c),
        })
        .collect()
}

fn prompt_display_char(c: char) -> char {
    match c {
        c if c.is_control() => '\u{fffd}',
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
        c => c,
    }
}

/// Hard-wraps `line` into rows of at most `cols` display cells. Zero-width
/// chars stay on the current row so they never start one by themselves.
pub(super) fn wrap_cells(line: &str, cols: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used > 0 && used + w > cols {
            rows.push(String::new());
            used = 0;
        }
        rows.last_mut().expect("one row").push(c);
        used += w;
    }
    rows
}

/// The open yes/no question, laid out for the hint area. The answers go on
/// the question's last row.
struct ConfirmPrompt {
    question: Vec<Line<'static>>,
    /// Choice, column and label of each answer.
    answers: [(bool, u16, Span<'static>); 2],
}

impl NewSessionDialog {
    fn confirm_prompt(&self, theme: &Theme, cols: u16) -> Option<ConfirmPrompt> {
        let lost: Vec<&str> = [
            "without a sandbox",
            "without a worktree",
            "with Yolo mode on",
            "in the terminal view",
        ]
        .into_iter()
        .zip(self.weaker())
        .filter_map(|(words, lost)| lost.then_some(words))
        .collect();
        let (text, selected) = match (self.confirm_create_dir, self.confirm_host_fork) {
            (Some(selected), _) => ("⚠ Path does not exist. Create?".to_string(), selected),
            (None, Some(selected)) if !lost.is_empty() => (
                format!(
                    "⚠ {} would run {}. Start it that way?",
                    self.selected_tool(),
                    lost.join(", ")
                ),
                selected,
            ),
            (None, Some(selected)) => (
                "⚠ Sandbox is your default. Fork on the host?".to_string(),
                selected,
            ),
            (None, None) => return None,
        };
        let answer = |choice: bool, label| {
            let style = if choice == selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.dimmed)
            };
            Span::styled(label, style)
        };
        let (yes, no) = (answer(true, "[y]es"), answer(false, "[N]o"));
        let [yes_width, no_width] = [&yes, &no].map(|span| span.width() as u16);
        let mut question: Vec<Line> = wrap_prompt(&text, cols as usize)
            .into_iter()
            .map(|(_, row)| Line::styled(row, Style::default().fg(theme.error)))
            .collect();
        let mut yes_x = match question.last().map_or(0, Line::width) as u16 {
            0 => 0,
            question_width => question_width + 1,
        };
        if yes_x > 0 && yes_x + yes_width + 1 + no_width > cols {
            question.push(Line::default());
            yes_x = 0;
        }
        Some(ConfirmPrompt {
            question,
            answers: [(true, yes_x, yes), (false, yes_x + yes_width + 1, no)],
        })
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // Rebuilt every frame: a layout change moves every later field, so a
        // stale rect points at the wrong row. Clearing here also empties them
        // while an overlay replaces the main form.
        self.focusable_rects.clear();
        self.list_entry_rects.clear();
        self.confirm_create_rects.clear();
        self.hover_rects.clear();

        if self.sandbox_config_mode {
            self.render_sandbox_config(frame, area, theme);
            return;
        }

        if self.tool_config_mode {
            self.render_tool_config(frame, area, theme);
            return;
        }

        if self.worktree_config_mode {
            self.render_worktree_config(frame, area, theme);
            return;
        }

        let has_tool_selection = self.available_tools.len() > 1;
        self.drawn_fields = Some(self.field_indices());
        let fields = self.field_indices();
        let dialog_width = 80;
        // Captured before the loop below shadows `area` per field, or the
        // centered pickers anchor to whichever row it last held.
        let full_area = area;
        // A profile description adds a line under the name; computed once so
        // the constraint and the renderer agree on the height.
        let profile_field_height: u16 = if self.selected_profile_description().is_some() {
            2
        } else {
            1
        };

        let mut constraints = Vec::new();
        if self.prompt_origin.is_some() {
            // From and attribution lines, then the Prompt row.
            constraints.extend([Constraint::Length(2), Constraint::Length(1)]);
        }
        // Path, Profile, then Agent and Title; the Agent row shows even when there is nothing to pick.
        constraints.push(Constraint::Length(1));
        if fields.profile != super::FieldIndices::ABSENT {
            constraints.push(Constraint::Length(profile_field_height));
        }
        constraints.push(Constraint::Length(1));
        // The plugin offers' row, sized once the rest of the form is known.
        let offers_at = constraints.len();
        constraints.push(Constraint::Length(0));
        constraints.push(Constraint::Length(1));
        for (field, height) in [
            (fields.issue_text, 1),
            (fields.more, 1),
            (fields.structured, 1),
            (fields.yolo, 1),
            (fields.mcp_access, 1),
            (fields.worktree, 1),
            (fields.sandbox, 1),
            (fields.group, 1),
        ] {
            if field != super::FieldIndices::ABSENT {
                constraints.push(Constraint::Length(height));
            }
        }
        constraints.push(Constraint::Length(1)); // Spacer

        // Inner width is 76: dialog width less borders and margin. The hint
        // line reserves 2 rows so per-field hints wrap instead of truncating.
        let error_lines: u16 = if let Some(error) = &self.error_message {
            let inner_width = (dialog_width - 4) as usize;
            let error_text = format!("✗ Error: {}", error);
            let needed = (error_text.len() as u16).div_ceil(inner_width as u16);
            needed.clamp(2, 6)
        } else {
            2
        };
        let confirm = self.confirm_prompt(theme, dialog_width.min(area.width).saturating_sub(4));
        let confirm_lines = confirm.as_ref().map_or(0, |c| c.question.len() as u16);
        constraints.push(Constraint::Min(error_lines.max(confirm_lines))); // Hints/errors

        let fields_height: u16 = constraints
            .iter()
            .map(|c| match c {
                Constraint::Length(n) => *n,
                Constraint::Min(n) => *n,
                _ => 0,
            })
            .sum();
        // A profile's custom agent of the same name is available, so it needs no plugin.
        let missing: Vec<Line> = super::missing_agent_rows(
            self.missing_plugin_agents.iter().filter(|offer| {
                !self.available_tools.contains(&offer.agent)
                    || self.unavailable_agent.as_ref() == Some(&offer.agent)
            }),
            dialog_width.min(area.width).saturating_sub(4) as usize,
            area.height.saturating_sub(fields_height + 4) as usize,
        )
        .into_iter()
        .map(|row| Line::styled(row, Style::default().fg(theme.dimmed)))
        .collect();
        constraints[offers_at] = Constraint::Length(missing.len() as u16);
        let dialog_height = fields_height + missing.len() as u16 + 4; // +2 border, +2 margin

        if self.render_open_picker(
            frame,
            area,
            dialog_width,
            dialog_height,
            "New Session",
            theme,
        ) {
            return;
        }
        let block = crate::tui::dialogs::dialog_block(" New Session ", theme);
        let (_, inner) = crate::tui::dialogs::render_dialog_frame(
            frame,
            area,
            dialog_width,
            dialog_height,
            block,
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        let mut ci = 0; // chunk index

        if let Some(origin) = &self.prompt_origin {
            let from = format!(
                "From {} · {} · {}",
                origin.provider, origin.source_ref, origin.reason
            );
            let lines = vec![
                Line::styled(prompt_display(&from), Style::default().fg(theme.dimmed)),
                self.attribution_line(theme),
            ];
            frame.render_widget(Paragraph::new(lines), chunks[ci]);
            ci += 1;

            // Newlines from the Ctrl+O editor show as one cell each, so the cursor still lines up.
            let prompt_focused = self.focused_field == fields.prompt;
            let shown = Input::new(prompt_display(self.prompt.value()));
            let shown = if prompt_focused {
                shown.with_cursor(self.prompt.cursor())
            } else {
                shown.with_cursor(0)
            };
            let area = chunks[ci];
            render_text_field(
                frame,
                area,
                "Prompt:",
                &shown,
                prompt_focused,
                Some("(optional first message for the agent)"),
                theme,
            );
            self.focusable_rects.push((fields.prompt, area));
            ci += 1;
        }

        let path_placeholder = self
            .path
            .value()
            .is_empty()
            .then_some("(type or paste a folder; Ctrl+P to browse, Ctrl+T for scratch)");
        let area = chunks[ci];
        self.render_path_field(frame, area, path_placeholder, theme);
        self.focusable_rects.push((fields.path, area));
        ci += 1;

        if fields.profile != super::FieldIndices::ABSENT {
            let area = chunks[ci];
            self.render_profile_field(frame, area, fields.profile, theme);
            self.focusable_rects.push((fields.profile, area));
            ci += 1;
        }

        // Cycler and suffix ordering are shared with the Restart dialog.
        let is_tool_focused = has_tool_selection && self.focused_field == fields.tool;
        let selected_tool = self.selected_tool();
        let shown_tool = if selected_tool.is_empty() {
            "(none)".to_owned()
        } else {
            crate::agents::labels_for(selected_tool)
                .map_or_else(|| selected_tool.to_owned(), |labels| labels.0)
        };
        let mut tool_spans = tool_cycler_spans(
            "Agent:",
            &shown_tool,
            self.tool_index,
            self.available_tools.len(),
            true,
            is_tool_focused,
            theme,
        );
        let has_config =
            !self.extra_args.value().is_empty() || !self.command_override.value().is_empty();
        // Ahead of the focus hints, which the dialog's width may clip.
        if self.prompt_undeliverable() {
            tool_spans.push(Span::styled(
                "  won't receive the prompt",
                Style::default().fg(theme.waiting),
            ));
        }
        tool_spans.extend(tool_row_suffix_spans(
            selected_tool,
            has_config,
            is_tool_focused,
            theme,
        ));
        let area = chunks[ci];
        frame.render_widget(Paragraph::new(Line::from(tool_spans)), area);
        // A read-only tool row must not accept focus on click.
        if has_tool_selection {
            self.focusable_rects.push((fields.tool, area));
        }
        ci += 1;

        frame.render_widget(Paragraph::new(missing), chunks[ci]);
        ci += 1;

        let area = chunks[ci];
        let title_focused = self.focused_field == fields.title;
        // A long prefilled title reads from its start until the field is focused.
        let title = if title_focused {
            self.title.clone()
        } else {
            self.title.clone().with_cursor(0)
        };
        render_text_field(
            frame,
            area,
            "Title:",
            &title,
            title_focused,
            Some("(random civ)"),
            theme,
        );
        self.focusable_rects.push((fields.title, area));
        ci += 1;

        if fields.issue_text != super::FieldIndices::ABSENT {
            let line = checkbox_line(
                "Issue text:",
                self.issue_text_enabled,
                " Add the GitHub issue to the prompt. Not checked by AoE.",
                self.focused_field == fields.issue_text,
                theme,
            );
            ci = self.push_row(frame, &chunks, ci, fields.issue_text, line);
        }

        let line = self.more_options_line(self.focused_field == fields.more, theme);
        ci = self.push_row(frame, &chunks, ci, fields.more, line);

        if fields.structured != super::FieldIndices::ABSENT {
            let mut line = checkbox_line(
                "Structured:",
                self.structured_enabled,
                " Structured view instead of terminal",
                self.focused_field == fields.structured,
                theme,
            );
            if self.structured_enabled {
                line.push_span(Span::styled(
                    "  (runs under aoe serve)",
                    Style::default().fg(theme.dimmed),
                ));
            }
            ci = self.push_row(frame, &chunks, ci, fields.structured, line);
        }

        if fields.yolo != super::FieldIndices::ABSENT {
            let line = checkbox_line(
                "YOLO Mode:",
                self.yolo_mode,
                " Skip permission prompts",
                self.focused_field == fields.yolo,
                theme,
            );
            ci = self.push_row(frame, &chunks, ci, fields.yolo, line);
        }

        if fields.mcp_access != super::FieldIndices::ABSENT {
            use aoe_daemon_client::McpAccess;
            let focused = self.focused_field == fields.mcp_access;
            let label_style = if focused {
                Style::default().fg(theme.accent).underlined()
            } else {
                Style::default().fg(theme.text)
            };
            let (value, mut note) = match self.mcp_access {
                McpAccess::Inherit => ("inherit", " Project, profile or global setting"),
                McpAccess::Tree => ("own tree", " Itself, its sessions and its siblings"),
                McpAccess::Profile => ("whole profile", " Every live session in its profile"),
                McpAccess::Full => ("everything", " No limit"),
            };
            if self.sandbox_enabled && self.mcp_access != McpAccess::Inherit {
                note = " A sandbox holds it to its own tree, no siblings";
            }
            let value_style = if self.mcp_access == McpAccess::Inherit {
                Style::default().fg(theme.dimmed)
            } else {
                Style::default().fg(theme.accent).bold()
            };
            let line = Line::from(vec![
                Span::styled("AoE tools:", label_style),
                Span::raw(" "),
                Span::styled(format!("‹ {value} ›"), value_style),
                Span::styled(note, Style::default().fg(theme.dimmed)),
            ]);
            ci = self.push_row(frame, &chunks, ci, fields.mcp_access, line);
        }

        if fields.worktree != super::FieldIndices::ABSENT {
            let mut line = checkbox_line(
                "Worktree:",
                self.worktree_enabled,
                " Create worktree",
                self.focused_field == fields.worktree,
                theme,
            );
            if self.worktree_enabled {
                let name = self.worktree_branch.value().trim();
                let branch_mode = if self.create_new_branch {
                    "new"
                } else {
                    "existing"
                };
                let layout = match self.workspace_repos.len() {
                    0 if self.workspace_effective() => Some("workspace".to_string()),
                    0 => None,
                    n => Some(format!("{} repos", n)),
                };
                let summary = match (name.is_empty(), layout) {
                    (true, None) => None,
                    (true, Some(l)) => Some(format!("  (auto, {}, {})", branch_mode, l)),
                    (false, None) => Some(format!("  ({}, {})", name, branch_mode)),
                    (false, Some(l)) => Some(format!("  ({}, {}, {})", name, branch_mode, l)),
                };
                if let Some(summary) = summary {
                    line.push_span(Span::styled(summary, Style::default().fg(theme.dimmed)));
                }
                line.push_span(Span::styled(
                    "  (Ctrl+P to configure)",
                    Style::default().fg(theme.dimmed),
                ));
            }
            ci = self.push_row(frame, &chunks, ci, fields.worktree, line);
        }

        if fields.sandbox != super::FieldIndices::ABSENT {
            let mut line = checkbox_line(
                "Sandbox:",
                self.sandbox_enabled,
                " Run in container",
                self.focused_field == fields.sandbox,
                theme,
            );
            if self.sandbox_enabled {
                let note = if self.takes_source_sandbox() {
                    "  (source's image and env)"
                } else {
                    "  (Ctrl+P to configure)"
                };
                line.push_span(Span::styled(note, Style::default().fg(theme.dimmed)));
            }
            ci = self.push_row(frame, &chunks, ci, fields.sandbox, line);
        }

        if fields.group != super::FieldIndices::ABSENT {
            let group_placeholder =
                if !self.existing_groups.is_empty() && self.focused_field == fields.group {
                    Some("(Ctrl+P to browse groups)")
                } else {
                    None
                };
            let area = chunks[ci];
            render_text_field_with_ghost(
                frame,
                area,
                "Group:",
                &self.group,
                self.focused_field == fields.group,
                group_placeholder,
                self.group_ghost_text(),
                theme,
            );
            self.focusable_rects.push((fields.group, area));
            ci += 1;
        }
        ci += 1; // Spacer

        // Hints/errors (last chunk)
        let hint_chunk = ci;
        if let Some(ConfirmPrompt { question, answers }) = confirm {
            let row = chunks[hint_chunk];
            let y = row.y + question.len() as u16 - 1;
            frame.render_widget(Paragraph::new(question), row);
            for (choice, x, answer) in answers {
                let area = Rect::new(row.x + x, y, answer.width() as u16, 1).intersection(row);
                self.confirm_create_rects.push((choice, area));
                frame.render_widget(Paragraph::new(answer), area);
            }
        } else if let Some(waiting) = &self.waiting_message {
            frame.render_widget(
                Paragraph::new(waiting.as_str())
                    .style(Style::default().fg(theme.waiting))
                    .wrap(Wrap { trim: true }),
                chunks[hint_chunk],
            );
        } else if let Some(error) = &self.error_message {
            let error_text = format!("✗ Error: {}", error);
            let error_paragraph = Paragraph::new(error_text)
                .style(Style::default().fg(theme.error))
                .wrap(Wrap { trim: true });
            frame.render_widget(error_paragraph, chunks[hint_chunk]);
        } else {
            let mut hint_spans = Vec::new();
            hint_spans.push(Span::styled("Tab", Style::default().fg(theme.hint)));
            hint_spans.push(Span::raw(" next  "));
            if self.focused_field == fields.path {
                if self.ghost_text().is_some() {
                    hint_spans.push(Span::styled("→", Style::default().fg(theme.hint)));
                    hint_spans.push(Span::raw(" accept  "));
                }
                hint_spans.push(Span::styled("C-←/M-b", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" prev seg  "));
                hint_spans.push(Span::styled("Home/Ctrl+A", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" start  "));
                hint_spans.push(Span::styled("Ctrl+P", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" recent  "));
            }
            if self.focused_field == fields.group && !self.existing_groups.is_empty() {
                if self.group_ghost_text().is_some() {
                    hint_spans.push(Span::styled("→", Style::default().fg(theme.hint)));
                    hint_spans.push(Span::raw(" accept  "));
                }
                hint_spans.push(Span::styled("Ctrl+P", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" groups  "));
            }
            if self.focused_field == fields.tool {
                hint_spans.push(Span::styled("←/→", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" agent  "));
                let last = self.available_tools.len().min(9);
                hint_spans.push(Span::styled(
                    format!("1-{last}"),
                    Style::default().fg(theme.hint),
                ));
                hint_spans.push(Span::raw(" pick  "));
                hint_spans.push(Span::styled("Ctrl+P", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" configure  "));
            }
            if self.focused_field == fields.worktree && self.worktree_enabled {
                hint_spans.push(Span::styled("Ctrl+P", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" configure  "));
            }
            // Ctrl+T scratch chip. Always present so the binding is
            // discoverable without opening the `?` overlay. When focus is on
            // the Path row the chip is emphasized (bold accent) so users
            // about to type a path can see "you can skip this entirely with
            // Ctrl+T". When scratch is already on, the chip flips to the
            // undo verb and styles as accent so it reads as the active state.
            let path_focused = self.focused_field == fields.path;
            let (scratch_key_style, scratch_label) = if self.scratch {
                (
                    Style::default().fg(theme.accent).bold(),
                    " scratch on (undo)  ",
                )
            } else if path_focused {
                (Style::default().fg(theme.accent).bold(), " scratch  ")
            } else {
                (Style::default().fg(theme.hint), " scratch  ")
            };
            hint_spans.push(Span::styled("Ctrl+T", scratch_key_style));
            hint_spans.push(Span::raw(scratch_label));

            let (enter, verb) = match (self.focused_field == fields.more, self.more_options) {
                (false, _) => ("Enter", " launch  "),
                (true, false) => ("Enter/Space", " unfold  "),
                (true, true) => ("Enter/Space", " fold  "),
            };
            hint_spans.push(Span::styled(enter, Style::default().fg(theme.hint)));
            hint_spans.push(Span::raw(verb));
            if self.has_prompt() {
                hint_spans.push(Span::styled("Ctrl+O", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" long prompt  "));
            }
            // On the Prompt row `?` is text.
            if self.focused_field != fields.prompt {
                hint_spans.push(Span::styled("?", Style::default().fg(theme.hint)));
                hint_spans.push(Span::raw(" help  "));
            }
            hint_spans.push(Span::styled("Esc", Style::default().fg(theme.hint)));
            hint_spans.push(Span::raw(" cancel"));
            frame.render_widget(
                Paragraph::new(Line::from(hint_spans)).wrap(Wrap { trim: true }),
                chunks[hint_chunk],
            );
        }

        let rects = self
            .focusable_rects
            .iter()
            .map(|(_, r)| label_row(*r))
            .chain(self.confirm_create_rects.iter().map(|(_, r)| *r))
            .collect();
        self.paint_hover(frame, rects, theme);

        if self.show_help {
            self.render_help_overlay(frame, full_area, theme);
        }

        if self.prompt_editor {
            self.render_prompt_editor(frame, full_area, theme);
        }
    }

    /// While a picker is open it takes the form's place inside the dialog's own frame, titled
    /// "<dialog> › <picker>" (just "<picker>" when the frame is too narrow for both): the form's
    /// width and top edge, grown down to fit the picker's rows.
    /// Returns whether one was drawn.
    fn render_open_picker(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        width: u16,
        form_height: u16,
        dialog: &str,
        theme: &Theme,
    ) -> bool {
        let form = crate::tui::dialogs::centered_rect(area, width, form_height);
        // The frame takes the form's width, which a narrow terminal cuts below `width`; the border
        // and the title's padding take 4 columns.
        let room = (form.width as usize).saturating_sub(4);
        let own = if self.dir_picker.is_active() {
            "Browse: ...".len()
        } else if let Some(picker) = self.open_list_picker() {
            rendered_width(picker.title())
        } else {
            return false;
        };
        let mut prefix = format!("{dialog} \u{203a} ");
        if rendered_width(&prefix) + own > room {
            prefix.clear();
        }
        let title_room = room.saturating_sub(rendered_width(&prefix));
        let (title, body_height) = if self.dir_picker.is_active() {
            (
                self.dir_picker.browse_title(title_room),
                self.dir_picker.body_height(),
            )
        } else if let Some(picker) = self.open_list_picker() {
            (
                truncate_to_width(picker.title(), title_room),
                picker.body_height(),
            )
        } else {
            return false;
        };
        let height = form_height.max(body_height + 2).min(area.height);
        // Down from the form's top edge, moved up only as far as the screen's bottom needs.
        let y = form.y.min(area.bottom().saturating_sub(height));
        let rect = Rect::new(form.x, y, form.width, height);
        frame.render_widget(Clear, rect);
        let block = crate::tui::dialogs::dialog_block(format!(" {prefix}{title} "), theme);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if self.dir_picker.is_active() {
            self.dir_picker.render_in(frame, inner, theme);
        } else if let Some(picker) = self.open_list_picker_mut() {
            picker.render_in(frame, inner, theme);
        }
        true
    }

    /// The list picker on top when several are open, in the order they used to stack.
    fn open_list_picker(&self) -> Option<&ListPicker> {
        [
            &self.recent_picker,
            &self.projects_picker,
            &self.branch_picker,
            &self.group_picker,
        ]
        .into_iter()
        .find(|picker| picker.is_active())
    }

    fn open_list_picker_mut(&mut self) -> Option<&mut ListPicker> {
        [
            &mut self.recent_picker,
            &mut self.projects_picker,
            &mut self.branch_picker,
            &mut self.group_picker,
        ]
        .into_iter()
        .find(|picker| picker.is_active())
    }

    /// Under the From line: whose prompt this is, and the Ctrl+O editor that shows its source.
    fn attribution_line(&self, theme: &Theme) -> Line<'static> {
        let dim = Style::default().fg(theme.dimmed);
        let Some(origin) = &self.prompt_origin else {
            return Line::default();
        };
        let (text, verb) = if self.prompt.value().trim().is_empty() {
            ("Prompt: none".to_string(), " view source")
        } else {
            (
                format!("Prompt from {}, not checked by AoE", origin.provider),
                " view or edit",
            )
        };
        Line::from(vec![
            Span::styled(
                crate::tui::components::truncate_to_width(&prompt_display(&text), 56),
                dim,
            ),
            Span::styled(" \u{b7} ", dim),
            Span::styled("Ctrl+O", Style::default().fg(theme.hint)),
            Span::styled(verb, dim),
        ])
    }

    /// `▸ More options · <what differs>` folded, `▾ More options` unfolded.
    fn more_options_line(&self, focused: bool, theme: &Theme) -> Line<'static> {
        let label_style = if focused {
            Style::default().fg(theme.accent).underlined()
        } else {
            Style::default().fg(theme.text)
        };
        let arrow = if self.more_options { "▾ " } else { "▸ " };
        let mut spans = vec![
            Span::styled(arrow, Style::default().fg(theme.dimmed)),
            Span::styled("More options", label_style),
        ];
        let summary = self.folded_summary();
        if !self.more_options && !summary.is_empty() {
            spans.push(Span::styled(
                format!(
                    " \u{b7} {}",
                    crate::tui::components::truncate_to_width(&summary, 58)
                ),
                Style::default().fg(theme.dimmed),
            ));
        }
        Line::from(spans)
    }

    /// Draws a one-line row into the next chunk and registers it for focus.
    fn push_row(
        &mut self,
        frame: &mut Frame,
        chunks: &[Rect],
        ci: usize,
        field: usize,
        line: Line<'static>,
    ) -> usize {
        frame.render_widget(Paragraph::new(line), chunks[ci]);
        self.focusable_rects.push((field, chunks[ci]));
        ci + 1
    }

    fn render_profile_field(&self, frame: &mut Frame, area: Rect, field: usize, theme: &Theme) {
        let spans = profile_cycler_spans(
            "Profile:",
            self.selected_profile(),
            self.available_profiles.len(),
            self.focused_field == field,
            theme,
        );

        let mut lines = vec![Line::from(spans)];
        // Show the selected profile's description on the line below when one
        // is set, so users can tell what each profile is for without leaving
        // the dialog. (#949)
        if let Some(desc) = self.selected_profile_description() {
            lines.push(Line::from(Span::styled(
                format!("  {}", desc),
                Style::default().fg(theme.dimmed),
            )));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_path_field(
        &self,
        frame: &mut Frame,
        area: Rect,
        placeholder: Option<&str>,
        theme: &Theme,
    ) {
        let is_focused = self.focused_field == self.path_field();
        let flashing_invalid = self.is_path_invalid_flash_active();

        let label_color = if flashing_invalid {
            theme.error
        } else if is_focused {
            theme.accent
        } else {
            theme.text
        };
        let value_color = if flashing_invalid {
            theme.error
        } else if is_focused {
            theme.accent
        } else {
            theme.text
        };

        let label_style = if is_focused {
            Style::default().fg(label_color).underlined()
        } else {
            Style::default().fg(label_color)
        };
        let value_style = Style::default().fg(value_color);

        let value = self.path.value();
        let prefix_width = 6; // "Path: "
        let available_width = area.width.saturating_sub(prefix_width as u16) as usize;

        let mut spans = vec![Span::styled("Path:", label_style), Span::raw(" ")];

        // Scratch mode disables this field. The undo hint lives in the
        // bottom hint chip (`Ctrl+T scratch on (undo)`), so the marker
        // here can be terse.
        if self.scratch {
            spans.push(Span::styled(
                "(scratch directory)",
                Style::default().fg(theme.dimmed),
            ));
            frame.render_widget(Paragraph::new(Line::from(spans)), area);
            return;
        }

        if value.is_empty() && !is_focused {
            if let Some(placeholder_text) = placeholder {
                spans.push(Span::styled(
                    placeholder_text,
                    Style::default().fg(theme.dimmed),
                ));
            }
        } else if is_focused {
            let scroll = input_scroll(&self.path, available_width);
            let cursor_style = if flashing_invalid {
                Style::default().fg(theme.background).bg(theme.error)
            } else {
                Style::default().fg(theme.background).bg(theme.accent)
            };
            let (field_spans, end_visible) = focused_input_spans(
                value,
                self.path.cursor(),
                scroll,
                available_width,
                value_style,
                cursor_style,
            );
            spans.extend(field_spans);
            // Only show ghost when end of input is visible
            if end_visible {
                if let Some(ghost) = self.ghost_text().or(placeholder) {
                    spans.push(Span::styled(ghost, Style::default().fg(theme.dimmed)));
                }
            }
        } else {
            let scroll = input_scroll(&self.path, available_width);
            let (visible, _) = visible_slice(value, scroll, available_width);
            spans.push(Span::styled(visible, value_style));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);

        if is_focused {
            set_prefixed_input_cursor_position(frame, area, "Path: ", &self.path);
        }
    }

    fn set_input_cursor_on_row(
        frame: &mut Frame,
        area: Rect,
        row: usize,
        prefix: &str,
        input: &Input,
    ) {
        if row >= area.height as usize {
            return;
        }
        let row_area = Rect {
            x: area.x,
            y: area.y.saturating_add(row as u16),
            width: area.width,
            height: 1,
        };
        set_prefixed_input_cursor_position(frame, row_area, prefix, input);
    }

    fn render_sandbox_config(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.sandbox_config_rects.clear();
        let dialog_width: u16 = 72;

        // Sandbox config fields: image, env, inherited
        let env_list_height: u16 = if self.env_list_expanded {
            (2 + self.extra_env.len() as u16).clamp(4, 8)
        } else {
            2
        };
        let hook_env_list_height: u16 = if self.hook_env.expanded {
            (2 + self.hook_env.entries.len() as u16).clamp(4, 8)
        } else {
            2
        };
        let inherited_height: u16 = 2 + self.inherited_settings.len().max(1) as u16;

        let constraints = vec![
            Constraint::Length(2),                    // Image
            Constraint::Length(env_list_height),      // Environment
            Constraint::Length(hook_env_list_height), // Host hook env
            Constraint::Length(inherited_height),     // Inherited settings
            Constraint::Min(1),                       // Hints
        ];

        let fields_height: u16 = constraints
            .iter()
            .map(|c| match c {
                Constraint::Length(n) => *n,
                Constraint::Min(n) => *n,
                _ => 0,
            })
            .sum();
        let dialog_height = fields_height + 4;

        let block = crate::tui::dialogs::dialog_block(" Sandbox Configuration ", theme);
        let (_, inner) = crate::tui::dialogs::render_dialog_frame(
            frame,
            area,
            dialog_width,
            dialog_height,
            block,
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        let mut ci = 0;

        // Image field
        render_text_field(
            frame,
            chunks[ci],
            "Image:",
            &self.sandbox_image,
            self.sandbox_focused_field == 0,
            None,
            theme,
        );
        self.sandbox_config_rects.push((0, chunks[ci]));
        ci += 1;

        // Environment
        self.list_entry_rects = self.render_list_field(
            frame,
            chunks[ci],
            theme,
            ListField {
                label: "Environment",
                unit: "items",
                hint: " (a)dd (d)el (Enter)edit (Esc)close",
                empty_hint: "    (press 'a' to add KEY or KEY=VALUE)",
                entries: &self.extra_env,
                selected: self.env_selected_index,
                expanded: self.env_list_expanded,
                editing: self.env_editing_input.as_ref(),
                adding_new: self.env_adding_new,
                ghost: None,
                focused: self.sandbox_focused_field == 1,
            },
        );
        self.sandbox_config_rects.push((1, chunks[ci]));
        ci += 1;

        // Host hook env; at most one list is expanded, so at most one has entry rects.
        let hook_entry_rects = self.render_list_field(
            frame,
            chunks[ci],
            theme,
            ListField {
                label: "Host hook env",
                unit: "items",
                hint: " before_start hook only (a)dd (d)el (Enter)edit (Esc)close",
                empty_hint: "    (press 'a' to add KEY or KEY=VALUE)",
                entries: &self.hook_env.entries,
                selected: self.hook_env.selected_index,
                expanded: self.hook_env.expanded,
                editing: self.hook_env.editing_input.as_ref(),
                adding_new: self.hook_env.adding_new,
                ghost: None,
                focused: self.sandbox_focused_field == 2,
            },
        );
        if !hook_entry_rects.is_empty() {
            self.list_entry_rects = hook_entry_rects;
        }
        self.sandbox_config_rects.push((2, chunks[ci]));
        ci += 1;

        // Inherited settings (always visible, not focusable)
        self.render_inherited_field(frame, chunks[ci], theme);
        ci += 1;

        // Hints
        let hint_spans = vec![
            Span::styled("Tab", Style::default().fg(theme.hint)),
            Span::raw(" next  "),
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::raw(" edit  "),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::raw(" back"),
        ];
        frame.render_widget(Paragraph::new(Line::from(hint_spans)), chunks[ci]);

        let rects = if self.env_editing_input.is_some() || self.hook_env.editing_input.is_some() {
            Vec::new()
        } else {
            overlay_hover_rects(&self.list_entry_rects, &self.sandbox_config_rects)
        };
        self.paint_hover(frame, rects, theme);

        if self.show_help {
            self.render_help_overlay(frame, area, theme);
        }
    }

    fn render_tool_config(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let selected_tool = self.selected_tool();
        self.tool_config_rects = render_tool_config_overlay(
            frame,
            area,
            selected_tool,
            &self.command_override,
            &self.extra_args,
            self.tool_config_focused_field,
            theme,
        );
        let rects = overlay_hover_rects(&[], &self.tool_config_rects);
        self.paint_hover(frame, rects, theme);

        if self.show_help {
            self.render_help_overlay(frame, area, theme);
        }
    }

    fn render_worktree_config(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.worktree_config_rects.clear();
        let dialog_width: u16 = 72;

        let repos_height: u16 = if self.workspace_repos_expanded {
            (2 + self.workspace_repos.len() as u16).clamp(4, 8)
        } else {
            2
        };

        // Errors share the hint row, so size it to the wrapped text the way the
        // main dialog does; a long git error would otherwise clip to one line.
        let hint_height: u16 = if let Some(error) = &self.error_message {
            let inner_width = dialog_width - 4;
            let error_text = format!("✗ Error: {}", error);
            (error_text.len() as u16).div_ceil(inner_width).clamp(1, 6)
        } else {
            1
        };

        let constraints = vec![
            Constraint::Length(2),            // Name
            Constraint::Length(2),            // New Branch checkbox
            Constraint::Length(2),            // Base Branch
            Constraint::Length(repos_height), // Extra Repos
            Constraint::Length(2),            // Workspace checkbox
            Constraint::Min(hint_height),     // Hints or error
        ];

        let fields_height: u16 = constraints
            .iter()
            .map(|c| match c {
                Constraint::Length(n) => *n,
                Constraint::Min(n) => *n,
                _ => 0,
            })
            .sum();
        let dialog_height = fields_height + 4;

        if self.render_open_picker(
            frame,
            area,
            dialog_width,
            dialog_height,
            "Worktree Configuration",
            theme,
        ) {
            return;
        }
        let title = " Worktree Configuration ";

        let block = crate::tui::dialogs::dialog_block(title, theme);
        let (_, inner) = crate::tui::dialogs::render_dialog_frame(
            frame,
            area,
            dialog_width,
            dialog_height,
            block,
        );

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints(constraints)
            .split(inner);

        // Name
        render_text_field(
            frame,
            chunks[0],
            "Name:",
            &self.worktree_branch,
            self.worktree_config_focused_field == 0,
            Some("(empty = title)"),
            theme,
        );
        self.worktree_config_rects.push((0, chunks[0]));

        // New Branch checkbox
        {
            let is_focused = self.worktree_config_focused_field == 1;
            let label_style = if is_focused {
                Style::default().fg(theme.accent).underlined()
            } else {
                Style::default().fg(theme.text)
            };
            let checkbox = if self.create_new_branch { "[x]" } else { "[ ]" };
            let checkbox_style = if self.create_new_branch {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.dimmed)
            };
            let text = if self.create_new_branch {
                "Create new branch"
            } else {
                "Attach to existing branch"
            };
            let text_style = if self.create_new_branch {
                Style::default().fg(theme.accent)
            } else {
                Style::default().fg(theme.dimmed)
            };
            let line = Line::from(vec![
                Span::styled("New Branch:", label_style),
                Span::raw(" "),
                Span::styled(checkbox, checkbox_style),
                Span::styled(format!(" {}", text), text_style),
            ]);
            frame.render_widget(Paragraph::new(line), chunks[1]);
            self.worktree_config_rects.push((1, chunks[1]));
        }

        // Base Branch (only meaningful when "new branch" is checked; when
        // unchecked we render the field dimmed so the layout stays stable).
        {
            let placeholder = if self.create_new_branch {
                "(empty = repo default)"
            } else {
                "(ignored: attaching to existing)"
            };
            render_text_field(
                frame,
                chunks[2],
                "Base:",
                &self.base_branch,
                self.worktree_config_focused_field == 2,
                Some(placeholder),
                theme,
            );
            self.worktree_config_rects.push((2, chunks[2]));
        }

        // Extra Repos
        self.list_entry_rects = self.render_list_field(
            frame,
            chunks[3],
            theme,
            ListField {
                label: "Extra Repos",
                unit: "repos",
                hint: " (a)dd (d)el (Enter)edit (Ctrl+P)browse (Esc)close",
                empty_hint: "    (press 'a' to add repo path)",
                entries: &self.workspace_repos,
                selected: self.workspace_repo_selected_index,
                expanded: self.workspace_repos_expanded,
                editing: self.workspace_repo_editing_input.as_ref(),
                adding_new: self.workspace_repo_adding_new,
                ghost: self
                    .workspace_repo_ghost
                    .as_ref()
                    .map(|g| g.ghost_text.clone()),
                focused: self.worktree_config_focused_field == 3,
            },
        );
        self.worktree_config_rects.push((3, chunks[3]));

        {
            let is_focused = self.worktree_config_focused_field == WT_WORKSPACE_FIELD;
            let label_style = if is_focused {
                Style::default().fg(theme.accent).underlined()
            } else {
                Style::default().fg(theme.text)
            };
            let on = self.workspace_effective();
            let (checkbox_style, text_style) = if on {
                (
                    Style::default().fg(theme.accent).bold(),
                    Style::default().fg(theme.accent),
                )
            } else {
                (
                    Style::default().fg(theme.dimmed),
                    Style::default().fg(theme.dimmed),
                )
            };
            let text = if self.workspace_forced() {
                " Workspace directory (required by extra repos)"
            } else if !self.create_new_branch {
                " Workspace directory (new branches only)"
            } else {
                " Workspace directory"
            };
            let line = Line::from(vec![
                Span::styled("Workspace:", label_style),
                Span::raw(" "),
                Span::styled(if on { "[x]" } else { "[ ]" }, checkbox_style),
                Span::styled(text, text_style),
            ]);
            frame.render_widget(Paragraph::new(line), chunks[4]);
            self.worktree_config_rects
                .push((WT_WORKSPACE_FIELD, chunks[4]));
        }

        // Hints, or the pending error (branch listing failures land here so
        // Ctrl+P always produces visible feedback). See #3166.
        if let Some(error) = &self.error_message {
            let error_paragraph = Paragraph::new(format!("✗ Error: {}", error))
                .style(Style::default().fg(theme.error))
                .wrap(Wrap { trim: true });
            frame.render_widget(error_paragraph, chunks[5]);
        } else {
            let mut hint_spans = vec![
                Span::styled("Tab", Style::default().fg(theme.hint)),
                Span::raw(" next  "),
                Span::styled("Space", Style::default().fg(theme.hint)),
                Span::raw(" toggle  "),
            ];
            if self.worktree_config_focused_field != WT_WORKSPACE_FIELD {
                hint_spans.extend([
                    Span::styled("Ctrl+P", Style::default().fg(theme.hint)),
                    Span::raw(" branches  "),
                ]);
            }
            hint_spans.extend([
                Span::styled("Enter", Style::default().fg(theme.hint)),
                Span::raw(" done  "),
                Span::styled("Esc", Style::default().fg(theme.hint)),
                Span::raw(" back"),
            ]);
            if self.worktree_config_focused_field == 3 && !self.workspace_repos_expanded {
                hint_spans = vec![
                    Span::styled("Tab", Style::default().fg(theme.hint)),
                    Span::raw(" next  "),
                    Span::styled("Enter", Style::default().fg(theme.hint)),
                    Span::raw(" edit repos  "),
                    Span::styled("Ctrl+R", Style::default().fg(theme.hint)),
                    Span::raw(" pick project  "),
                    Span::styled("Esc", Style::default().fg(theme.hint)),
                    Span::raw(" back"),
                ];
            }
            frame.render_widget(Paragraph::new(Line::from(hint_spans)), chunks[5]);
        }

        let rects = if self.workspace_repo_editing_input.is_some() {
            Vec::new()
        } else {
            overlay_hover_rects(&self.list_entry_rects, &self.worktree_config_rects)
        };
        self.paint_hover(frame, rects, theme);

        if self.show_help {
            self.render_help_overlay(frame, area, theme);
        }
    }

    /// One editable list field: `Environment` and `Extra Repos` differ only in
    /// their labels, their summary unit, and whether the add/edit input offers
    /// a path ghost completion.
    /// Returns the rect of each entry row while the list is expanded and no
    /// entry is being typed, keyed by entry index.
    fn render_list_field(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        spec: ListField<'_>,
    ) -> Vec<(usize, Rect)> {
        let label_style = if spec.focused {
            Style::default().fg(theme.accent).underlined()
        } else {
            Style::default().fg(theme.text)
        };
        let label = Span::styled(format!("{}:", spec.label), label_style);

        if !spec.expanded {
            let count = spec.entries.len();
            let (summary, style) = if count == 0 {
                (
                    "(empty - press Enter to add)".to_string(),
                    Style::default().fg(theme.dimmed),
                )
            } else {
                (
                    format!("[{count} {}]", spec.unit),
                    Style::default().fg(theme.accent),
                )
            };
            let line = Line::from(vec![label, Span::raw(" "), Span::styled(summary, style)]);
            frame.render_widget(Paragraph::new(line), area);
            return Vec::new();
        }

        let mut lines = vec![Line::from(vec![
            label,
            Span::styled(spec.hint, Style::default().fg(theme.dimmed)),
        ])];
        let mut cursor_row: Option<(usize, &'static str, &Input)> = None;

        // The ghost, when offered, renders after the value only once the
        // visible window reaches the end of the input.
        let prefix_width = 4usize; // "  + " or "  > "
        let available_width = area.width.saturating_sub(prefix_width as u16) as usize;
        let input_line = |prefix: &'static str, input: &Input| -> Line<'static> {
            let scroll = input_scroll(input, available_width);
            let (visible_value, end_visible) =
                visible_slice(input.value(), scroll, available_width);
            let mut spans = vec![
                Span::styled(prefix, Style::default().fg(theme.accent)),
                Span::styled(visible_value, Style::default().fg(theme.accent).bold()),
            ];
            if end_visible {
                if let Some(ghost) = &spec.ghost {
                    spans.push(Span::styled(
                        ghost.clone(),
                        Style::default().fg(theme.dimmed),
                    ));
                }
            }
            spans.push(Span::styled("_", Style::default().fg(theme.accent)));
            Line::from(spans)
        };
        // A selected row keeps its marker while another item is being typed,
        // but drops the accent so the prompt reads as the active one.
        let entry_line = |index: usize, entry: &String, editing: bool| {
            let selected = index == spec.selected;
            let prefix = if selected { "  > " } else { "    " };
            let style = if selected && !editing {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            Line::from(Span::styled(format!("{prefix}{entry}"), style))
        };

        match spec.editing {
            Some(input) if spec.adding_new => {
                for (i, entry) in spec.entries.iter().enumerate() {
                    lines.push(entry_line(i, entry, true));
                }
                lines.push(input_line("  + ", input));
                cursor_row = Some((lines.len() - 1, "  + ", input));
            }
            Some(input) => {
                for (i, entry) in spec.entries.iter().enumerate() {
                    if i == spec.selected {
                        lines.push(input_line("  > ", input));
                        cursor_row = Some((lines.len() - 1, "  > ", input));
                    } else {
                        lines.push(entry_line(i, entry, true));
                    }
                }
            }
            None if spec.entries.is_empty() => lines.push(Line::from(Span::styled(
                spec.empty_hint,
                Style::default().fg(theme.dimmed),
            ))),
            None => {
                for (i, entry) in spec.entries.iter().enumerate() {
                    lines.push(entry_line(i, entry, false));
                }
            }
        }

        frame.render_widget(Paragraph::new(lines), area);
        if let Some((row, prefix, input)) = cursor_row {
            Self::set_input_cursor_on_row(frame, area, row, prefix, input);
            return Vec::new();
        }
        // Row 0 is the label; entries follow until the area clips them.
        (0..spec.entries.len())
            .map_while(|i| {
                let y = area.y + 1 + i as u16;
                (y < area.bottom()).then(|| (i, Rect::new(area.x, y, area.width, 1)))
            })
            .collect()
    }

    /// Record the panel's hoverable rows and tint the one under the pointer.
    /// Nothing is hoverable under the help overlay.
    fn paint_hover(&mut self, frame: &mut Frame, rects: Vec<Rect>, theme: &Theme) {
        self.hover_rects = if self.show_help { Vec::new() } else { rects };
        if let Some(rect) = self.hover.current_in(&self.hover_rects) {
            crate::tui::components::hover::paint_hover_bg(frame, rect, theme.selection);
        }
    }

    fn render_inherited_field(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let label_style = Style::default().fg(theme.dimmed);
        let mut lines: Vec<Line> = Vec::new();

        lines.push(Line::from(Span::styled("Inherited Settings:", label_style)));

        if self.inherited_settings.is_empty() {
            lines.push(Line::from(Span::styled(
                "    (all defaults)",
                Style::default().fg(theme.dimmed),
            )));
        } else {
            for (label, value) in &self.inherited_settings {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("    {}: ", label),
                        Style::default().fg(theme.dimmed),
                    ),
                    Span::styled(value.as_str(), Style::default().fg(theme.accent)),
                ]));
            }
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_help_overlay(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let has_tool_selection = self.available_tools.len() > 1;
        let has_sandbox = self.docker_available && !self.structured_fork();
        let show_sandbox_options_help = has_sandbox && self.sandbox_enabled;

        let dialog_width: u16 = HELP_DIALOG_WIDTH;
        let has_profile_selection = self.has_profile_selection();
        // Base fields: Scratch, Path, Title, More options, YOLO, AoE tools, Worktree, Group + close hint
        let base_height: u16 = 24;
        let dialog_height: u16 = base_height
            + if self.has_prompt() { 3 } else { 0 }
            + if has_profile_selection { 3 } else { 0 }
            + if has_tool_selection { 3 } else { 0 }
            + if has_sandbox { 3 } else { 0 }
            + if self.has_issue_text() { 3 } else { 0 }
            + if show_sandbox_options_help { 12 } else { 0 }
            + 3;

        let block = crate::tui::dialogs::toned_dialog_block(
            " New Session Help ",
            theme.border,
            theme.title,
        );
        let (_, inner) = crate::tui::dialogs::render_dialog_frame(
            frame,
            area,
            dialog_width,
            dialog_height,
            block,
        );

        let mut lines: Vec<Line> = Vec::new();

        // Gate by name (not index) so inserting a new FIELD_HELP entry does
        // not silently shift every condition by one.
        for help in FIELD_HELP {
            let show = match help.name {
                "Prompt" => self.has_prompt(),
                "Profile" => has_profile_selection,
                "Agent" => has_tool_selection,
                "YOLO Mode" => !self.selected_tool_always_yolo(),
                "Issue text" => self.has_issue_text(),
                "Sandbox" => has_sandbox,
                "Image" | "Environment" | "Host hook env" => show_sandbox_options_help,
                _ => true,
            };
            if !show {
                continue;
            }
            lines.push(Line::from(Span::styled(
                help.name,
                Style::default().fg(theme.accent).bold(),
            )));
            lines.push(Line::from(Span::styled(
                format!("  {}", help.description),
                Style::default().fg(theme.text),
            )));
            lines.push(Line::from(""));
        }

        lines.push(Line::from(vec![
            Span::styled("Press ", Style::default().fg(theme.dimmed)),
            Span::styled("?", Style::default().fg(theme.hint)),
            Span::styled(" or ", Style::default().fg(theme.dimmed)),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::styled(" to close", Style::default().fg(theme.dimmed)),
        ]));

        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// The Ctrl+O editor: the provider text behind a suggestion's prompt, when
    /// there is one, above the editable prompt. Both are hard-wrapped by cell
    /// width so the row count is exact; source rows past the area fold into a count.
    fn render_prompt_editor(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let width = PROMPT_EDITOR_WIDTH.min(area.width);
        let cols = usize::from(width.saturating_sub(2)).max(1);
        let source: Vec<String> = match &self.prompt_origin {
            Some(origin) => match origin.source_text.as_deref() {
                Some(text) => text
                    .lines()
                    .flat_map(|line| wrap_cells(&prompt_display(line), cols))
                    .collect(),
                None => vec!["No source text.".to_string()],
            },
            None => Vec::new(),
        };
        // One cell short of the inner width, so the cursor past a full row stays on it.
        let wrapped = wrap_prompt(self.prompt.value(), cols.saturating_sub(1));
        let prompt_rows = wrapped.len().clamp(1, PROMPT_MAX_ROWS * 2);
        // Prompt header and rows, the close hint, the two border rows, and for
        // a source its header, rows and a blank line.
        let fixed = 1 + prompt_rows + 1 + 2 + if source.is_empty() { 0 } else { 2 };
        let max_source = usize::from(area.height)
            .saturating_sub(fixed)
            .min(source.len());
        let source_rows = if source.len() > max_source {
            max_source.saturating_sub(1)
        } else {
            max_source
        };
        let hidden = source.len() - source_rows;
        let source_height = if source.is_empty() {
            0
        } else {
            2 + source_rows + usize::from(hidden > 0)
        };
        let height = (fixed - if source.is_empty() { 0 } else { 2 } + source_height) as u16;

        let block = crate::tui::dialogs::toned_dialog_block(" Prompt ", theme.border, theme.title);
        let (_, inner) =
            crate::tui::dialogs::render_dialog_frame(frame, area, width, height, block);

        let mut lines: Vec<Line> = Vec::new();
        if let Some(origin) = &self.prompt_origin {
            lines.push(Line::styled(
                prompt_display(&format!("From {}, not checked by AoE", origin.provider)),
                Style::default().fg(theme.dimmed),
            ));
            lines.extend(
                source
                    .iter()
                    .take(source_rows)
                    .map(|row| Line::styled(row.clone(), Style::default().fg(theme.text))),
            );
            if hidden > 0 {
                lines.push(Line::styled(
                    format!("\u{2026} {hidden} more lines"),
                    Style::default().fg(theme.dimmed),
                ));
            }
            lines.push(Line::from(""));
        }
        let prompt_top = lines.len() as u16 + 1;
        lines.push(Line::styled(
            "Prompt",
            Style::default().fg(theme.accent).underlined(),
        ));
        let cursor = self.prompt.cursor();
        let cursor_row = wrapped
            .iter()
            .rposition(|(first, _)| *first <= cursor)
            .unwrap_or(0);
        let start = (cursor_row + 1).saturating_sub(prompt_rows);
        for row in start..start + prompt_rows {
            let text = wrapped.get(row).map_or("", |(_, text)| text.as_str());
            lines.push(Line::styled(
                text.to_owned(),
                Style::default().fg(theme.text),
            ));
        }
        lines.push(Line::from(vec![
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::styled(" or ", Style::default().fg(theme.dimmed)),
            Span::styled("Ctrl+O", Style::default().fg(theme.hint)),
            Span::styled(" to close, ", Style::default().fg(theme.dimmed)),
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::styled(" adds a line", Style::default().fg(theme.dimmed)),
        ]));
        frame.render_widget(Paragraph::new(lines), inner);

        let (first, text) = &wrapped[cursor_row];
        let col: usize = text
            .chars()
            .take(cursor - first)
            .map(|c| c.width().unwrap_or(0))
            .sum();
        frame.set_cursor_position(Position::new(
            inner.x + (col as u16).min(inner.width.saturating_sub(1)),
            inner.y + prompt_top + (cursor_row - start) as u16,
        ));
    }
}
