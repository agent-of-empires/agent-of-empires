//! Shared left/right cycler fields for the New and Restart session dialogs.
//!
//! Both modals let the user cycle a profile and an AI tool before launch and
//! share these span builders so the rows stay consistent.

use ratatui::prelude::*;

use crate::tui::styles::Theme;

/// Spans for a `Label: < value >` cycler, the profile-picker style.
///
/// When `count` is 1 or 0 the angle-bracket affordances are dropped and only
/// the value is shown.
pub fn profile_cycler_spans(
    label: &str,
    value: &str,
    count: usize,
    focused: bool,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let label_style = if focused {
        Style::default().fg(theme.accent).underlined()
    } else {
        Style::default().fg(theme.text)
    };
    let value_style = if focused {
        Style::default().fg(theme.accent).bold()
    } else {
        Style::default().fg(theme.accent)
    };
    let mut spans = vec![Span::styled(label.to_string(), label_style), Span::raw(" ")];
    if count > 1 {
        spans.push(Span::styled("< ", Style::default().fg(theme.dimmed)));
        spans.push(Span::styled(value.to_string(), value_style));
        spans.push(Span::styled(" >", Style::default().fg(theme.dimmed)));
    } else {
        spans.push(Span::styled(value.to_string(), value_style));
    }
    spans
}

/// Spans for a `Label: ← ● value  [n/m] →` cycler, the AI-tool picker style.
/// With `numbered`, a tool with a digit hotkey reads `← [n] value →` instead.
///
/// `index` is 0-based. When `total` is 1 or 0 the bullet, count badge, and
/// arrow affordances are dropped and only the value is shown, matching the
/// read-only single-tool rendering in the New Session dialog.
pub fn tool_cycler_spans(
    label: &str,
    value: &str,
    index: usize,
    total: usize,
    numbered: bool,
    focused: bool,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let label_style = if focused {
        Style::default().fg(theme.accent).underlined()
    } else {
        Style::default().fg(theme.text)
    };

    if total <= 1 {
        // Even when the cycler has nothing to cycle, the focused field
        // still shows its underline so users can see which row Tab landed
        // on.
        return vec![
            Span::styled(label.to_string(), label_style),
            Span::raw(" "),
            Span::styled(value.to_string(), Style::default().fg(theme.accent)),
        ];
    }

    let dimmed = Style::default().fg(theme.dimmed);
    let accent = Style::default().fg(theme.accent).bold();

    let mut spans = vec![Span::styled(label.to_string(), label_style), Span::raw(" ")];
    if focused {
        spans.push(Span::styled("← ", dimmed));
    }
    if numbered && index < 9 {
        spans.push(Span::styled(
            format!("[{}] ", index + 1),
            Style::default().fg(theme.hint).bold(),
        ));
        spans.push(Span::styled(value.to_string(), accent));
    } else {
        spans.push(Span::styled("● ", accent));
        spans.push(Span::styled(value.to_string(), accent));
        spans.push(Span::styled(format!("  [{}/{}]", index + 1, total), dimmed));
    }
    if focused {
        spans.push(Span::styled("  →", dimmed));
    }
    spans
}

/// Discreet lifecycle suffix for the Tool cycler: an amber ` ⚠ deprecated`
/// span when the selected tool's registry entry is deprecated, empty for
/// Active (and unknown) tools so the common row is unchanged.
pub fn tool_lifecycle_spans(tool: &str, theme: &Theme) -> Vec<Span<'static>> {
    let Some(label) =
        crate::agents::get_agent(tool).and_then(crate::agents::AgentDef::lifecycle_label)
    else {
        return Vec::new();
    };
    vec![Span::styled(
        format!(" ⚠ {label}"),
        Style::default().fg(theme.waiting),
    )]
}
