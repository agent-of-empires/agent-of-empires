//! Command palette: a fuzzy-searchable list of named TUI actions, the twin of
//! the web `CommandPalette`. Built-in entries come from the shared keybinding
//! registry and carry an [`ActionId`] that `HomeView::run_action` executes, so
//! the palette cannot drift from the keyboard. Session and group entries carry
//! a "jump to cursor" payload instead. Plugins whose pages declare a `search`
//! answer in groups of their own, after a pause in the typing.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use tokio::task::JoinSet;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;
use unicode_width::UnicodeWidthStr;

use super::DialogResult;
use crate::daemon::{PluginSearchResult, PluginSearchResults, Tone};
use crate::time::Timestamp;
use crate::tui::components::set_prefixed_input_cursor_position;
use crate::tui::home::bindings::{self, ActionId};
use crate::tui::message_time::{self, MessageClock};
use crate::tui::plugin_ui::tone_style;
use crate::tui::session_state::SessionState;
use crate::tui::styles::Theme;

/// What a session's row starts with, unless the window is narrow.
pub const JUMP_TO_SESSION: &str = "Jump to session: ";
const NARROW_COLS: usize = 50;

const SEARCH_PAUSE: Duration = Duration::from_millis(200);
const SEARCH_MIN_CHARS: usize = 2;
/// Hits a plugin's group shows before its "All" row.
const HITS_SHOWN: usize = 3;

/// Group buckets, in render order. Twin of the web `groups.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteGroup {
    Actions,
    Views,
    Settings,
    Sessions,
    Groups,
}

impl PaletteGroup {
    fn label(&self) -> &'static str {
        match self {
            PaletteGroup::Actions => "Actions",
            PaletteGroup::Views => "Views",
            PaletteGroup::Settings => "Settings",
            PaletteGroup::Sessions => "Sessions",
            PaletteGroup::Groups => "Groups",
        }
    }

    fn order(&self) -> u8 {
        match self {
            PaletteGroup::Actions => 0,
            PaletteGroup::Views => 1,
            PaletteGroup::Settings => 2,
            PaletteGroup::Sessions => 3,
            PaletteGroup::Groups => 4,
        }
    }
}

/// What the dialog asks the input handler to do when the user picks an entry.
pub enum PaletteAction {
    /// Run a registry action directly. The canonical path: it synthesizes no
    /// keypress, so strict mode's typing-guard cannot misfire on it.
    Invoke(ActionId),
    /// Activate the selected session. `Enter` is not relocatable, so it is
    /// not in the registry.
    Activate,
    /// Enter live-send mode, `Tab` being likewise not relocatable.
    LiveSend,
    /// Select this session's row. Rows can move while the palette is open, so entries name
    /// their target rather than its index.
    JumpToSession(String),
    /// Select this group header's row. Header paths of different groupings can collide, so
    /// a pick made under another grouping selects nothing.
    JumpToGroup {
        path: String,
        profile: Option<String>,
        group_by: crate::session::config::GroupByMode,
    },
    ToolSession(String),
    /// Open this http(s) link in the browser.
    OpenLink(String),
    /// Open this http(s) link from a plugin row status when its publisher is
    /// still eligible.
    OpenPluginLink {
        plugin_id: String,
        url: String,
    },
    /// Open the running web dashboard in the browser.
    OpenWebDashboard,
    /// Open the shell in the home folder, which belongs to no session.
    OpenHomeTerminal,
    /// Open a page of a plugin where one of its search results points.
    OpenPageLink {
        page: SearchPage,
        link: String,
    },
    /// Run an action-less plugin command in the selected session.
    PluginCommand {
        fqid: String,
    },
    /// The query matched an Age of Empires cheat code; toast its message.
    Cheat(String),
}

/// One palette entry; `payload` is returned when it is picked.
pub struct PaletteCommand {
    pub id: &'static str,
    pub title: String,
    pub group: PaletteGroup,
    pub keywords: Vec<&'static str>,
    /// Hotkey shown on the right, empty when unbound.
    pub hotkey: String,
    /// What a session's row shows on the right instead.
    pub state: Option<SessionState>,
    pub payload: PaletteAction,
}

/// Built-in commands from the shared keybinding registry, so labels and
/// actions cannot drift from the dispatcher. Pure-navigation keys are
/// excluded; `Enter` and `Tab` are appended, not being relocatable.
pub fn builtin_commands(strict_hotkeys: bool) -> Vec<PaletteCommand> {
    let mut cmds: Vec<PaletteCommand> = bindings::BINDINGS
        .iter()
        .filter_map(|b| {
            let meta = b.palette.as_ref()?;
            if b.id == bindings::ActionId::ToggleUnread && !crate::session::unread_enabled() {
                return None;
            }
            Some(PaletteCommand {
                id: bindings::palette_id(b.id),
                title: meta.title.to_string(),
                group: meta.group,
                keywords: meta.keywords.to_vec(),
                hotkey: bindings::label(b.id, strict_hotkeys),
                state: None,
                payload: PaletteAction::Invoke(b.id),
            })
        })
        .collect();

    cmds.push(PaletteCommand {
        id: "attach",
        title: "Attach to selected session".to_string(),
        group: PaletteGroup::Actions,
        keywords: vec!["open", "enter"],
        hotkey: "Enter".to_string(),
        state: None,
        payload: PaletteAction::Activate,
    });
    cmds.push(PaletteCommand {
        id: "live-send",
        title: "Live send: pass keys straight to the agent".to_string(),
        group: PaletteGroup::Actions,
        keywords: vec![
            "live",
            "passthrough",
            "attach",
            "keys",
            "escape",
            "arrow",
            "tab",
            "interrupt",
        ],
        hotkey: "Tab".to_string(),
        state: None,
        payload: PaletteAction::LiveSend,
    });

    cmds
}

/// A page whose plugin answers what is typed in the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    pub plugin_id: String,
    pub id: String,
    pub title: String,
    /// The worker that answers now; another start has another name.
    pub worker: Option<String>,
}

/// What the palette knows of a page's answer.
#[derive(Default)]
enum Answer {
    #[default]
    None,
    Found(PluginSearchResults),
    Failed,
}

impl Answer {
    fn found(&self) -> Option<&PluginSearchResults> {
        match self {
            Self::Found(found) if !found.results.is_empty() => Some(found),
            _ => None,
        }
    }
}

type Answers = Receiver<(usize, Option<PluginSearchResults>)>;

/// Answers on their way: each page's index and what it found, or `None` when it gave no answer.
/// Dropping this stops the requests that are still out.
pub struct PendingAnswers {
    answers: Answers,
    _requests: JoinSet<()>,
}

impl PendingAnswers {
    pub fn new(answers: Answers, requests: JoinSet<()>) -> Self {
        Self {
            answers,
            _requests: requests,
        }
    }
}

/// A row that can be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// Index into `entries`.
    Entry(usize),
    /// Page and result.
    Hit(usize, usize),
    /// "All N on" this page.
    All(usize),
}

pub struct CommandPaletteDialog {
    input: Input,
    entries: Vec<PaletteCommand>,
    pages: Vec<SearchPage>,
    /// One for each of `pages`.
    answers: Vec<Answer>,
    /// One for each of `pages`: its answer is to an earlier text. The results stay in the list, so
    /// that it doesn't jump, but can't be chosen.
    stale: Vec<bool>,
    /// The page whose results are listed alone and in full.
    listed: Option<usize>,
    search_at: Option<Instant>,
    /// Open while an answer is outstanding.
    pending: Option<PendingAnswers>,
    clock: MessageClock,
    matches: Vec<Row>,
    /// Index into `matches`, or its length when no row is selected.
    selected: usize,
    /// The selection keeps its row; until then it is on the top one.
    moved: bool,
    /// Screen row and `matches` index per visible item, captured by `render`
    /// so click and hover need no scroll math.
    visible_item_rows: Vec<(u16, usize)>,
    /// The dialog frame, so a click inside it that misses a row is a no-op
    /// rather than a cancel.
    dialog_area: Rect,
}

impl CommandPaletteDialog {
    pub fn new(entries: Vec<PaletteCommand>) -> Self {
        let mut dialog = Self {
            input: Input::default(),
            entries,
            pages: Vec::new(),
            answers: Vec::new(),
            stale: Vec::new(),
            listed: None,
            search_at: None,
            pending: None,
            clock: MessageClock::default(),
            matches: Vec::new(),
            selected: 0,
            moved: false,
            visible_item_rows: Vec::new(),
            dialog_area: Rect::default(),
        };
        dialog.recompute_matches();
        dialog
    }

    /// Ask `pages` too, once two characters are typed. When they or their workers changed, what the old
    /// ones found goes and the new ones are asked. True then.
    pub fn set_search_pages(&mut self, pages: Vec<SearchPage>) -> bool {
        if self.pages == pages {
            return false;
        }
        self.answers = pages.iter().map(|_| Answer::None).collect();
        self.stale = vec![false; pages.len()];
        self.pages = pages;
        self.query_changed();
        self.recompute_and_keep_selection();
        true
    }

    pub fn search_pages(&self) -> &[SearchPage] {
        &self.pages
    }

    /// What to ask the pages for, once after each pause in the typing.
    pub fn take_due_search(&mut self, now: Instant) -> Option<String> {
        self.search_at.take_if(|at| *at <= now)?;
        Some(self.query().to_owned())
    }

    /// The requests of an earlier question are stopped.
    pub fn await_answers(&mut self, answers: PendingAnswers) {
        self.pending = Some(answers);
    }

    /// Show what has arrived. True when the palette changed.
    pub fn apply_answers(&mut self) -> bool {
        let mut changed = false;
        while let Some(pending) = &self.pending {
            match pending.answers.try_recv() {
                Ok((page, found)) => {
                    self.answers[page] = found.map_or(Answer::Failed, Answer::Found);
                    self.stale[page] = false;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    // Nobody will answer for these any more.
                    for (answer, stale) in self.answers.iter_mut().zip(&mut self.stale) {
                        if *stale || matches!(answer, Answer::None) {
                            (*answer, *stale) = (Answer::Failed, false);
                        }
                    }
                }
            }
            changed = true;
        }
        if changed {
            self.recompute_and_keep_selection();
        }
        changed
    }

    /// A row the user moved to stays selected, and so does a result they may be about to open. When that
    /// is gone, nothing is selected, so that Enter doesn't run a command in its place.
    fn recompute_and_keep_selection(&mut self) {
        let kept = self.matches.get(self.selected).copied();
        let is_result = matches!(kept, Some(Row::Hit(..) | Row::All(_)));
        let kept = kept.filter(|_| self.moved || is_result);
        self.recompute_matches();
        let at = kept.and_then(|row| self.matches.iter().position(|other| *other == row));
        if let Some(at) = at {
            self.selected = at;
            self.moved = true;
        } else if is_result {
            self.selected = self.matches.len();
        }
    }

    fn query(&self) -> &str {
        self.input.value().trim()
    }

    /// Whether `row` can be selected.
    fn is_open(&self, row: Row) -> bool {
        match row {
            Row::Entry(_) => true,
            Row::Hit(page, _) | Row::All(page) => !self.stale[page],
        }
    }

    /// Select the next row that can be, or the one before.
    fn step(&mut self, down: bool) {
        let len = self.matches.len();
        let is_open = |row: &usize| self.is_open(self.matches[*row]);
        let next = if down {
            let from = if self.selected < len {
                self.selected + 1
            } else {
                0
            };
            (from..len).find(is_open)
        } else {
            (0..self.selected.min(len)).rev().find(is_open)
        };
        self.selected = next.unwrap_or(self.selected);
        self.moved = self.selected < len;
    }

    /// Start the pause before the next question, or forget the answers when too little is typed.
    fn query_changed(&mut self) {
        self.listed = None;
        self.pending = None;
        if self.pages.is_empty() || self.query().chars().count() < SEARCH_MIN_CHARS {
            self.search_at = None;
            self.answers.fill_with(Answer::default);
            self.stale.fill(false);
        } else {
            for (answer, stale) in self.answers.iter_mut().zip(&mut self.stale) {
                *stale = answer.found().is_some();
                if !*stale {
                    *answer = Answer::None;
                }
            }
            self.search_at = Some(Instant::now() + SEARCH_PAUSE);
        }
    }

    fn pick(&mut self) -> DialogResult<PaletteAction> {
        match self.matches.get(self.selected).copied() {
            None => DialogResult::Continue,
            Some(Row::Entry(entry)) => {
                DialogResult::Submit(self.entries.swap_remove(entry).payload)
            }
            Some(Row::Hit(page, hit)) => match self.answers[page].found() {
                Some(found) => DialogResult::Submit(PaletteAction::OpenPageLink {
                    page: self.pages[page].clone(),
                    link: found.results[hit].link.clone(),
                }),
                None => DialogResult::Continue,
            },
            Some(Row::All(page)) => {
                self.listed = Some(page);
                self.recompute_matches();
                DialogResult::Continue
            }
        }
    }

    pub fn handle_click(&mut self, col: u16, row: u16) -> DialogResult<PaletteAction> {
        if !self
            .dialog_area
            .contains(ratatui::layout::Position::from((col, row)))
        {
            return DialogResult::Cancel;
        }
        let Some(display_idx) = self
            .visible_item_rows
            .iter()
            .find(|(r, _)| *r == row)
            .map(|(_, idx)| *idx)
        else {
            return DialogResult::Continue;
        };
        if !self.is_open(self.matches[display_idx]) {
            return DialogResult::Continue;
        }
        self.selected = display_idx;
        self.pick()
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        if col == 0 && row == 0 {
            return false;
        }
        let Some(display_idx) = self
            .visible_item_rows
            .iter()
            .find(|(r, _)| *r == row)
            .map(|(_, idx)| *idx)
        else {
            return false;
        };
        if self.selected == display_idx || !self.is_open(self.matches[display_idx]) {
            return false;
        }
        self.selected = display_idx;
        self.moved = true;
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<PaletteAction> {
        // Ctrl+K closes the palette again. Without this the wildcard arm
        // forwards it to tui_input, which drops it, stranding the palette.
        if matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            return DialogResult::Cancel;
        }
        match key.code {
            KeyCode::Esc => DialogResult::Cancel,
            KeyCode::Up => {
                self.step(false);
                DialogResult::Continue
            }
            KeyCode::Down => {
                self.step(true);
                DialogResult::Continue
            }
            KeyCode::Enter => {
                if self.matches.is_empty() && !self.is_searching() {
                    return DialogResult::Cancel;
                }
                self.pick()
            }
            _ => {
                let before = self.query().to_owned();
                self.input.handle_event(&crossterm::event::Event::Key(key));
                if self.query() != before {
                    self.query_changed();
                }
                self.recompute_matches();
                if let Some(message) = super::cheats::match_cheat(self.input.value()) {
                    return DialogResult::Submit(PaletteAction::Cheat(message.to_string()));
                }
                DialogResult::Continue
            }
        }
    }

    fn is_searching(&self) -> bool {
        self.search_at.is_some() || self.pending.is_some()
    }

    /// A page's rows: its first hits and the way to the rest.
    fn hits(&self, page: usize) -> impl Iterator<Item = Row> {
        let found = self.answers[page].found();
        let (listed, total) = found.map_or((0, 0), |found| (found.results.len(), found.total));
        let shown = listed.min(HITS_SHOWN);
        let all = (total > shown).then_some(Row::All(page));
        (0..shown).map(move |hit| Row::Hit(page, hit)).chain(all)
    }

    /// List what fits, with the top row selected. An old result on top leaves nothing selected, so
    /// Enter waits for the answer.
    fn recompute_matches(&mut self) {
        self.matches = self.matching_rows();
        let top = self.matches.first();
        let is_open = top.is_none_or(|row| self.is_open(*row));
        self.selected = if is_open { 0 } else { self.matches.len() };
        self.moved = false;
    }

    fn matching_rows(&self) -> Vec<Row> {
        if let Some(page) = self.listed {
            let found = self.answers[page].found();
            let hits = found.map_or(0, |found| found.results.len());
            return (0..hits).map(|hit| Row::Hit(page, hit)).collect();
        }
        if self.query().is_empty() {
            let entries = sort_indices_by_group(&self.entries);
            return entries.into_iter().map(Row::Entry).collect();
        }
        let (stale, fresh): (Vec<usize>, Vec<usize>) =
            (0..self.pages.len()).partition(|page| self.stale[*page]);
        // Hits come before commands that have the typed letters only scattered.
        let query = self.query().to_lowercase();
        let any_hits = self.answers.iter().any(|answer| answer.found().is_some());
        let named = |entry: &usize| {
            let text = haystack(&self.entries[*entry]).to_lowercase();
            !any_hits || query.split_whitespace().all(|word| text.contains(word))
        };
        let (named, loose): (Vec<usize>, Vec<usize>) =
            self.matching_entries().into_iter().partition(named);
        let rows = |pages: Vec<usize>| pages.into_iter().flat_map(|page| self.hits(page));
        let named = named.into_iter().map(Row::Entry);
        named
            .chain(rows(fresh))
            .chain(rows(stale))
            .chain(loose.into_iter().map(Row::Entry))
            .collect()
    }

    /// The entries that fit the query, best first.
    fn matching_entries(&self) -> Vec<usize> {
        use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
        use nucleo_matcher::{Config, Matcher, Utf32Str};

        let mut matcher = Matcher::new(Config::DEFAULT);
        let atom = Atom::new(
            self.query(),
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );

        let mut scored: Vec<(usize, u16)> = Vec::new();
        let mut buf = Vec::new();
        for (idx, cmd) in self.entries.iter().enumerate() {
            let haystack = haystack(cmd);
            let h = Utf32Str::new(&haystack, &mut buf);
            if let Some(score) = atom.score(h, &mut matcher) {
                scored.push((idx, score));
            }
        }
        scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.into_iter().map(|(idx, _)| idx).collect()
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        self.visible_item_rows.clear();
        let dialog_width: u16 = area.width.saturating_sub(8).clamp(40, 70);
        let dialog_height: u16 = area.height.saturating_sub(6).clamp(10, 20);
        let block = Block::default()
            .style(Style::default().bg(theme.background))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .title(Line::styled(
                " Commands ",
                Style::default().fg(theme.title).bold(),
            ));
        let (dialog_area, inner) =
            super::render_dialog_frame(frame, area, dialog_width, dialog_height, block);
        self.dialog_area = dialog_area;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(1), // input
                Constraint::Length(1), // separator
                Constraint::Min(1),    // list
                Constraint::Length(1), // hint
            ])
            .split(inner);

        let input_line = Line::from(vec![
            Span::styled("> ", Style::default().fg(theme.accent).bold()),
            Span::styled(self.input.value(), Style::default().fg(theme.text)),
            Span::styled("_", Style::default().fg(theme.accent)),
        ]);
        frame.render_widget(Paragraph::new(input_line), chunks[0]);
        set_prefixed_input_cursor_position(frame, chunks[0], "> ", &self.input);

        let sep = "─".repeat(chunks[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                sep,
                Style::default().fg(theme.dimmed),
            ))),
            chunks[1],
        );

        let list_area = chunks[2];
        let visible = list_area.height as usize;

        // Each line with the `matches` index it belongs to, or None for a header.
        let mut lines: Vec<(Line, Option<usize>)> = Vec::new();
        let mut selected_line: usize = 0;
        let width = list_area.width as usize;
        let heading = |text: &str| {
            let style = Style::default().fg(theme.accent).bold();
            (Line::styled(text.to_owned(), style), None)
        };
        let note = |text: String| {
            let style = Style::default().fg(theme.dimmed);
            Line::styled(format!("  {text}"), style)
        };
        let mut last: Option<Row> = None;
        let mut last_group: Option<PaletteGroup> = None;
        for (display_idx, &row) in self.matches.iter().enumerate() {
            match row {
                Row::Entry(entry) => {
                    let group = self.entries[entry].group;
                    // Fuzzy results mix groups, so these headers need an empty query.
                    if self.query().is_empty() && last_group != Some(group) {
                        lines.push(heading(group.label()));
                        last_group = Some(group);
                    } else if matches!(last, Some(Row::Hit(..) | Row::All(_))) {
                        lines.push(heading("Commands"));
                    }
                }
                Row::Hit(page, 0) => {
                    // Names the plugin, whatever the length of the title, and a long id leaves some of it.
                    let SearchPage {
                        title, plugin_id, ..
                    } = &self.pages[page];
                    let from = format!(" · {plugin_id}");
                    let room = width.saturating_sub(from.width()).max(width / 4);
                    let title = truncate_with_ellipsis(title, room);
                    let from = truncate_with_ellipsis(&from, width.saturating_sub(title.width()));
                    let (mut line, _) = heading(&title);
                    line.push_span(Span::styled(from, Style::default().fg(theme.dimmed)));
                    lines.push((line, None));
                }
                Row::Hit(..) | Row::All(_) => {}
            }
            last = Some(row);
            let selected = display_idx == self.selected;
            let row_lines = match row {
                Row::Entry(entry) => {
                    vec![self.entry_line(&self.entries[entry], selected, width, theme)]
                }
                Row::Hit(page, hit) => {
                    let found = self.answers[page].found();
                    let result = found.map(|found| &found.results[hit]);
                    result.map_or_else(Vec::new, |result| {
                        self.hit_lines(result, selected, width, theme)
                    })
                }
                Row::All(page) => {
                    let total = self.answers[page].found().map_or(0, |found| found.total);
                    let title = &self.pages[page].title;
                    vec![Line::from(vec![
                        prefix(selected, theme),
                        Span::styled(
                            format!("All {total} on {title}"),
                            title_style(selected, theme),
                        ),
                    ])]
                }
            };
            lines.extend(row_lines.into_iter().map(|line| (line, Some(display_idx))));
            if selected {
                selected_line = lines.len().saturating_sub(1);
            }
        }
        let mut notes = Vec::new();
        if let Some(found) = self.listed.and_then(|page| self.answers[page].found()) {
            let shown = found.results.len();
            if found.total > shown {
                notes.push(note(format!("The first {shown} of {}", found.total)));
            }
        }
        for (page, answer) in self.pages.iter().zip(&self.answers) {
            if matches!(answer, Answer::Failed) {
                let title = truncate_with_ellipsis(&page.title, 24);
                let text = format!("No answer from {title}. Change the text to ask again.");
                let rows = super::info::wrap_to_width(&text, width.saturating_sub(2));
                notes.extend(rows.into_iter().map(note));
            }
        }
        if self.matches.is_empty() {
            if self.is_searching() {
                lines.push((note("Searching…".into()), None));
            } else if notes.is_empty() {
                lines.push((note("No matches".into()), None));
            }
        }
        // However many rows there are, the notes stay in sight below them.
        let notes_room = visible.saturating_sub(lines.len()).max(visible / 2);
        notes.truncate(notes_room);
        let visible = visible - notes.len();
        let start = selected_line.saturating_sub(visible.saturating_sub(1));
        let end = (start + visible).min(lines.len());
        for (i, line_idx) in (start..end).enumerate() {
            if let Some(idx) = lines[line_idx].1 {
                self.visible_item_rows.push((list_area.y + i as u16, idx));
            }
        }
        let rows = lines.drain(start..end).map(|(line, _)| line);
        let shown: Vec<Line> = rows.chain(notes).collect();
        frame.render_widget(Paragraph::new(shown), list_area);

        let footer_left = Line::from(vec![
            Span::styled("↑↓", Style::default().fg(theme.hint)),
            Span::raw(" navigate  "),
            Span::styled("Enter", Style::default().fg(theme.hint)),
            Span::raw(" run  "),
            Span::styled("Esc", Style::default().fg(theme.hint)),
            Span::raw(" close"),
        ]);
        frame.render_widget(Paragraph::new(footer_left), chunks[3]);
    }

    /// A command with its key, or a session with its state and the typed words marked. A title that
    /// needs the room takes the place of the state's age.
    fn entry_line(
        &self,
        cmd: &PaletteCommand,
        selected: bool,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let style = title_style(selected, theme);
        let (title, right) = match &cmd.state {
            Some(state) => {
                let name = cmd.title.strip_prefix(JUMP_TO_SESSION);
                let name = name.unwrap_or(&cmd.title);
                let jump = if width < NARROW_COLS {
                    ""
                } else {
                    JUMP_TO_SESSION
                };
                let mut text = self.with_age(Some(state.text), state.at);
                // The mark before the title and the gap after it take two columns each.
                if jump.width() + name.width() + text.width() + 4 > width {
                    text = state.text.into();
                }
                let mut title = vec![Span::styled(jump, style)];
                title.extend(marked(name, self.query(), style));
                (
                    title,
                    Span::styled(text, Style::default().fg(state.color(theme))),
                )
            }
            None => (
                vec![Span::styled(cmd.title.clone(), style)],
                Span::styled(cmd.hotkey.clone(), Style::default().fg(theme.hint)),
            ),
        };
        spread(vec![prefix(selected, theme)], title, right, width)
    }

    /// `state` and how long ago it began, as in `Idle · 3h`.
    fn with_age(&self, state: Option<&str>, at: Option<Timestamp>) -> String {
        let age = at.map(|at| message_time::age(&self.clock.zone(), at, Timestamp::now()));
        let parts: Vec<&str> = state.into_iter().chain(age.as_deref()).collect();
        parts.join(" · ")
    }

    /// The title with its state and age, and below it the matching text with where it is from.
    fn hit_lines(
        &self,
        result: &PluginSearchResult,
        selected: bool,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let dimmed = Style::default().fg(theme.dimmed);
        let tone = result.status.as_ref().and_then(|status| status.tone);
        let status = result.status.as_ref().map(|status| &*status.text);
        let state = self.with_age(status, result.at);
        let mark = result.status.as_ref().map_or(" ", |_| tone_mark(tone));
        let left = vec![
            prefix(selected, theme),
            Span::styled(format!("{mark} "), tone_style(tone, theme)),
        ];
        let state = Span::styled(state, tone_style(tone, theme));
        let title = marked(&result.title, self.query(), title_style(selected, theme));
        let mut lines = vec![spread(left, title, state, width)];
        if result.detail.is_some() || result.meta.is_some() {
            let detail = result.detail.as_deref().unwrap_or_default();
            let detail = marked(detail, self.query(), dimmed);
            let meta = Span::styled(result.meta.clone().unwrap_or_default(), dimmed);
            lines.push(spread(vec![Span::raw("    ")], detail, meta, width));
        }
        lines
    }
}

fn prefix(selected: bool, theme: &Theme) -> Span<'static> {
    let prefix = if selected { "▶ " } else { "  " };
    Span::styled(prefix, title_style(selected, theme))
}

fn title_style(selected: bool, theme: &Theme) -> Style {
    if selected {
        Style::default().fg(theme.title).bold()
    } else {
        Style::default().fg(theme.text)
    }
}

fn tone_mark(tone: Option<Tone>) -> &'static str {
    match tone {
        None | Some(Tone::Neutral) => "·",
        Some(Tone::Info) => "•",
        Some(Tone::Success) => "✓",
        Some(Tone::Warn) => "!",
        Some(Tone::Danger) => "✗",
    }
}

/// `left` and `text`, cut to what `right` leaves, and `right` at the end of the row. A `right`
/// that would take more than half of the row is cut too.
fn spread(
    left: Vec<Span<'static>>,
    text: Vec<Span<'static>>,
    mut right: Span<'static>,
    width: usize,
) -> Line<'static> {
    let left_width: usize = left.iter().map(Span::width).sum();
    right.content = truncate_with_ellipsis(&right.content, width / 2).into();
    let gap = if right.content.is_empty() { 0 } else { 2 };
    let room = width.saturating_sub(left_width + right.width() + gap);
    let whole: String = text.iter().map(|span| &*span.content).collect();
    let shown = truncate_with_ellipsis(&whole, room);
    // The bytes of `whole` that stay; what follows in `shown` is the "…".
    let mut kept = if shown == whole {
        whole.len()
    } else {
        shown.rfind('…').unwrap_or(0)
    };
    let dots = shown[kept..].to_owned();
    let mut spans = left;
    for span in text {
        let end = span.content.len().min(kept);
        kept -= end;
        spans.push(Span::styled(span.content[..end].to_owned(), span.style));
        if end < span.content.len() {
            spans.push(Span::styled(dots, span.style));
            break;
        }
    }
    let spare = room.saturating_sub(shown.width());
    spans.push(Span::raw(" ".repeat(spare + gap)));
    spans.push(right);
    Line::from(spans)
}

/// What an entry is found by.
fn haystack(cmd: &PaletteCommand) -> String {
    let mut haystack = cmd.title.clone();
    for kw in &cmd.keywords {
        haystack.push(' ');
        haystack.push_str(kw);
    }
    haystack
}

/// `text` with every typed word of two letters or more underlined, whatever its case and accents.
fn marked(text: &str, query: &str, style: Style) -> Vec<Span<'static>> {
    use unicode_normalization::char::is_combining_mark;
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;

    let fold = |letter: &str| {
        letter
            .nfd()
            .filter(|c| !is_combining_mark(*c))
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let query = fold(query);
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|word| word.chars().count() > 1)
        .collect();
    // Whole letters: an accent in a span of its own isn't drawn.
    let letters = text.grapheme_indices(true);
    let folded: Vec<(usize, String)> = letters.map(|(at, letter)| (at, fold(letter))).collect();
    let word_len = |start: usize| {
        let ends = words.iter().filter_map(|word| {
            let mut rest = *word;
            for (count, (_, part)) in folded[start..].iter().enumerate() {
                rest = rest.strip_prefix(part.as_str())?;
                if rest.is_empty() {
                    return Some(count + 1);
                }
            }
            None
        });
        ends.max()
    };
    let end = |at: usize| folded.get(at).map_or(text.len(), |(byte, _)| *byte);
    let (mut spans, mut done, mut at) = (Vec::new(), 0, 0);
    while at < folded.len() {
        let Some(len) = word_len(at) else {
            at += 1;
            continue;
        };
        spans.push(Span::styled(text[end(done)..end(at)].to_owned(), style));
        let mark = style.bold().underlined();
        spans.push(Span::styled(text[end(at)..end(at + len)].to_owned(), mark));
        at += len;
        done = at;
    }
    spans.push(Span::styled(text[end(done)..].to_owned(), style));
    spans.retain(|span| !span.content.is_empty());
    spans
}

/// Truncate to `max_cols` terminal columns, appending "…" if cut. Counts
/// Unicode display width and cuts only on char boundaries.
fn truncate_with_ellipsis(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if s.width() <= max_cols {
        return s.to_string();
    }
    // Reserve a cell for the ellipsis, then walk char by char within budget.
    let budget = max_cols - 1;
    let mut used = 0usize;
    let mut cut_byte = 0usize;
    for (i, ch) in s.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        cut_byte = i + ch.len_utf8();
    }
    format!("{}…", &s[..cut_byte])
}

/// Stable sort by group then insertion order, for the no-query layout.
fn sort_indices_by_group(entries: &[PaletteCommand]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..entries.len()).collect();
    idx.sort_by_key(|&i| (entries[i].group.order(), i));
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::{ctrl_key, key};

    fn make_dialog() -> CommandPaletteDialog {
        CommandPaletteDialog::new(builtin_commands(false))
    }

    fn type_query(dialog: &mut CommandPaletteDialog, text: &str) {
        for c in text.chars() {
            dialog.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn enter_submits_the_entry_payload_and_the_close_keys_cancel() {
        let mut dialog = make_dialog();
        type_query(&mut dialog, "settings");
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(PaletteAction::Invoke(id)) => assert_eq!(id, ActionId::Settings),
            _ => panic!("expected Submit(Invoke(Settings))"),
        }

        // Esc closes, and so does Ctrl+K again, in either case the terminal
        // may send it in.
        let mut dialog = make_dialog();
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
        for c in ['k', 'K'] {
            assert!(matches!(
                dialog.handle_key(ctrl_key(KeyCode::Char(c))),
                DialogResult::Cancel
            ));
        }

        // A dynamic session entry round-trips its session id.
        let entries = vec![PaletteCommand {
            id: "jump-test",
            title: "Jump to my-session".to_string(),
            group: PaletteGroup::Sessions,
            keywords: vec!["session"],
            hotkey: String::new(),
            state: None,
            payload: PaletteAction::JumpToSession("s7".into()),
        }];
        match CommandPaletteDialog::new(entries).handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(PaletteAction::JumpToSession(id)) => assert_eq!(id, "s7"),
            _ => panic!("expected JumpToSession"),
        }
    }

    fn searching(titles: &[&str]) -> CommandPaletteDialog {
        let mut dialog = make_dialog();
        dialog.set_search_pages(titles.iter().map(|title| page(title)).collect());
        dialog
    }

    fn page(title: &str) -> SearchPage {
        SearchPage {
            plugin_id: "acme.notes".into(),
            id: title.to_lowercase(),
            title: title.into(),
            worker: Some("1".into()),
        }
    }

    /// Lets `page` answer with `count` of `total` results whose links are `link`.0 and so on.
    fn answer(
        dialog: &mut CommandPaletteDialog,
        page: usize,
        link: &str,
        count: usize,
        total: usize,
    ) {
        let results: Vec<_> = (0..count)
            .map(|n| serde_json::json!({ "title": format!("Note {n}."), "link": format!("{link}.{n}"), "detail": "x" }))
            .collect();
        let found = serde_json::json!({ "total": total, "results": results });
        let (sender, answers) = std::sync::mpsc::channel();
        let found = serde_json::from_value(found).unwrap();
        sender.send((page, found)).unwrap();
        dialog.await_answers(PendingAnswers::new(answers, JoinSet::new()));
        assert!(dialog.apply_answers());
    }

    #[test]
    fn a_pages_results_join_the_commands_and_open_its_link() {
        let mut dialog = searching(&["Notes", "Tasks"]);
        type_query(&mut dialog, "s");
        assert_eq!(dialog.take_due_search(Instant::now() + SEARCH_PAUSE), None);
        type_query(&mut dialog, "ettings");
        assert_eq!(dialog.take_due_search(Instant::now()), None);
        let due = Instant::now() + SEARCH_PAUSE;
        assert_eq!(dialog.take_due_search(due).as_deref(), Some("settings"));
        assert_eq!(dialog.take_due_search(due), None);

        answer(&mut dialog, 1, "t", 4, 9);
        assert!(matches!(dialog.matches[0], Row::Entry(_)));
        // A row the user moved to stays selected when another answer comes in above it.
        while dialog.matches[dialog.selected] != Row::Hit(1, 2) {
            dialog.handle_key(key(KeyCode::Down));
        }
        let before = dialog.selected;
        answer(&mut dialog, 0, "n", 1, 1);
        assert_eq!(dialog.selected, before + 1);
        assert_eq!(dialog.matches[dialog.selected], Row::Hit(1, 2));

        dialog.handle_key(key(KeyCode::Down));
        assert_eq!(dialog.matches[dialog.selected], Row::All(1));
        dialog.handle_key(key(KeyCode::Enter));
        assert_eq!(dialog.matches.len(), 4);
        dialog.selected = 3;
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(PaletteAction::OpenPageLink { page: opened, link }) => {
                assert_eq!((opened, &*link), (page("Tasks"), "t.3"));
            }
            _ => panic!("expected OpenPageLink"),
        }
    }

    #[test]
    fn results_stand_above_commands_that_lack_a_typed_word() {
        for (typed, is_named) in [("stg", false), ("live keys", true)] {
            let mut dialog = searching(&["Notes"]);
            type_query(&mut dialog, typed);
            // The first row counts as chosen once the user has gone back to it.
            dialog.handle_key(key(KeyCode::Down));
            dialog.handle_key(key(KeyCode::Up));
            let chosen = dialog.matches[dialog.selected];
            answer(&mut dialog, 0, "n", 1, 1);
            assert_eq!(dialog.matches[0] == chosen, is_named, "{typed}");
            assert_eq!(dialog.matches[dialog.selected], chosen, "{typed}");
        }
    }

    #[test]
    fn typed_words_are_marked_whatever_their_case_and_accents() {
        // An accent can also be a character of its own.
        for cafe in ["Caf\u{e9}", "Cafe\u{301}"] {
            let marked = marked(&format!("{cafe}, CACHE"), "cafe cache", Style::default());
            let marked: Vec<&str> = marked.iter().map(|span| &*span.content).collect();
            assert_eq!(marked, [cafe, ", ", "CACHE"]);
        }
    }

    #[test]
    fn a_cut_title_shows_it_and_keeps_what_follows_at_the_edge() {
        // The cut falls between two spans, or into a wide character.
        for (parts, row) in [
            (["abcd", "ef"], "abc…  X"),
            (["ab日", "本"], "ab…   X"),
            (["ab", "cd"], "abcd  X"),
        ] {
            let text = parts.map(Span::raw).to_vec();
            let line = spread(Vec::new(), text, Span::raw("X"), 7);
            assert_eq!(line.to_string(), row);
        }
    }

    #[test]
    fn the_notes_stay_in_sight_below_a_full_list() {
        use crate::tui::dialogs::test_render::{draw, text};

        let mut dialog = searching(&["Notes", "Tasks"]);
        type_query(&mut dialog, "note");
        answer(&mut dialog, 0, "n", 50, 60);
        // Nobody is left to answer for Tasks.
        assert!(dialog.apply_answers());
        dialog.listed = Some(0);
        dialog.recompute_matches();
        for (row, shown) in [(0, "Notes · acme.notes"), (49, "Note 49.")] {
            dialog.selected = row;
            let screen = text(&draw(80, 24, |frame, theme| {
                dialog.render(frame, frame.area(), theme)
            }));
            assert!(screen.contains(shown), "{screen}");
            assert!(screen.contains("The first 50 of 60"), "{screen}");
            assert!(screen.contains("No answer from Tasks."), "{screen}");
        }
    }

    #[test]
    fn results_go_with_their_worker_and_the_next_one_is_asked_the_same_text() {
        let mut dialog = searching(&["Notes"]);
        type_query(&mut dialog, "stg");
        for worker in [None, Some("2")] {
            dialog.take_due_search(Instant::now() + SEARCH_PAUSE);
            answer(&mut dialog, 0, "n.90", 1, 1);
            assert!(!dialog.set_search_pages(dialog.pages.clone()));
            assert_eq!(dialog.matches[dialog.selected], Row::Hit(0, 0));

            let replaced = SearchPage {
                worker: worker.map(str::to_owned),
                ..page("Notes")
            };
            assert!(dialog.set_search_pages(vec![replaced]));
            assert!(matches!(dialog.matches[0], Row::Entry(_)));
            // Not the command that is on top now.
            let enter = dialog.handle_key(key(KeyCode::Enter));
            assert!(matches!(enter, DialogResult::Continue));
            let asked = dialog.take_due_search(Instant::now() + SEARCH_PAUSE);
            assert_eq!(asked.as_deref(), Some("stg"));
        }
    }

    #[test]
    fn a_result_of_an_earlier_text_cannot_be_opened() {
        let mut dialog = searching(&["Notes", "Tasks"]);
        type_query(&mut dialog, "90");
        answer(&mut dialog, 1, "t.90", 1, 1);
        assert_eq!(dialog.matches, [Row::Hit(1, 0)]);
        // An answer that comes in above a result doesn't take its place under the user's Enter.
        answer(&mut dialog, 0, "n.90", 1, 1);
        assert_eq!(dialog.matches, [Row::Hit(0, 0), Row::Hit(1, 0)]);
        assert_eq!(dialog.selected, 1);

        type_query(&mut dialog, "1");
        assert_eq!(dialog.matches.len(), 2);
        for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Enter] {
            let done = dialog.handle_key(key(code));
            assert!(matches!(done, DialogResult::Continue));
        }
        answer(&mut dialog, 0, "n.901", 1, 1);
        match dialog.handle_key(key(KeyCode::Enter)) {
            DialogResult::Submit(PaletteAction::OpenPageLink { link, .. }) => {
                assert_eq!(link, "n.901.0");
            }
            _ => panic!("expected OpenPageLink"),
        }
    }
}
