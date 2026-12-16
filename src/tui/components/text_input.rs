//! Shared text input rendering component

use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use tui_input::Input;
use unicode_width::UnicodeWidthStr;

use crate::tui::styles::Theme;

pub fn longest_common_prefix(values: &[String]) -> String {
    if values.is_empty() {
        return String::new();
    }

    let mut prefix = values[0].clone();
    for value in &values[1..] {
        while !value.starts_with(&prefix) {
            if prefix.pop().is_none() {
                break;
            }
        }
        if prefix.is_empty() {
            break;
        }
    }
    prefix
}

/// Ghost text completion state for group name autocomplete.
///
/// Computes and stores a ghost suggestion based on the current input value
/// and a list of existing group names. The ghost text is shown as dimmed text
/// after the cursor and can be accepted with Right/End.
pub struct GroupGhostCompletion {
    input_snapshot: String,
    cursor_snapshot: usize,
    ghost_text: String,
}

impl GroupGhostCompletion {
    /// Compute a ghost completion for the given input against existing groups.
    /// Returns `None` if there is no matching suggestion.
    pub fn compute(input: &Input, existing_groups: &[String]) -> Option<Self> {
        if existing_groups.is_empty() {
            return None;
        }

        let value = input.value().to_string();
        if value.is_empty() {
            return None;
        }

        let char_len = value.chars().count();
        let cursor_char = input.cursor().min(char_len);

        // Only show ghost when cursor is at end of input
        if cursor_char < char_len {
            return None;
        }

        let mut matches: Vec<String> = existing_groups
            .iter()
            .filter(|g| g.starts_with(&value))
            .cloned()
            .collect();

        if matches.is_empty() {
            return None;
        }
        matches.sort();

        let ghost_text = if matches.len() == 1 {
            matches[0][value.len()..].to_string()
        } else {
            let common = longest_common_prefix(&matches);
            if common.len() > value.len() {
                common[value.len()..].to_string()
            } else {
                matches[0][value.len()..].to_string()
            }
        };

        if ghost_text.is_empty() {
            return None;
        }

        Some(Self {
            input_snapshot: value,
            cursor_snapshot: cursor_char,
            ghost_text,
        })
    }

    /// Try to accept the ghost text into the input. Returns the new input value
    /// if the ghost was still valid (not stale), or `None` if stale.
    pub fn accept(self, input: &Input) -> Option<String> {
        let value = input.value().to_string();
        let cursor_char = input.cursor().min(value.chars().count());

        // Staleness check
        if self.input_snapshot != value || self.cursor_snapshot != cursor_char {
            return None;
        }

        let mut new_value = value;
        new_value.push_str(&self.ghost_text);
        Some(new_value)
    }

    pub fn ghost_text(&self) -> &str {
        &self.ghost_text
    }
}

fn char_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Finds the first char index to render given a horizontal scroll offset
/// measured in display columns.
fn visible_char_start(value: &str, scroll: usize) -> usize {
    let mut col = 0;
    let mut start = 0;
    for (i, c) in value.chars().enumerate() {
        if col >= scroll {
            break;
        }
        col += char_width(c);
        start = i + 1;
    }
    start
}

/// Builds the spans for a focused, horizontally-scrolled text input: the text
/// before the cursor, a block-styled cursor cell, and the text after it.
///
/// Returns the spans plus whether the end of the input is within the viewport,
/// which callers use to decide whether to append ghost (autocomplete) text.
/// Pass `scroll` from `Input::visual_scroll(available_width.saturating_sub(1))`
/// so the cursor cell always has a reserved column even at end of input.
pub(crate) fn focused_input_spans(
    value: &str,
    cursor_pos: usize,
    scroll: usize,
    available_width: usize,
    value_style: Style,
    cursor_style: Style,
) -> (Vec<Span<'static>>, bool) {
    let visible_start = visible_char_start(value, scroll);

    let mut visible_col = 0;
    let mut before = String::new();
    let mut cursor_char = String::new();
    let mut after = String::new();
    let mut cursor_visible = false;
    let mut end_visible = true;

    for (i, c) in value.chars().enumerate().skip(visible_start) {
        let w = char_width(c);
        if visible_col + w > available_width {
            end_visible = false;
            break;
        }
        if i < cursor_pos {
            before.push(c);
        } else if i == cursor_pos {
            cursor_char = c.to_string();
            cursor_visible = true;
        } else {
            after.push(c);
        }
        visible_col += w;
    }

    // Cursor sitting past the last char renders as a blank cell. The reserved
    // column (see `scroll` note above) guarantees room for it.
    if cursor_pos >= value.chars().count() && !cursor_visible {
        cursor_char = " ".to_string();
        cursor_visible = true;
    }

    let mut spans = Vec::new();
    if !before.is_empty() {
        spans.push(Span::styled(before, value_style));
    }
    if cursor_visible {
        spans.push(Span::styled(cursor_char, cursor_style));
    }
    if !after.is_empty() {
        spans.push(Span::styled(after, value_style));
    }
    (spans, end_visible)
}

/// Returns the visible substring of `value` for a non-focused (or cursor-less)
/// input, clipped to `available_width` starting at `scroll`, plus whether the
/// end of the input fit within the viewport.
pub(crate) fn visible_slice(value: &str, scroll: usize, available_width: usize) -> (String, bool) {
    let visible_start = visible_char_start(value, scroll);
    let mut visible_col = 0;
    let mut out = String::new();
    let mut end_visible = true;
    for c in value.chars().skip(visible_start) {
        let w = char_width(c);
        if visible_col + w > available_width {
            end_visible = false;
            break;
        }
        out.push(c);
        visible_col += w;
    }
    (out, end_visible)
}

/// Horizontal scroll offset (in display columns) that keeps the cursor visible,
/// reserving one column for the cursor cell at end of input.
pub(crate) fn input_scroll(input: &Input, available_width: usize) -> usize {
    input.visual_scroll(available_width.saturating_sub(1))
}

/// Renders a text input field with a label and cursor.
///
/// When focused, displays an inverse-video cursor over the current character position.
/// When not focused, displays the value (or placeholder if empty).
pub fn render_text_field(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    input: &Input,
    is_focused: bool,
    placeholder: Option<&str>,
    theme: &Theme,
) {
    render_text_field_with_ghost(
        frame,
        area,
        label,
        input,
        is_focused,
        placeholder,
        None,
        theme,
    );
}

/// Like `render_text_field` but with optional ghost (autocomplete) text.
/// If `ghost_text` is provided, it is rendered after the cursor in dimmed style.
/// Supports horizontal scrolling when text exceeds available width.
#[allow(clippy::too_many_arguments)]
pub fn render_text_field_with_ghost(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    input: &Input,
    is_focused: bool,
    placeholder: Option<&str>,
    ghost_text: Option<&str>,
    theme: &Theme,
) {
    let label_style = if is_focused {
        Style::default().fg(theme.accent).underlined()
    } else {
        Style::default().fg(theme.text)
    };
    let value_style = if is_focused {
        Style::default().fg(theme.accent)
    } else {
        Style::default().fg(theme.text)
    };

    let value = input.value();
    let prefix_width = label.width() + 1; // label + space
    let available_width = area.width.saturating_sub(prefix_width as u16) as usize;

    let mut spans = vec![Span::styled(label, label_style), Span::raw(" ")];

    if value.is_empty() && !is_focused {
        if let Some(placeholder_text) = placeholder {
            spans.push(Span::styled(placeholder_text, value_style));
        }
    } else if is_focused {
        let scroll = input_scroll(input, available_width);
        let cursor_style = Style::default().fg(theme.background).bg(theme.accent);
        let (field_spans, end_visible) = focused_input_spans(
            value,
            input.cursor(),
            scroll,
            available_width,
            value_style,
            cursor_style,
        );
        spans.extend(field_spans);
        if end_visible {
            if let Some(ghost) = ghost_text {
                spans.push(Span::styled(ghost, Style::default().fg(theme.dimmed)));
            }
        }
    } else {
        let scroll = input_scroll(input, available_width);
        let (visible, _) = visible_slice(value, scroll, available_width);
        spans.push(Span::styled(visible, value_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);

    if is_focused {
        let prefix = format!("{label} ");
        set_prefixed_input_cursor_position(frame, area, &prefix, input);
    }
}

pub fn set_prefixed_input_cursor_position(
    frame: &mut Frame,
    area: Rect,
    prefix: &str,
    input: &Input,
) {
    set_input_cursor_position(frame, area, prefix.width(), input);
}

pub fn set_input_cursor_position(
    frame: &mut Frame,
    area: Rect,
    prefix_width: usize,
    input: &Input,
) {
    if let Some(position) = input_cursor_position(area, prefix_width, input) {
        frame.set_cursor_position(position);
    }
}

/// Where [`set_input_cursor_position`] puts the cursor, for callers that draw off-screen.
pub(crate) fn input_cursor_position(
    area: Rect,
    prefix_width: usize,
    input: &Input,
) -> Option<Position> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let available_width = area.width.saturating_sub(prefix_width as u16) as usize;
    let scroll = input_scroll(input, available_width);
    let visual_cursor = input.visual_cursor();
    let visible_cursor = visual_cursor.saturating_sub(scroll);

    let cursor_col = prefix_width.saturating_add(visible_cursor);
    let max_col = area.width.saturating_sub(1) as usize;
    let x = area.x.saturating_add(cursor_col.min(max_col) as u16);
    Some(Position::new(x, area.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ghost_completion_cases() {
        let cases: &[(&str, &[&str], Option<&str>)] = &[
            ("w", &[], None),
            ("", &["work"], None),
            ("z", &["work", "personal"], None),
            ("per", &["work", "personal"], Some("sonal")),
            ("w", &["work/api", "work/backend"], Some("ork/")),
            // Common prefix equals the input: fall back to the first sorted match.
            ("work/", &["work/api", "work/backend"], Some("api")),
            ("work", &["work"], None),
            ("W", &["work"], None),
        ];
        for (typed, names, want) in cases {
            let input = Input::new(typed.to_string());
            let ghost = GroupGhostCompletion::compute(&input, &groups(names));
            assert_eq!(
                ghost.as_ref().map(|g| g.ghost_text()),
                *want,
                "{typed:?} in {names:?}"
            );
        }

        let input = Input::new("per".to_string());
        let ghost = || GroupGhostCompletion::compute(&input, &groups(&["personal"])).unwrap();
        assert_eq!(ghost().accept(&input).unwrap(), "personal");
        // Input changed after computing the ghost: stale.
        assert!(ghost().accept(&Input::new("pers".to_string())).is_none());
    }
}
