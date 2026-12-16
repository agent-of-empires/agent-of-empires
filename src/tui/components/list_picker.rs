//! Reusable list picker overlay component

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use unicode_width::UnicodeWidthChar;

use super::hint_buttons::{Hint, HintButtons};
use super::text_input::set_prefixed_input_cursor_position;
use crate::tui::styles::Theme;

/// Fit a label into `width` terminal cells by cutting its middle. A row is
/// clipped on the right, so a path or branch that shares a long prefix with its
/// neighbour would otherwise render identically; the ends are what tell rows
/// apart, so keep both. Fewer cells go to the head, which leaves more of a
/// path's tail.
fn fit_row(label: &str, width: usize) -> String {
    let cells = |c: char| UnicodeWidthChar::width(c).unwrap_or(0);
    if label.chars().map(cells).sum::<usize>() <= width {
        return label.to_string();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_string();
    }
    let head_budget = ((width - 1) / 3).max(1);
    let mut head = String::new();
    let mut head_cells = 0;
    for c in label.chars() {
        let w = cells(c);
        if head_cells + w > head_budget {
            break;
        }
        head.push(c);
        head_cells += w;
    }
    let tail_budget = width - 1 - head_cells;
    let mut tail: Vec<char> = Vec::new();
    let mut tail_cells = 0;
    for c in label.chars().rev() {
        let w = cells(c);
        if tail_cells + w > tail_budget {
            break;
        }
        tail.push(c);
        tail_cells += w;
    }
    let tail: String = tail.into_iter().rev().collect();
    format!("{head}…{tail}")
}

pub enum ListPickerResult {
    Continue,
    Cancelled,
    Selected(String),
    /// The key set by [`ListPicker::with_action`] was pressed; the picker closes.
    Action,
}

pub struct ListPicker {
    active: bool,
    filter: Input,
    selected: usize,
    items: Vec<String>,
    title: String,
    /// Rect of the rendered dialog (border + content). Captured by
    /// `render` so a click outside the dialog can dismiss it the way
    /// a desktop popup would, and clicks inside the list area are
    /// gated cleanly.
    dialog_area: Rect,
    /// Rect of the visible list area + offset of the first rendered
    /// item into the filtered list. Together they let `handle_click`
    /// and `handle_hover` map a `(col, row)` straight to an item
    /// index without re-deriving the scroll math.
    list_area: Rect,
    list_scroll_offset: usize,
    footer: HintButtons,
    /// `(key label, action label, key)` for a footer hint that closes the picker with
    /// [`ListPickerResult::Action`]. The key must not be a printable character.
    action: Option<(&'static str, &'static str, KeyCode)>,
}

impl ListPicker {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            active: false,
            filter: Input::default(),
            selected: 0,
            items: Vec::new(),
            title: title.into(),
            dialog_area: Rect::default(),
            list_area: Rect::default(),
            list_scroll_offset: 0,
            footer: HintButtons::default(),
            action: None,
        }
    }

    pub fn with_action(mut self, key: &'static str, label: &'static str, code: KeyCode) -> Self {
        self.action = Some((key, label, code));
        self
    }

    /// Resolve a `(col, row)` to a filtered-list index using the last
    /// rendered list area + scroll offset. `None` for clicks outside
    /// the list rows.
    fn row_to_filtered_idx(&self, col: u16, row: u16) -> Option<usize> {
        let pos = ratatui::layout::Position::from((col, row));
        if !self.list_area.contains(pos) {
            return None;
        }
        let row_in_list = (row - self.list_area.y) as usize;
        let abs_idx = self.list_scroll_offset + row_in_list;
        let filtered = self.filtered_items();
        if abs_idx >= filtered.len() {
            return None;
        }
        Some(abs_idx)
    }

    /// Route a left-click. Returns:
    ///   - `Selected(value)` when the click lands on a list row,
    ///   - `Cancelled` when the click lands outside the dialog
    ///     (matches the desktop "click-outside dismisses popup" idiom),
    ///   - `Continue` when the click lands on the dialog border /
    ///     filter input / hints (keep the picker open so a stray
    ///     click on the title doesn't drop the user's filter).
    pub fn handle_click(&mut self, col: u16, row: u16) -> ListPickerResult {
        if !self
            .dialog_area
            .contains(ratatui::layout::Position::from((col, row)))
        {
            self.active = false;
            return ListPickerResult::Cancelled;
        }
        if let Some(key) = self.footer.key_at(col, row) {
            return self.handle_key(key);
        }
        if let Some(idx) = self.row_to_filtered_idx(col, row) {
            let value = self.filtered_items()[idx].clone();
            self.active = false;
            return ListPickerResult::Selected(value);
        }
        ListPickerResult::Continue
    }

    /// Move the highlight to whatever row the mouse is hovering and tint a
    /// hovered hint. Returns true when either changed.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let hovered = self.row_to_filtered_idx(col, row);
        self.footer.handle_hover(col, row)
            | crate::tui::dialogs::hover_select(&mut self.selected, hovered)
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Reopen with the items, filter and highlight it closed with.
    pub fn reopen(&mut self) {
        self.active = true;
    }

    /// Pasted text goes to the filter, as typed keys do.
    pub fn handle_paste(&mut self, text: &str) {
        crate::tui::dialogs::paste_into_input(&mut self.filter, text);
        self.selected = 0;
    }

    pub fn activate(&mut self, items: Vec<String>) {
        self.active = true;
        self.items = items;
        self.filter = Input::default();
        self.selected = 0;
    }

    pub fn filtered_items(&self) -> Vec<&String> {
        let filter = self.filter.value().to_lowercase();
        if filter.is_empty() {
            self.items.iter().collect()
        } else {
            self.items
                .iter()
                .filter(|item| item.to_lowercase().contains(&filter))
                .collect()
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ListPickerResult {
        let filtered = self.filtered_items();
        let filtered_len = filtered.len();

        if self.action.is_some_and(|(_, _, code)| code == key.code) {
            self.active = false;
            return ListPickerResult::Action;
        }
        match key.code {
            KeyCode::Esc => {
                self.active = false;
                ListPickerResult::Cancelled
            }
            KeyCode::Enter => {
                let result = if filtered_len > 0 && self.selected < filtered_len {
                    ListPickerResult::Selected(filtered[self.selected].clone())
                } else {
                    ListPickerResult::Cancelled
                };
                self.active = false;
                result
            }
            // Arrow keys only for navigation: every printable char belongs to
            // the filter input (a "j" or "k" in a project/branch/group name
            // must be typable), matching DirPicker and the command palette.
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                ListPickerResult::Continue
            }
            KeyCode::Down => {
                if filtered_len > 0 && self.selected < filtered_len - 1 {
                    self.selected += 1;
                }
                ListPickerResult::Continue
            }
            KeyCode::Backspace | KeyCode::Char(_) => {
                self.filter.handle_event(&crossterm::event::Event::Key(key));
                self.selected = 0;
                ListPickerResult::Continue
            }
            _ => ListPickerResult::Continue,
        }
    }

    /// The picker's title, for a parent that frames [`Self::render_in`] itself.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The footer hints, which also set the narrowest width that fits them.
    fn hints(&self) -> Vec<Hint<'static>> {
        let mut hints = vec![
            ("Type", "filter", KeyCode::Null),
            ("Enter", "select", KeyCode::Null),
        ];
        hints.extend(self.action);
        hints.push(("Esc", "cancel", KeyCode::Esc));
        hints
    }

    /// Rows a frame needs around the body to show up to 8 items: filter, spacer, list, hint, margins.
    pub fn body_height(&self) -> u16 {
        self.filtered_items().len().min(8) as u16 + 5
    }

    /// A centred box of its own, titled, over `area`.
    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        // borders (2) around the body
        let dialog_height = (self.body_height() + 2).min(area.height);
        // Wide enough for every hint: borders and margins take 4 columns.
        let hints = self.hints();
        let hints_width: usize = hints
            .iter()
            .map(|(key, label, _)| key.chars().count() + 1 + label.chars().count())
            .sum::<usize>()
            + 2 * (hints.len() - 1);
        let dialog_width = 50.max(hints_width as u16 + 4);

        let dialog_area = crate::tui::dialogs::centered_rect(area, dialog_width, dialog_height);
        frame.render_widget(Clear, dialog_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .title(format!(" {} ", self.title))
            .title_style(Style::default().fg(theme.title).bold());
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);
        self.render_in(frame, inner, theme);
        // A click on the border keeps the picker open; one outside it cancels.
        self.dialog_area = dialog_area;
    }

    /// The filter, list and hints inside `area`, with no border: the parent frames and titles it.
    pub fn render_in(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.dialog_area = area;
        let hints = self.hints();
        // Owned, so the `&mut self` writes below don't conflict with the borrow.
        let filtered: Vec<String> = self.filtered_items().into_iter().cloned().collect();

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(1), // filter input
                Constraint::Length(1), // spacer
                Constraint::Min(1),    // list
                Constraint::Length(1), // hint
            ])
            .split(area);

        // Filter input
        let filter_value = self.filter.value();
        let filter_line = Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(theme.text)),
            Span::styled(filter_value, Style::default().fg(theme.accent).bold()),
            Span::styled("_", Style::default().fg(theme.accent)),
        ]);
        frame.render_widget(Paragraph::new(filter_line), chunks[0]);
        set_prefixed_input_cursor_position(frame, chunks[0], "Filter: ", &self.filter);

        // Item list with scrolling
        let visible_height = chunks[2].height as usize;
        let scroll_offset = if self.selected >= visible_height {
            self.selected - visible_height + 1
        } else {
            0
        };
        self.list_area = chunks[2];
        self.list_scroll_offset = scroll_offset;

        let mut lines: Vec<Line> = Vec::new();
        if filtered.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (no matches)",
                Style::default().fg(theme.dimmed),
            )));
        } else {
            for (i, item) in filtered
                .iter()
                .skip(scroll_offset)
                .take(visible_height)
                .enumerate()
            {
                let abs_idx = i + scroll_offset;
                let is_selected = abs_idx == self.selected;
                let prefix = if is_selected { "> " } else { "  " };
                let style = if is_selected {
                    Style::default().fg(theme.accent).bold()
                } else {
                    Style::default().fg(theme.text)
                };
                let label = fit_row(item, (chunks[2].width as usize).saturating_sub(2));
                lines.push(Line::from(Span::styled(
                    format!("{}{}", prefix, label),
                    style,
                )));
            }
        }
        frame.render_widget(Paragraph::new(lines), chunks[2]);

        self.footer
            .render(frame, chunks[3], theme, &hints, Alignment::Left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_items() -> Vec<String> {
        vec![
            "Alpha".to_string(),
            "Beta".to_string(),
            "Gamma".to_string(),
            "Delta".to_string(),
        ]
    }

    /// Feed `keys` to a freshly activated picker and describe the final
    /// outcome: `Some(value)` for a selection, `None` for a cancel.
    fn run(items: Vec<String>, keys: &[KeyCode]) -> (ListPicker, Option<Option<String>>) {
        let mut picker = ListPicker::new("Test").with_action("Tab", "browse", KeyCode::Tab);
        assert!(!picker.is_active());
        picker.activate(items);
        assert!(picker.is_active());
        let mut outcome = None;
        for code in keys {
            outcome = match picker.handle_key(key(*code)) {
                ListPickerResult::Continue => None,
                ListPickerResult::Cancelled => Some(None),
                ListPickerResult::Selected(v) => Some(Some(v)),
                ListPickerResult::Action => Some(Some("<action>".to_string())),
            };
        }
        (picker, outcome)
    }

    #[test]
    fn keys_navigate_filter_and_resolve() {
        use KeyCode::{Backspace, Char, Down, Enter, Esc, Tab, Up};
        // (keys, selected index after, filtered count after, outcome)
        type Case<'a> = (&'a [KeyCode], usize, usize, Option<Option<&'a str>>);
        let cases: &[Case] = &[
            (&[], 0, 4, None),
            (&[Esc], 0, 4, Some(None)),
            (&[Enter], 0, 4, Some(Some("Alpha"))),
            (&[Down, Down, Up], 1, 4, None),
            // Clamps at both ends.
            (&[Up], 0, 4, None),
            (&[Down, Down, Down, Down], 3, 4, None),
            // Case-insensitive substring filter; typing resets the selection.
            (&[Down, Down, Char('a')], 0, 4, None),
            (&[Char('a'), Char('l')], 0, 1, None),
            (&[Char('b'), Char('e'), Enter], 0, 1, Some(Some("Beta"))),
            (&[Char('a'), Down, Enter], 1, 4, Some(Some("Beta"))),
            (&[Char('z'), Char('z'), Enter], 0, 0, Some(None)),
            (&[Char('z'), Char('z'), Backspace, Backspace], 0, 4, None),
            (&[Char('a'), Tab], 0, 4, Some(Some("<action>"))),
        ];
        for (keys, selected, filtered, want) in cases {
            let (picker, outcome) = run(sample_items(), keys);
            assert_eq!(picker.selected, *selected, "{keys:?}");
            assert_eq!(picker.filtered_items().len(), *filtered, "{keys:?}");
            let want = want.map(|o| o.map(str::to_string));
            assert_eq!(outcome, want, "{keys:?}");
            assert_eq!(picker.is_active(), want.is_none(), "{keys:?}");
        }
    }
}
