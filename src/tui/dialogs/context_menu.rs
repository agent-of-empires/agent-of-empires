//! Context actions anchored to a sidebar row.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

use super::DialogResult;
use crate::tui::styles::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuAction {
    Rename,
    Delete,
    /// Archive or unarchive the session (the `'z'` hotkey).
    ToggleArchive,
    /// Snooze or wake the session (the `'h'` hotkey). Snoozing opens the
    /// duration picker; unsnoozing wakes the row immediately.
    ToggleSnooze,
    /// Mark the session read or unread (the `'u'` hotkey).
    ToggleUnread,
    /// Open the new-session dialog (`'n'`).
    NewSession,
    /// New session prefilled from the right-clicked row (`'N'`): a session row
    /// inherits its repo path, group, agent and view, and its sandbox when it has
    /// one; a project or group row a member's path.
    NewFromSelection,
    /// Fork the session into an independent one resuming its conversation.
    Fork,
    /// Open the Session's associated record at the given index in the browser.
    OpenSource(usize),
    /// Flip the persisted view between structured (ACP) and tmux terminal.
    /// Confirmed first, since the swap destroys in-flight history.
    SwitchView,
    /// Open the sort-order picker (`'o'`).
    OpenSortPicker,
    /// Attach another repo to this session.
    AddProject,
    /// Open the group-by mode picker (`'g'`).
    OpenGroupPicker,
    /// Open the selected plugin row's terminal view.
    OpenPluginView,
    /// Start the selected plugin row's terminal view again.
    RestartPluginView,
    /// Open the selected plugin row's page in the web dashboard.
    OpenPluginPage,
    /// Open the plugin manager on the selected row's plugin.
    PluginSettings,
    /// Pin or unpin the project header (project view only, `'p'`).
    TogglePin,
    /// Purge every trashed session (`aoe session empty-trash`). Confirmed
    /// first, being irreversible.
    EmptyTrash,
    /// Restore all from Trash, or unarchive all. Reversible, so no confirm.
    RestoreAll,
    /// Collapse or expand the section the menu was opened on.
    ToggleSectionCollapse,
    /// Hide or unhide the session or group, or unhide the group hiding the session (`'w'`).
    ToggleHidden,
    /// Restore a trashed session.
    Restore,
    Recovery,
    ObserveExisting,
    RetryOperation,
    StopExisting,
    RetryTrash,
    /// Set the session's own `mcp.access` layer to the level the row names.
    SetMcpAccess(aoe_daemon_client::McpAccess),
}

impl ContextMenuAction {
    /// Same vocabulary as `ActionId::feature_use`, so a menu click and its hotkey count alike.
    pub fn feature_use(self) -> Option<crate::telemetry::feature_use::FeatureUse> {
        use crate::telemetry::feature_use::FeatureUse as F;
        Some(match self {
            ContextMenuAction::ToggleArchive => F::ArchiveToggle,
            ContextMenuAction::ToggleSnooze => F::SnoozeToggle,
            ContextMenuAction::ToggleUnread => F::UnreadToggle,
            ContextMenuAction::NewFromSelection => F::NewFromSelection,
            ContextMenuAction::Fork => F::Fork,
            ContextMenuAction::TogglePin => F::ProjectPinToggle,
            ContextMenuAction::EmptyTrash => F::TrashEmpty,
            ContextMenuAction::Restore => F::TrashRestore,
            _ => return None,
        })
    }
}

struct ContextSourceLink {
    url: String,
    plugin_id: Option<String>,
}

pub struct SessionMenuTarget {
    pub id: String,
    pub profile: String,
    pub generation: u64,
    pub epoch: Option<String>,
}

/// The change the hide row names, kept from when the menu opened: another Client can move
/// the session to a different group before the row is picked.
pub enum HideTarget {
    Session { id: String, hidden: bool },
    Group(crate::daemon::HideGroupBody),
}

pub struct ContextMenuDialog {
    items: Vec<(ContextMenuAction, String)>,
    /// The highlighted item. Opens at `Some(0)` so Enter submits the first
    /// item, but hover clears it to `None` once the cursor leaves every row.
    highlight: Option<usize>,
    /// Where the popup's top-left wants to sit; the renderer clamps it into
    /// the visible area.
    anchor: (u16, u16),
    /// Last rendered rect, so click-outside needs no layout math.
    last_area: Rect,
    session_target: Option<SessionMenuTarget>,
    /// The session whose row opened the menu, which the reach row acts on.
    reach_target: Option<String>,
    /// The associated records `OpenSource` can open, in menu order.
    source_links: Vec<ContextSourceLink>,
    /// First visible item, adjusted on render to keep the highlight visible.
    scroll: usize,
    hide_target: Option<HideTarget>,
}

/// The menu item at `(col, row)`, or `None` on any border, past the visible
/// items, or outside `area`. Every border direction is excluded, or a click on
/// the right-hand border would dispatch the row it sits beside.
fn row_to_item_idx(
    area: Rect,
    items_len: usize,
    scroll: usize,
    col: u16,
    row: u16,
) -> Option<usize> {
    if !area.contains(Position::from((col, row))) {
        return None;
    }
    let inner_x = area.x.saturating_add(1);
    let last_inner_x = area.right().saturating_sub(1);
    if col < inner_x || col >= last_inner_x {
        return None;
    }
    let inner_y = area.y.saturating_add(1);
    let last_inner_y = area.bottom().saturating_sub(1);
    if row < inner_y || row >= last_inner_y {
        return None;
    }
    let idx = scroll + (row - inner_y) as usize;
    (idx < items_len).then_some(idx)
}

impl ContextMenuDialog {
    /// Build the session row's menu. Each `Option` argument hides its row when
    /// `None` and carries the current state when `Some`, which flips the label:
    /// `snooze` (hidden for a header row, where the `'h'` keybinding collapses),
    /// `unread` (hidden when the feature is off), `can_fork` (only for an agent
    /// that can actually fork), and `switch_view` (only for a row that can
    /// change views, labelled with the view it lands on).
    pub fn for_session(
        anchor: (u16, u16),
        is_archived: bool,
        snooze: Option<bool>,
        unread: Option<bool>,
        can_fork: bool,
        switch_view: Option<bool>,
    ) -> Self {
        let archive_label = if is_archived { "Unarchive" } else { "Archive" };
        let mut items: Vec<(ContextMenuAction, &'static str)> = vec![
            (ContextMenuAction::NewFromSelection, "New Session"),
            (ContextMenuAction::Rename, "Rename"),
            (ContextMenuAction::ToggleArchive, archive_label),
        ];
        if let Some(is_snoozed) = snooze {
            let snooze_label = if is_snoozed { "Unsnooze" } else { "Snooze" };
            items.push((ContextMenuAction::ToggleSnooze, snooze_label));
        }
        if let Some(is_unread) = unread {
            let unread_label = if is_unread {
                "Mark read"
            } else {
                "Mark unread"
            };
            items.push((ContextMenuAction::ToggleUnread, unread_label));
        }
        items.push((ContextMenuAction::AddProject, "Add project"));
        items.push((ContextMenuAction::Delete, "Delete"));
        if can_fork {
            items.push((ContextMenuAction::Fork, "Fork session"));
        }
        if let Some(is_structured) = switch_view {
            let label = if is_structured {
                "Switch to terminal"
            } else {
                "Switch to structured"
            };
            items.push((ContextMenuAction::SwitchView, label));
        }
        Self::new(anchor, items)
    }

    /// Adds the hide row: before Add project on a session's menu, last on a group's.
    pub fn with_hide(mut self, target: HideTarget) -> Self {
        let at = self
            .items
            .iter()
            .position(|(action, _)| *action == ContextMenuAction::AddProject);
        let label = match (&target, at) {
            (HideTarget::Session { hidden: true, .. }, _) => "Hide",
            (HideTarget::Session { hidden: false, .. }, _) => "Unhide",
            (HideTarget::Group(body), _) if body.hidden => "Hide Group",
            (HideTarget::Group(_), Some(_)) => "Unhide group",
            (HideTarget::Group(_), None) => "Unhide Group",
        };
        self.items.insert(
            at.unwrap_or(self.items.len()),
            (ContextMenuAction::ToggleHidden, label.to_string()),
        );
        self.hide_target = Some(target);
        self
    }

    /// Adds the row that steps the session's own `mcp.access` layer, labelled with the level
    /// it lands on.
    pub fn with_mcp_access(
        mut self,
        session_id: &str,
        level: aoe_daemon_client::McpAccess,
    ) -> Self {
        self.reach_target = Some(session_id.to_owned());
        use aoe_daemon_client::McpAccess;
        let (next, label) = match level {
            McpAccess::Inherit => (McpAccess::Tree, "AoE tools reach: set to own tree"),
            McpAccess::Tree => (McpAccess::Profile, "AoE tools reach: set to whole profile"),
            McpAccess::Profile => (McpAccess::Full, "AoE tools reach: set to everything"),
            McpAccess::Full => (McpAccess::Inherit, "AoE tools reach: inherit"),
        };
        let at = self
            .items
            .iter()
            .position(|(action, _)| *action == ContextMenuAction::SwitchView)
            .unwrap_or(self.items.len());
        self.items.insert(
            at,
            (ContextMenuAction::SetMcpAccess(next), label.to_string()),
        );
        if matches!(level, McpAccess::Profile | McpAccess::Full) {
            self.items.insert(
                at + 1,
                (
                    ContextMenuAction::SetMcpAccess(McpAccess::Tree),
                    "AoE tools reach: set to own tree".to_string(),
                ),
            );
        }
        if matches!(level, McpAccess::Tree | McpAccess::Profile) {
            let at = self
                .items
                .iter()
                .position(|(action, _)| *action == ContextMenuAction::SwitchView)
                .unwrap_or(self.items.len());
            self.items.insert(
                at,
                (
                    ContextMenuAction::SetMcpAccess(McpAccess::Inherit),
                    "AoE tools reach: inherit".to_string(),
                ),
            );
        }
        self
    }

    /// Adds rows that open the Session's associated records. Each entry is
    /// `(label, url, publisher plugin id)`.
    pub fn with_source_links(
        mut self,
        links: impl IntoIterator<Item = (String, String, Option<String>)>,
    ) -> Self {
        for (label, url, plugin_id) in links {
            let index = self.source_links.len();
            self.source_links.push(ContextSourceLink { url, plugin_id });
            self.items
                .push((ContextMenuAction::OpenSource(index), label));
        }
        self
    }

    pub fn with_recovery(
        mut self,
        recovery: Option<&crate::session::SessionRecovery>,
        current: bool,
        controls_available: bool,
    ) -> Self {
        let Some(recovery) = recovery else {
            return self;
        };
        self.items.push((
            ContextMenuAction::Recovery,
            "Recovery diagnostic and choices".to_owned(),
        ));
        if current && recovery.actions.attach {
            self.items.push((
                ContextMenuAction::ObserveExisting,
                "Observe existing runtime / transcript".to_owned(),
            ));
        }
        if current && controls_available {
            if recovery.actions.retry_operation {
                self.items.push((
                    ContextMenuAction::RetryOperation,
                    "Retry operation with explicit input".to_owned(),
                ));
            }
            if recovery.actions.stop {
                self.items.push((
                    ContextMenuAction::StopExisting,
                    "Stop owned runtime".to_owned(),
                ));
            }
        }
        self
    }

    pub fn for_trashed_session(anchor: (u16, u16), unfinished: bool) -> Self {
        Self::new(
            anchor,
            if unfinished {
                vec![(ContextMenuAction::RetryTrash, "Retry Trash")]
            } else {
                vec![
                    (ContextMenuAction::Restore, "Restore"),
                    (ContextMenuAction::Delete, "Delete"),
                ]
            },
        )
    }

    pub fn with_session_target(
        mut self,
        id: &str,
        profile: &str,
        generation: u64,
        epoch: Option<&str>,
    ) -> Self {
        self.session_target = Some(SessionMenuTarget {
            id: id.to_owned(),
            profile: profile.to_owned(),
            generation,
            epoch: epoch.map(str::to_owned),
        });
        self
    }

    pub fn session_target(&self) -> Option<&SessionMenuTarget> {
        self.session_target.as_ref()
    }

    pub fn reach_target(&self) -> Option<&str> {
        self.reach_target.as_deref()
    }

    pub fn source_url(&self, index: usize) -> Option<&str> {
        self.source_links.get(index).map(|link| link.url.as_str())
    }

    /// The record at `index` and its plugin publisher, if any.
    pub fn source_link(&self, index: usize) -> Option<(&str, Option<&str>)> {
        self.source_links
            .get(index)
            .map(|link| (link.url.as_str(), link.plugin_id.as_deref()))
    }

    pub fn into_hide_target(self) -> Option<HideTarget> {
        self.hide_target
    }

    pub fn is_read_only_session_menu(&self) -> bool {
        self.items.iter().all(|(action, _)| {
            matches!(
                action,
                ContextMenuAction::Restore
                    | ContextMenuAction::Delete
                    | ContextMenuAction::RetryTrash
                    | ContextMenuAction::NewSession
                    | ContextMenuAction::OpenSource(_)
                    | ContextMenuAction::OpenSortPicker
                    | ContextMenuAction::OpenGroupPicker
            )
        })
    }

    pub fn for_group(anchor: (u16, u16)) -> Self {
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::NewFromSelection, "New Session"),
                (ContextMenuAction::Rename, "Rename Group"),
                (ContextMenuAction::Delete, "Delete Group"),
            ],
        )
    }

    /// Menu for a plugin page's row. Only an `approved` plugin can run its view.
    pub fn for_plugin_page(anchor: (u16, u16), approved: bool) -> Self {
        let mut items = vec![
            (ContextMenuAction::OpenPluginPage, "Open in browser"),
            (ContextMenuAction::PluginSettings, "Plugin settings"),
        ];
        if approved {
            items.insert(0, (ContextMenuAction::OpenPluginView, "Open"));
            items.insert(2, (ContextMenuAction::RestartPluginView, "Restart"));
        }
        Self::new(anchor, items)
    }

    /// Menu for the home terminal's row.
    pub fn for_home_terminal(anchor: (u16, u16)) -> Self {
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::OpenPluginView, "Open"),
                (ContextMenuAction::OpenPluginPage, "Open in browser"),
            ],
        )
    }

    /// Menu for a project header. Project groups are automatic, so there is no
    /// Rename/Delete; the pin toggle lets the project persist with no sessions.
    pub fn for_project_group(anchor: (u16, u16), is_pinned: bool) -> Self {
        let pin_label = if is_pinned {
            "Unpin project"
        } else {
            "Pin project"
        };
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::NewFromSelection, "New Session"),
                (ContextMenuAction::TogglePin, pin_label),
            ],
        )
    }

    /// Menu for the Trash section header: empty it, restore everything, or
    /// fold it away.
    pub fn for_trash_section(anchor: (u16, u16), collapsed: bool) -> Self {
        let collapse_label = if collapsed { "Expand" } else { "Collapse" };
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::EmptyTrash, "Empty Trash"),
                (ContextMenuAction::RestoreAll, "Restore All"),
                (ContextMenuAction::ToggleSectionCollapse, collapse_label),
            ],
        )
    }

    /// Menu for the Hidden section header.
    pub fn for_hidden_section(anchor: (u16, u16), collapsed: bool) -> Self {
        let collapse_label = if collapsed { "Expand" } else { "Collapse" };
        Self::new(
            anchor,
            vec![(ContextMenuAction::ToggleSectionCollapse, collapse_label)],
        )
    }

    /// Menu for the Archived section header. Archiving is reversible, so there
    /// is no destructive "empty" action.
    pub fn for_archived_section(anchor: (u16, u16), collapsed: bool) -> Self {
        let collapse_label = if collapsed { "Expand" } else { "Collapse" };
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::RestoreAll, "Restore All"),
                (ContextMenuAction::ToggleSectionCollapse, collapse_label),
            ],
        )
    }

    /// Menu for a right-click on empty sidebar space, holding the `'n'` /
    /// `'o'` / `'g'` entry points.
    pub fn for_empty_sidebar(anchor: (u16, u16)) -> Self {
        Self::new(
            anchor,
            vec![
                (ContextMenuAction::NewSession, "New Session"),
                (ContextMenuAction::OpenSortPicker, "Change Sort"),
                (ContextMenuAction::OpenGroupPicker, "Change Grouping"),
            ],
        )
    }

    fn new(anchor: (u16, u16), items: Vec<(ContextMenuAction, &'static str)>) -> Self {
        Self {
            items: items
                .into_iter()
                .map(|(action, label)| (action, label.to_string()))
                .collect(),
            highlight: Some(0),
            anchor,
            last_area: Rect::default(),
            session_target: None,
            reach_target: None,
            source_links: Vec::new(),
            scroll: 0,
            hide_target: None,
        }
    }

    fn has(&self, action: ContextMenuAction) -> bool {
        self.items.iter().any(|(item, _)| *item == action)
    }

    /// The action `Enter` would submit, falling back to the first item when
    /// hover cleared the highlight.
    pub fn selected_action(&self) -> ContextMenuAction {
        self.items[self.highlight.unwrap_or(0)].0
    }

    /// (action, label) pairs, so a test can assert which menu opened without
    /// rendering.
    #[cfg(test)]
    pub fn items_for_test(&self) -> &[(ContextMenuAction, String)] {
        &self.items
    }

    /// Whether `(col, row)` falls outside the last rendered area, so the mouse
    /// router can close the menu on any click that misses it.
    pub fn click_is_outside(&self, col: u16, row: u16) -> bool {
        !self.last_area.contains(Position::from((col, row)))
    }

    /// Route a left-click: `Submit` on an item row, `Continue` elsewhere on
    /// the menu (it stays open), `None` outside it so the caller can close it.
    /// The highlight moves with the click first, so a near-miss still tracks
    /// where the user pointed.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<DialogResult<ContextMenuAction>> {
        if !self.last_area.contains(Position::from((col, row))) {
            return None;
        }
        match row_to_item_idx(self.last_area, self.items.len(), self.scroll, col, row) {
            None => {
                // A border or a gap: keep the menu open to try again.
                Some(DialogResult::Continue)
            }
            Some(idx) => {
                self.highlight = Some(idx);
                Some(DialogResult::Submit(self.items[idx].0))
            }
        }
    }

    /// Move the highlight to whichever item the mouse is hovering, so the
    /// visual cue tracks the cursor the same way a desktop menu does. When
    /// the cursor is not over any item (a border row/column, or off the
    /// menu entirely) the highlight clears to `None` so the last-hovered
    /// item doesn't stay lit once the pointer leaves it. Returns true when
    /// the highlight actually changed, so the caller can skip a redraw on
    /// every pixel-level mouse twitch.
    ///
    /// This intentionally diverges from the focus-style dialogs
    /// (`ConfirmDialog` and friends), which keep their selection when the
    /// mouse drifts off so a click still lands on a sensible default. A
    /// multi-row popup menu follows desktop semantics instead: drift off
    /// and nothing is armed, so an accidental near-miss can't leave a
    /// misleading row lit for `Enter`.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let next = row_to_item_idx(self.last_area, self.items.len(), self.scroll, col, row);
        if self.highlight == next {
            return false;
        }
        self.highlight = next;
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<ContextMenuAction> {
        match key.code {
            KeyCode::Esc => DialogResult::Cancel,
            // Enter submits the highlighted item. If mouse hover cleared the
            // highlight (cursor left every item) there's nothing to submit,
            // so keep the menu open rather than firing a stale action.
            KeyCode::Enter => match self.highlight {
                Some(idx) => DialogResult::Submit(self.items[idx].0),
                None => DialogResult::Continue,
            },
            // Arrow keys always re-establish a concrete highlight, so the
            // keyboard works even after hover cleared it to `None`.
            KeyCode::Up | KeyCode::Char('k') => {
                let last = self.items.len() - 1;
                self.highlight = Some(match self.highlight {
                    None | Some(0) => last,
                    Some(idx) => idx - 1,
                });
                DialogResult::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.highlight = Some(match self.highlight {
                    None => 0,
                    Some(idx) => (idx + 1) % self.items.len(),
                });
                DialogResult::Continue
            }
            // Quick-pick hotkeys mirror the underlying actions' home-view
            // bindings (r/d for Rename/Delete; n/o/g for New / Sort /
            // Grouping). The hotkey only fires when the corresponding
            // action is actually in the current menu's item list, so the
            // session menu's `r` doesn't accidentally fire on the
            // empty-sidebar menu (which has different items).
            KeyCode::Char(c) => {
                let action = match c {
                    'r' | 'R' => Some(ContextMenuAction::Rename),
                    'd' | 'D' => Some(ContextMenuAction::Delete),
                    // `z` restores a trashed row, as it does outside the menu.
                    'z' | 'Z' => {
                        if self.has(ContextMenuAction::Restore) {
                            Some(ContextMenuAction::Restore)
                        } else {
                            Some(ContextMenuAction::ToggleArchive)
                        }
                    }
                    'h' | 'H' => Some(ContextMenuAction::ToggleSnooze),
                    'w' | 'W' => Some(ContextMenuAction::ToggleHidden),
                    'u' | 'U' => Some(ContextMenuAction::ToggleUnread),
                    // `n` opens a new session from whichever new-session entry
                    // the current menu carries: the session/group/project menu
                    // prefills from the row (NewFromSelection), the empty-sidebar
                    // menu opens a blank one (NewSession).
                    'n' | 'N' => {
                        if self.has(ContextMenuAction::NewFromSelection) {
                            Some(ContextMenuAction::NewFromSelection)
                        } else {
                            Some(ContextMenuAction::NewSession)
                        }
                    }
                    'o' | 'O' => Some(ContextMenuAction::OpenSortPicker),
                    'g' | 'G' => Some(ContextMenuAction::OpenGroupPicker),
                    'p' | 'P' => Some(ContextMenuAction::TogglePin),
                    'e' | 'E' => Some(ContextMenuAction::EmptyTrash),
                    _ => None,
                };
                match action {
                    Some(a) if self.has(a) => DialogResult::Submit(a),
                    _ => DialogResult::Continue,
                }
            }
            _ => DialogResult::Continue,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let label_width = self
            .items
            .iter()
            .map(|(_, label)| label.chars().count() as u16)
            .max()
            .unwrap_or(0);
        // Border columns (2) + horizontal Padding (2) + breathing
        // room for the selection chevron (2).
        let width = (label_width + 6).max(16);
        let height = self.items.len() as u16 + 2;

        let mut x = self.anchor.0;
        let mut y = self.anchor.1;
        if x + width > area.right() {
            x = area.right().saturating_sub(width);
        }
        if y + height > area.bottom() {
            y = area.bottom().saturating_sub(height);
        }
        x = x.max(area.x);
        y = y.max(area.y);
        let dialog_area = Rect {
            x,
            y,
            width: width.min(area.width),
            height: height.min(area.height),
        };
        self.last_area = dialog_area;

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(Style::default().fg(theme.accent));

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let visible_rows = (inner.height as usize).min(self.items.len());
        self.scroll = self
            .scroll
            .min(self.items.len().saturating_sub(visible_rows));
        if let Some(highlight) = self.highlight.filter(|_| visible_rows > 0) {
            if highlight < self.scroll {
                self.scroll = highlight;
            } else if highlight >= self.scroll + visible_rows {
                self.scroll = highlight + 1 - visible_rows;
            }
        }
        let rows: Vec<Line> = self
            .items
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(visible_rows)
            .map(|(idx, (_, label))| {
                let style = if Some(idx) == self.highlight {
                    Style::default()
                        .fg(theme.background)
                        .bg(theme.accent)
                        .bold()
                } else {
                    Style::default().fg(theme.text)
                };
                Line::from(format!(" {label} ")).style(style)
            })
            .collect();

        frame.render_widget(Paragraph::new(rows), inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialogs::test_keys::key;
    use ContextMenuAction as A;

    /// A session menu at `(0, 0)` with snooze shown, unread hidden, fork on.
    fn session() -> ContextMenuDialog {
        ContextMenuDialog::for_session((0, 0), false, Some(false), None, true, None)
    }

    /// A session menu whose `last_area` is stubbed as if render had run, so
    /// click and hover routing can be exercised without a `Frame`.
    fn rendered_session(height: u16) -> ContextMenuDialog {
        let mut menu =
            ContextMenuDialog::for_session((10, 10), false, Some(false), None, true, None);
        menu.last_area = Rect::new(10, 10, 14, height);
        menu
    }

    fn labels(menu: &ContextMenuDialog) -> Vec<String> {
        menu.items_for_test()
            .iter()
            .map(|(_, l)| l.clone())
            .collect()
    }

    #[test]
    fn long_menus_scroll_to_the_highlight_and_click_only_visible_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let links: Vec<_> = (0..8)
            .map(|i| {
                (
                    format!("Open in Plugin: item {i}"),
                    format!("https://example.test/{i}"),
                    None,
                )
            })
            .collect();
        let mut menu = ContextMenuDialog::for_session((0, 0), false, None, None, false, None)
            .with_source_links(links);
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| menu.render(frame, frame.area(), &Theme::default()))
            .unwrap();
        assert_eq!(menu.last_area.height, 8);
        // The bottom border is not an item row, even when items overflow.
        let bottom = menu.last_area.bottom() - 1;
        assert!(matches!(
            menu.handle_click(5, bottom),
            Some(DialogResult::Continue)
        ));

        // Moving to the last item scrolls it into view; clicks map to the
        // stored source URLs of the visible rows.
        menu.handle_key(key(KeyCode::Up));
        terminal
            .draw(|frame| menu.render(frame, frame.area(), &Theme::default()))
            .unwrap();
        let inner_y = menu.last_area.y + 1;
        let top = menu.handle_click(5, inner_y).unwrap();
        assert!(matches!(top, DialogResult::Submit(A::OpenSource(2))));
        assert_eq!(menu.source_url(2), Some("https://example.test/2"));
        let bottom_row = menu.last_area.bottom() - 2;
        let last = menu.handle_click(5, bottom_row).unwrap();
        assert!(matches!(last, DialogResult::Submit(A::OpenSource(7))));
        assert_eq!(menu.source_url(7), Some("https://example.test/7"));
    }

    #[test]
    fn source_link_rows_append_open_in_provider() {
        let menu = session().with_source_links([
            (
                "Open in GitHub".to_string(),
                "https://example.test/record".to_string(),
                None,
            ),
            (
                "Open ENG-1 in Linear".to_string(),
                "https://example.test/linear/1".to_string(),
                Some("linear".to_string()),
            ),
        ]);
        assert_eq!(menu.source_url(0), Some("https://example.test/record"));
        assert_eq!(
            menu.source_link(0),
            Some(("https://example.test/record", None))
        );
        assert_eq!(menu.source_url(1), Some("https://example.test/linear/1"));
        assert_eq!(
            menu.source_link(1),
            Some(("https://example.test/linear/1", Some("linear")))
        );
        assert_eq!(menu.source_url(2), None);
        let items = menu.items_for_test();
        assert_eq!(
            &items[items.len() - 2..],
            [
                (A::OpenSource(0), "Open in GitHub".to_string()),
                (A::OpenSource(1), "Open ENG-1 in Linear".to_string()),
            ]
        );
    }

    #[test]
    fn the_reach_row_leaves_the_view_switch_last() {
        let menu =
            ContextMenuDialog::for_session((0, 0), false, Some(false), None, true, Some(true))
                .with_mcp_access("sess", aoe_daemon_client::McpAccess::Inherit);
        let actions: Vec<_> = menu.items_for_test().iter().map(|(a, _)| *a).collect();
        assert_eq!(actions.last(), Some(&A::SwitchView));
        assert!(matches!(
            actions[actions.len() - 2],
            A::SetMcpAccess(aoe_daemon_client::McpAccess::Tree)
        ));
    }

    #[test]
    fn the_reach_row_names_the_level_it_steps_to() {
        use aoe_daemon_client::McpAccess;
        let reach_rows = |level| {
            let menu = session().with_mcp_access("sess", level);
            menu.items_for_test()
                .iter()
                .filter(|(action, _)| matches!(action, A::SetMcpAccess(_)))
                .map(|(action, label)| (*action, label.clone()))
                .collect::<Vec<_>>()
        };
        for (level, next, label) in [
            (
                McpAccess::Inherit,
                McpAccess::Tree,
                "AoE tools reach: set to own tree",
            ),
            (
                McpAccess::Tree,
                McpAccess::Profile,
                "AoE tools reach: set to whole profile",
            ),
            (
                McpAccess::Profile,
                McpAccess::Full,
                "AoE tools reach: set to everything",
            ),
            (
                McpAccess::Full,
                McpAccess::Inherit,
                "AoE tools reach: inherit",
            ),
        ] {
            let rows = reach_rows(level);
            assert_eq!(rows[0], (A::SetMcpAccess(next), label.to_string()));
            let direct: Vec<_> = rows[1..].iter().map(|(action, _)| *action).collect();
            let expected: Vec<_> = match level {
                McpAccess::Inherit => vec![],
                McpAccess::Tree => vec![A::SetMcpAccess(McpAccess::Inherit)],
                McpAccess::Profile => vec![
                    A::SetMcpAccess(McpAccess::Tree),
                    A::SetMcpAccess(McpAccess::Inherit),
                ],
                McpAccess::Full => vec![A::SetMcpAccess(McpAccess::Tree)],
            };
            assert_eq!(direct, expected, "{level:?} direct rows");
        }
    }

    #[test]
    fn each_menu_lists_the_rows_its_context_allows() {
        let session_rows = |snooze, unread, archived| {
            labels(&ContextMenuDialog::for_session(
                (0, 0),
                archived,
                snooze,
                unread,
                true,
                None,
            ))
        };
        let cases: &[(&str, Vec<String>, Vec<&str>)] = &[
            (
                "active session",
                session_rows(Some(false), None, false),
                vec![
                    "New Session",
                    "Rename",
                    "Archive",
                    "Snooze",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "archived flips the archive label",
                session_rows(Some(false), None, true),
                vec![
                    "New Session",
                    "Rename",
                    "Unarchive",
                    "Snooze",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "snoozed flips the snooze label",
                session_rows(Some(true), None, false),
                vec![
                    "New Session",
                    "Rename",
                    "Archive",
                    "Unsnooze",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "unread feature on, row read",
                session_rows(None, Some(false), false),
                vec![
                    "New Session",
                    "Rename",
                    "Archive",
                    "Mark unread",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "unread feature on, row unread",
                session_rows(None, Some(true), false),
                vec![
                    "New Session",
                    "Rename",
                    "Archive",
                    "Mark read",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "both optional rows hidden",
                session_rows(None, None, false),
                vec![
                    "New Session",
                    "Rename",
                    "Archive",
                    "Add project",
                    "Delete",
                    "Fork session",
                ],
            ),
            (
                "group",
                labels(&ContextMenuDialog::for_group((0, 0))),
                vec!["New Session", "Rename Group", "Delete Group"],
            ),
            (
                "unpinned project",
                labels(&ContextMenuDialog::for_project_group((0, 0), false)),
                vec!["New Session", "Pin project"],
            ),
            (
                "pinned project",
                labels(&ContextMenuDialog::for_project_group((0, 0), true)),
                vec!["New Session", "Unpin project"],
            ),
        ];
        for (name, got, want) in cases {
            let got: Vec<&str> = got.iter().map(String::as_str).collect();
            assert_eq!(got.as_slice(), want.as_slice(), "{name}");
        }

        // The group menu's actions differ from its labels; the session menu's
        // order is what the arrow-key tests below count on.
        let actions: Vec<A> = ContextMenuDialog::for_group((0, 0))
            .items_for_test()
            .iter()
            .map(|(a, _)| *a)
            .collect();
        assert_eq!(actions, vec![A::NewFromSelection, A::Rename, A::Delete]);
        let actions: Vec<A> = session().items_for_test().iter().map(|(a, _)| *a).collect();
        assert_eq!(
            actions,
            vec![
                A::NewFromSelection,
                A::Rename,
                A::ToggleArchive,
                A::ToggleSnooze,
                A::AddProject,
                A::Delete,
                A::Fork,
            ]
        );
    }

    #[test]
    fn switch_view_row_appears_only_for_a_switchable_row() {
        let rows = |switch_view| {
            labels(&ContextMenuDialog::for_session(
                (0, 0),
                false,
                None,
                None,
                false,
                switch_view,
            ))
        };
        assert!(!rows(None).iter().any(|l| l.starts_with("Switch to")));
        assert!(rows(Some(false))
            .iter()
            .any(|l| l == "Switch to structured"));
        assert!(rows(Some(true)).iter().any(|l| l == "Switch to terminal"));
    }

    #[test]
    fn arrows_walk_the_items_and_wrap() {
        // Down n times from the default lands on the nth item; 7 wraps back.
        for (downs, want) in [
            (0, A::NewFromSelection),
            (1, A::Rename),
            (3, A::ToggleSnooze),
            (5, A::Delete),
            (7, A::NewFromSelection),
        ] {
            let mut menu = session();
            for _ in 0..downs {
                assert!(matches!(
                    menu.handle_key(key(KeyCode::Down)),
                    DialogResult::Continue
                ));
            }
            assert!(
                matches!(menu.handle_key(key(KeyCode::Enter)), DialogResult::Submit(a) if a == want)
            );
        }

        // Up from the first item wraps to the last.
        let mut menu = session();
        menu.handle_key(key(KeyCode::Up));
        assert!(matches!(
            menu.handle_key(key(KeyCode::Enter)),
            DialogResult::Submit(A::Fork)
        ));

        assert!(matches!(
            session().handle_key(key(KeyCode::Esc)),
            DialogResult::Cancel
        ));
    }

    #[test]
    fn hotkeys_beat_the_cursor_and_go_inert_without_their_row() {
        // Each hotkey fires its row from a menu whose cursor sits elsewhere.
        for (ch, want) in [
            ('n', A::NewFromSelection),
            ('r', A::Rename),
            ('z', A::ToggleArchive),
            ('h', A::ToggleSnooze),
            ('d', A::Delete),
        ] {
            let mut menu = session();
            menu.handle_key(key(KeyCode::Up)); // park on the last item
            assert!(
                matches!(menu.handle_key(key(KeyCode::Char(ch))), DialogResult::Submit(a) if a == want)
            );
        }

        // `n` on the empty-sidebar menu must resolve to its blank NewSession
        // entry, never to the row-scoped NewFromSelection.
        let mut menu = ContextMenuDialog::for_empty_sidebar((0, 0));
        assert!(matches!(
            menu.handle_key(key(KeyCode::Char('n'))),
            DialogResult::Submit(A::NewSession)
        ));

        let mut menu = ContextMenuDialog::for_project_group((0, 0), false);
        assert!(matches!(
            menu.handle_key(key(KeyCode::Char('p'))),
            DialogResult::Submit(A::TogglePin)
        ));

        // A hotkey whose row the menu does not carry is inert, as is an
        // unbound key. `u` needs the unread row, `h` the snooze row, and the
        // session menu has no pin row at all.
        let mut unread_on =
            ContextMenuDialog::for_session((0, 0), false, None, Some(false), true, None);
        assert!(matches!(
            unread_on.handle_key(key(KeyCode::Char('u'))),
            DialogResult::Submit(A::ToggleUnread)
        ));
        for ch in ['u', 'h'] {
            let mut bare = ContextMenuDialog::for_session((0, 0), false, None, None, true, None);
            assert!(matches!(
                bare.handle_key(key(KeyCode::Char(ch))),
                DialogResult::Continue
            ));
        }
        for ch in ['p', 'x'] {
            assert!(matches!(
                session().handle_key(key(KeyCode::Char(ch))),
                DialogResult::Continue
            ));
        }
    }

    #[test]
    fn clicks_route_to_the_row_under_the_pointer() {
        // Items start one row inside the border, so y+1 is the first item.
        for (row, want) in [
            (11, A::NewFromSelection),
            (12, A::Rename),
            (13, A::ToggleArchive),
            (14, A::ToggleSnooze),
        ] {
            let mut menu = rendered_session(7);
            assert!(
                matches!(menu.handle_click(12, row), Some(DialogResult::Submit(a)) if a == want)
            );
        }

        // Every border stays inside the menu without dispatching a row. The
        // vertical ones share a row with an item, so column alone decides.
        let mut menu = rendered_session(4);
        for (col, row) in [(12, 10), (10, 11), (23, 11)] {
            assert!(matches!(
                menu.handle_click(col, row),
                Some(DialogResult::Continue)
            ));
        }
        assert!(menu.handle_click(40, 40).is_none());

        // Before a render captures `last_area`, every point is outside, so a
        // stray click cannot be mistaken for one inside the menu.
        assert!(
            ContextMenuDialog::for_session((10, 10), false, Some(false), None, true, None)
                .click_is_outside(10, 10)
        );
    }
}
