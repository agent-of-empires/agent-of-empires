//! The sidebar's Filter dialog: pick Statuses, Agents and Repositories to keep, as the web
//! sidebar's Filter menu does. Picks apply while the dialog is open and stay after it closes.
//!
//! It reads like the Sort Order and Group By pickers: a `>` cursor, one mnemonic letter per row,
//! a hint row, and `Clear filters` below a divider.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

use super::{contains, dialog_block, hit, navigate_list, render_dialog_frame, DialogResult};
use crate::session::Status;
use crate::tui::components::hint_buttons::HintButtons;
use crate::tui::components::{prefix_within_width, rendered_width};
use crate::tui::home::session_filter::{FilterCounts, SessionsFilter};
use crate::tui::styles::Theme;

const MIN_WIDTH: u16 = 40;
/// The `> ` cursor and `[x] ` mark before the label.
const PREFIX: usize = 6;
/// The least space between a label and its count.
const COUNT_GAP: usize = 2;

/// The letter that clears every section.
const CLEAR_KEY: char = 'c';
/// Keys the dialog already uses, so no row's mnemonic may take them: `c` clears, and `j` and
/// `k` move the cursor.
const RESERVED_KEYS: [char; 3] = [CLEAR_KEY, 'j', 'k'];

/// One line of the dialog's list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Legend(&'static str),
    Status(Status),
    Agent(String),
    Project(String),
}

pub(in crate::tui) struct SessionFilterDialog {
    filter: SessionsFilter,
    counts: FilterCounts,
    /// Index into the option lines, not into the rendered lines. The last index is
    /// `Clear filters`.
    cursor: usize,
    /// The first list line on screen, so a list taller than the dialog keeps the cursor in view.
    scroll: usize,
    /// Screen rect of each list line, for clicks and hover, keyed by its option index.
    row_rects: Vec<(usize, Rect)>,
    hovered: Option<usize>,
    /// Mnemonic letter per option, `None` where its label has no free letter.
    keys: Vec<Option<char>>,
    dialog_area: Rect,
    list_area: Rect,
    footer: HintButtons,
}

impl SessionFilterDialog {
    pub(in crate::tui) fn new(filter: SessionsFilter, counts: FilterCounts) -> Self {
        let mut dialog = Self {
            filter,
            counts,
            cursor: 0,
            scroll: 0,
            row_rects: Vec::new(),
            hovered: None,
            keys: Vec::new(),
            dialog_area: Rect::default(),
            list_area: Rect::default(),
            footer: HintButtons::default(),
        };
        dialog.keys = dialog.mnemonics();
        dialog
    }

    pub(in crate::tui) fn filter(&self) -> &SessionsFilter {
        &self.filter
    }

    /// The Status, Agent and Repository options, and the picked values their section no longer
    /// counts, so a pick whose last row went keeps a control that turns it off.
    fn entries(&self) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut statuses: Vec<Status> = self.counts.statuses.iter().map(|(s, _)| *s).collect();
        for picked in &self.filter.statuses {
            if !statuses.contains(picked) {
                statuses.push(*picked);
            }
        }
        if !statuses.is_empty() {
            entries.push(Entry::Legend("Status"));
            entries.extend(statuses.into_iter().map(Entry::Status));
        }
        let agents = keys_with_picks(&self.counts.agents, &self.filter.agents);
        if !agents.is_empty() {
            entries.push(Entry::Legend("Agent"));
            entries.extend(agents.into_iter().map(Entry::Agent));
        }
        let projects = keys_with_picks(&self.counts.projects, &self.filter.projects);
        if !projects.is_empty() {
            entries.push(Entry::Legend("Project"));
            entries.extend(projects.into_iter().map(Entry::Project));
        }
        entries
    }

    /// The pickable entries, without the legends.
    fn options(&self) -> Vec<Entry> {
        self.entries()
            .into_iter()
            .filter(|entry| !matches!(entry, Entry::Legend(_)))
            .collect()
    }

    /// The option's label and the number of rows that carry it.
    fn label(&self, entry: &Entry) -> (String, usize) {
        match entry {
            Entry::Legend(legend) => (legend.to_string(), 0),
            Entry::Status(status) => (
                status.wire_str().to_string(),
                self.counts
                    .statuses
                    .iter()
                    .find(|(s, _)| s == status)
                    .map_or(0, |(_, count)| *count),
            ),
            Entry::Agent(tool) => self
                .counts
                .agents
                .iter()
                .find(|(_, t, _)| t == tool)
                .map_or_else(|| (tool.clone(), 0), |(label, _, n)| (label.clone(), *n)),
            Entry::Project(path) => self
                .counts
                .projects
                .iter()
                .find(|(_, p, _)| p == path)
                .map_or_else(|| (path.clone(), 0), |(label, _, n)| (label.clone(), *n)),
        }
    }

    fn checked(&self, entry: &Entry) -> bool {
        match entry {
            Entry::Legend(_) => false,
            Entry::Status(status) => self.filter.statuses.contains(status),
            Entry::Agent(tool) => self.filter.agents.contains(tool),
            Entry::Project(path) => self.filter.projects.contains(path),
        }
    }

    fn toggle(&mut self, entry: &Entry) {
        match entry {
            Entry::Legend(_) => {}
            Entry::Status(status) => {
                if let Some(at) = self.filter.statuses.iter().position(|s| s == status) {
                    self.filter.statuses.remove(at);
                } else {
                    self.filter.statuses.push(*status);
                }
            }
            Entry::Agent(tool) => swap(&mut self.filter.agents, tool),
            Entry::Project(path) => swap(&mut self.filter.projects, path),
        }
    }

    /// One letter per option, taken from the label where its first free letter reads;
    /// `RESERVED_KEYS` stay with the dialog.
    fn mnemonics(&self) -> Vec<Option<char>> {
        let mut taken = RESERVED_KEYS.to_vec();
        self.options()
            .iter()
            .map(|entry| {
                let (label, _) = self.label(entry);
                let free = label
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .find(|c| !taken.contains(c));
                if let Some(letter) = free {
                    taken.push(letter);
                }
                free
            })
            .collect()
    }

    /// Toggle the cursor's entry, or clear every section on the `Clear filters` row.
    fn activate(&mut self) {
        let options = self.options();
        match options.get(self.cursor) {
            Some(entry) => self.toggle(entry),
            None => self.filter.clear(),
        }
    }

    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> DialogResult<()> {
        let options = self.options().len();
        match key.code {
            KeyCode::Esc => return DialogResult::Cancel,
            KeyCode::Char(' ') | KeyCode::Enter => self.activate(),
            KeyCode::Char(CLEAR_KEY) => self.filter.clear(),
            KeyCode::Char(c) => match self.keys.iter().position(|k| *k == Some(c)) {
                Some(at) => {
                    self.cursor = at;
                    self.activate();
                }
                None => {
                    navigate_list(&mut self.cursor, options + 1, key.code);
                }
            },
            code => {
                navigate_list(&mut self.cursor, options + 1, code);
            }
        }
        DialogResult::Continue
    }

    /// Act on the row or hint under `(col, row)`; a click outside the dialog closes it.
    pub(in crate::tui) fn handle_click(&mut self, col: u16, row: u16) -> DialogResult<()> {
        if !contains(self.dialog_area, col, row) {
            return DialogResult::Cancel;
        }
        if let Some(key) = self.footer.key_at(col, row) {
            return self.handle_key(key);
        }
        let Some(index) = hit(&self.row_rects, col, row) else {
            return DialogResult::Continue;
        };
        self.cursor = index;
        self.activate();
        DialogResult::Continue
    }

    pub(in crate::tui) fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = hit(&self.row_rects, col, row);
        let changed = hovered != self.hovered;
        self.hovered = hovered;
        self.footer.handle_hover(col, row) | changed
    }

    pub(in crate::tui) fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.keys = self.mnemonics();
        let entries = self.entries();
        let options = entries
            .iter()
            .filter(|entry| !matches!(entry, Entry::Legend(_)))
            .count();
        self.cursor = self.cursor.min(options);
        let widest = entries
            .iter()
            .map(|entry| rendered_width(&self.label(entry).0))
            .max()
            .unwrap_or(0);
        let count_width = entries
            .iter()
            .map(|entry| self.label(entry).1.to_string().len())
            .max()
            .unwrap_or(1);
        let required = widest + PREFIX + COUNT_GAP + count_width + 3;
        let width = required.clamp(MIN_WIDTH.min(area.width) as usize, area.width as usize) as u16;
        let inner_width = width.saturating_sub(2) as usize;
        let label_width = inner_width
            .saturating_sub(PREFIX + COUNT_GAP + count_width + 1)
            .max(1);

        let mut lines: Vec<(Option<usize>, Line)> = Vec::with_capacity(entries.len());
        let mut option = 0usize;
        for entry in &entries {
            if let Entry::Legend(legend) = entry {
                lines.push((
                    None,
                    Line::from(Span::styled(
                        legend.to_string(),
                        Style::default().fg(theme.hint).bold(),
                    )),
                ));
                continue;
            }
            let selected = option == self.cursor || self.hovered == Some(option);
            let style = if selected {
                Style::default().fg(theme.accent).bold()
            } else {
                Style::default().fg(theme.text)
            };
            let (label, count) = self.label(entry);
            let count_text = count.to_string();
            let mark = if self.checked(entry) { "[x]" } else { "[ ]" };
            let chunks = wrap_label(&label, label_width);
            let mut mnemonic = self.keys.get(option).copied().flatten();
            for (at, &chunk) in chunks.iter().enumerate() {
                let first = at == 0;
                let last = at + 1 == chunks.len();
                let mut spans = Vec::new();
                if first {
                    spans.push(Span::styled(if selected { "> " } else { "  " }, style));
                    spans.push(Span::styled(
                        format!("{mark} "),
                        if self.checked(entry) {
                            style.fg(theme.running)
                        } else {
                            style
                        },
                    ));
                } else {
                    spans.push(Span::styled(" ".repeat(PREFIX), style));
                }
                match mnemonic {
                    Some(letter) if chunk.chars().any(|c| c.eq_ignore_ascii_case(&letter)) => {
                        push_mnemonic(&mut spans, chunk, letter, style, theme);
                        mnemonic = None;
                    }
                    _ => spans.push(Span::styled(chunk.to_string(), style)),
                }
                if last {
                    let used = PREFIX + rendered_width(chunk) + count_text.len();
                    let pad = inner_width.saturating_sub(used).saturating_sub(1);
                    spans.push(Span::styled(" ".repeat(pad), style));
                    spans.push(Span::styled(count_text.clone(), style.fg(theme.hint)));
                }
                lines.push((Some(option), Line::from(spans)));
            }
            option += 1;
        }

        // Two borders, the divider, its `Clear filters` row and the hint row.
        const CHROME: u16 = 5;
        // Keep the footer row under the dialog.
        let height = (lines.len() as u16 + CHROME).min(area.height.saturating_sub(1));
        let visible = height.saturating_sub(CHROME) as usize;
        let block = dialog_block(" Filter Sessions ", theme);
        let (dialog, inner) = render_dialog_frame(frame, area, width, height, block);
        self.dialog_area = dialog;
        self.list_area = inner;
        self.row_rects.clear();

        // Scroll only when the list is taller than the dialog, keeping the cursor's lines in view.
        let cursor_start = lines
            .iter()
            .position(|(option, _)| *option == Some(self.cursor))
            .unwrap_or(lines.len());
        let cursor_end = lines
            .iter()
            .rposition(|(option, _)| *option == Some(self.cursor))
            .unwrap_or(cursor_start);
        let first = if lines.len() <= visible {
            0
        } else {
            let last = lines.len() - visible;
            let first = self.scroll.min(last).min(cursor_start);
            if cursor_end >= first + visible {
                let keep_from = if cursor_end - cursor_start < visible {
                    cursor_end + 1 - visible
                } else {
                    cursor_start
                };
                keep_from.min(last)
            } else {
                first
            }
        };
        self.scroll = first;

        let mut rendered: Vec<Line> = Vec::with_capacity(visible + 2);
        for (offset, (option, line)) in lines.into_iter().skip(first).take(visible).enumerate() {
            if let Some(option) = option {
                self.row_rects.push((
                    option,
                    Rect::new(inner.x, inner.y + offset as u16, inner.width, 1),
                ));
            }
            rendered.push(line);
        }
        rendered.push(Line::styled(
            "─".repeat(inner.width as usize),
            Style::default().fg(theme.border),
        ));
        let clear_selected = self.cursor == options || self.hovered == Some(options);
        let clear_style = if clear_selected {
            Style::default().fg(theme.accent).bold()
        } else {
            Style::default().fg(theme.text)
        };
        rendered.push(Line::from(vec![
            Span::styled(if clear_selected { "> " } else { "  " }, clear_style),
            Span::styled("Clear filters", clear_style),
        ]));
        self.row_rects.push((
            options,
            Rect::new(inner.x, inner.y + rendered.len() as u16 - 1, inner.width, 1),
        ));

        frame.render_widget(Paragraph::new(rendered), inner);
        let hint = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
        self.footer.render(
            frame,
            hint,
            theme,
            &[
                ("Space", "toggle", KeyCode::Null),
                ("c", "clear", KeyCode::Char(CLEAR_KEY)),
                ("Esc", "close", KeyCode::Esc),
            ],
            Alignment::Left,
        );
    }
}

/// Split `label` into lines of at most `width` display cells so no text is clipped.
fn wrap_label(label: &str, width: usize) -> Vec<&str> {
    if label.is_empty() {
        return vec![""];
    }
    let mut chunks = Vec::new();
    let mut rest = label;
    while !rest.is_empty() {
        let chunk = prefix_within_width(rest, width);
        if chunk.is_empty() {
            let end = rest.chars().next().map_or(rest.len(), char::len_utf8);
            chunks.push(&rest[..end]);
            rest = &rest[end..];
        } else {
            chunks.push(chunk);
            rest = &rest[chunk.len()..];
        }
    }
    chunks
}

/// Add one more value of a section, or take it out.
fn swap(set: &mut std::collections::BTreeSet<String>, value: &str) {
    if !set.remove(value) {
        set.insert(value.to_string());
    }
}

/// The section's keys, sorted by label, with the picks its counts no longer carry kept on.
fn keys_with_picks(
    counts: &[(String, String, usize)],
    picks: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut keys: Vec<String> = counts.iter().map(|(_, key, _)| key.clone()).collect();
    for picked in picks {
        if !keys.contains(picked) {
            keys.push(picked.clone());
        }
    }
    keys
}

/// Draw `label` with `letter` underlined in the accent, as the pickers mark the key that picks.
fn push_mnemonic<'a>(
    spans: &mut Vec<Span<'a>>,
    label: &str,
    letter: char,
    style: Style,
    theme: &Theme,
) {
    let at = label
        .char_indices()
        .find(|(_, c)| c.eq_ignore_ascii_case(&letter))
        .map(|(at, _)| at);
    match at {
        Some(at) => {
            let end = at + label[at..].chars().next().map_or(1, char::len_utf8);
            spans.push(Span::styled(label[..at].to_string(), style));
            spans.push(Span::styled(
                label[at..end].to_string(),
                style.fg(theme.accent).underlined(),
            ));
            spans.push(Span::styled(label[end..].to_string(), style));
        }
        None => spans.push(Span::styled(label.to_string(), style)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Long labels wrap into chunks that join back to the label and fit the dialog.
    #[test]
    fn long_labels_wrap_without_losing_text() {
        let label = "repo-with-a-very-long-name-that-needs-wrapping";
        for width in [1, 8, 20, 40] {
            let chunks = wrap_label(label, width);
            assert_eq!(chunks.concat(), label, "width {width}");
            assert!(
                chunks.iter().all(|chunk| rendered_width(chunk) <= width),
                "width {width}: {chunks:?}"
            );
        }
        assert!(wrap_label(label, 20).len() > 1);
    }

    /// The dialog widens past 62 columns on a wide terminal, and a label wider than the
    /// dialog wraps so its full text stays visible from the keyboard.
    #[test]
    fn long_labels_stay_complete_and_distinguishable() {
        let long_a = format!("repo-{}", "a".repeat(90));
        let long_b = format!("repo-{}", "b".repeat(90));
        let counts = FilterCounts {
            statuses: vec![(Status::Running, 1)],
            agents: vec![],
            projects: vec![
                (long_a.clone(), format!("/tmp/{long_a}"), 1),
                (long_b.clone(), format!("/tmp/{long_b}"), 1),
            ],
        };
        let theme = crate::tui::styles::load_theme("empire");

        let mut dialog = SessionFilterDialog::new(SessionsFilter::default(), counts.clone());
        let mut terminal = Terminal::new(TestBackend::new(200, 30)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let screen: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dialog.dialog_area.width > 62, "the dialog widens");
        assert!(screen.contains(&long_a), "full label a\n{screen}");
        assert!(screen.contains(&long_b), "full label b\n{screen}");

        let mut dialog = SessionFilterDialog::new(SessionsFilter::default(), counts);
        let mut terminal = Terminal::new(TestBackend::new(50, 30)).unwrap();
        terminal
            .draw(|frame| dialog.render(frame, frame.area(), &theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let area = dialog.dialog_area;
        let mut inner = String::new();
        for y in area.y + 1..area.bottom() - 1 {
            for x in area.x + 1..area.right() - 1 {
                inner.extend(
                    buffer[(x, y)]
                        .symbol()
                        .chars()
                        .filter(|c| !c.is_whitespace()),
                );
            }
        }
        assert!(inner.contains(&long_a), "complete label a\n{inner}");
        assert!(inner.contains(&long_b), "complete label b\n{inner}");
    }

    /// A label that starts with `j` or `k` must not take a navigation key, and none takes `c`.
    #[test]
    fn mnemonics_never_take_navigation_or_clear_keys() {
        let counts = FilterCounts {
            statuses: vec![],
            agents: vec![
                ("Claude Code".to_string(), "claude".to_string(), 1),
                ("Kimi Code".to_string(), "kimi".to_string(), 1),
            ],
            projects: vec![("jobs".to_string(), "/tmp/jobs".to_string(), 1)],
        };
        let mut dialog = SessionFilterDialog::new(SessionsFilter::default(), counts);
        assert!(!dialog.keys.contains(&Some('j')));
        assert!(!dialog.keys.contains(&Some('k')));
        assert!(!dialog.keys.contains(&Some('c')));

        dialog.handle_key(key(KeyCode::Char('j')));
        assert_eq!(dialog.cursor, 1, "j moves the cursor, it does not toggle");
        assert!(!dialog.filter().is_active());
        dialog.handle_key(key(KeyCode::Char('k')));
        assert_eq!(dialog.cursor, 0, "k moves the cursor, it does not toggle");
        assert!(!dialog.filter().is_active());
    }
}
