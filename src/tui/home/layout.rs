//! Pane sizes, collapsed sections, and the app state that persists them.

use std::collections::HashSet;

use super::*;

impl HomeView {
    pub fn shrink_list(&mut self) {
        self.list_width = self.list_width.saturating_sub(5).max(10);
        self.save_list_width();
    }

    pub fn grow_list(&mut self) {
        self.list_width = (self.list_width + 5).min(80);
        self.save_list_width();
    }

    /// Whether the preview pane owns the keyboard right now: live-send is relaying keys, a
    /// System Health takeover is showing, the suggestions list has the keys, a Session's retained transcript is being read, or
    /// the embedded structured view is interactive. `one_pane` gives this pane the whole
    /// narrow screen; the list keeps it otherwise. A Structured view Session has no
    /// live-send, so its transcript counts here only while it is interactive: the stack
    /// would hide the list, and hiding the pane instead would leave no way into it.
    pub(super) fn preview_pane_active(&self) -> bool {
        self.live_send.is_some()
            || self.system_health_open
            || self.suggestions_focused
            || self.retained_reader_focused()
            || self.structured_preview.as_ref().is_some_and(|view| {
                view.is_active() && Some(view.session_id()) == self.selected_session.as_deref()
            })
    }

    pub fn toggle_sidebar_collapsed(&mut self) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        Self::persist_app_state("sidebar collapsed", |s| {
            s.home_sidebar_collapsed = Some(collapsed)
        });
    }

    fn persist_app_state(
        what: &str,
        mutate: impl FnOnce(&mut crate::session::config::AppStateConfig),
    ) {
        if let Err(e) = update_app_state(mutate) {
            tracing::warn!(target: "tui.home", "Failed to save app state ({what}): {e}");
        }
    }

    pub(super) fn save_list_width(&self) {
        let width = self.list_width;
        Self::persist_app_state("list width", |s| s.home_list_width = Some(width));
    }

    pub(super) fn save_list_height(&self) {
        let height = self.list_height;
        Self::persist_app_state("list height", |s| s.home_list_height = height);
    }

    /// Sorted collapsed paths, pruned to `known` so the persisted set can't grow unbounded.
    fn collapsed_known_paths(
        collapsed: &HashMap<String, bool>,
        known: HashSet<String>,
    ) -> Vec<String> {
        let mut paths: Vec<String> = collapsed
            .iter()
            .filter(|(path, &c)| c && known.contains(path.as_str()))
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort();
        paths
    }

    pub(super) fn save_project_group_collapsed(&self) {
        // Across all profiles, so switching profile never prunes another profile's state. A
        // nested `repo/group` header keeps its ancestors' paths known too.
        let mut known = HashSet::new();
        for inst in self.instances.values() {
            if inst.is_archived() {
                known.insert(crate::session::archived_project_sub_path(
                    &project_group_key(inst),
                ));
                continue;
            }
            let path = project_view_path(inst);
            for (at, _) in path.match_indices('/') {
                #[allow(
                    clippy::string_slice,
                    reason = "at comes from this path's match_indices"
                )]
                known.insert(path[..at].to_string());
            }
            known.insert(path);
        }
        // Pinned registered projects surface as empty headers keyed by repo label.
        known.extend(
            self.registered_projects
                .iter()
                .filter(|p| p.pinned)
                .map(|p| crate::session::projects::repo_label(&p.path)),
        );
        let collapsed = Self::collapsed_known_paths(&self.project_group_collapsed, known);
        Self::persist_app_state("project group collapsed", |s| {
            s.project_group_collapsed = collapsed
        });
    }

    pub fn toggle_preview_info(&mut self) {
        self.show_preview_info = !self.show_preview_info;
        let show = self.show_preview_info;
        Self::persist_app_state("preview info", |s| s.show_preview_info = Some(show));
    }

    pub fn toggle_split_terminal(&mut self) {
        self.split_terminal = !self.split_terminal;
        let split = self.split_terminal;
        Self::persist_app_state("split terminal", |s| s.home_split_terminal = Some(split));
    }

    /// Forget one pane's passive-resize bookkeeping so the next render
    /// re-asserts its preview geometry. Call whenever the window's real
    /// size changes out from under the preview (attach, live mode enter/exit).
    /// `key` is a session's ID, or the tmux name of a plugin page's view.
    pub(in crate::tui) fn clear_preview_pane_sync(&mut self, key: &str) {
        self.passive_pane_synced.remove(key);
        self.passive_pane_declined.remove(key);
        self.passive_pane_queued.remove(key);
    }

    /// Expand the Archived section if collapsed, for group archives where
    /// every row the user was looking at sinks at once.
    pub(in crate::tui) fn reveal_archived_section(&mut self) {
        if !self.archived_section_collapsed {
            return;
        }
        self.archived_section_collapsed = false;
        Self::persist_app_state("archived section", |s| {
            s.archived_section_collapsed = Some(false)
        });
    }

    pub(super) fn reveal_hidden_section(&mut self) {
        if !self.hidden_section_collapsed {
            return;
        }
        self.hidden_section_collapsed = false;
        Self::persist_app_state("hidden section", |s| {
            s.hidden_section_collapsed = Some(false)
        });
    }

    pub fn toggle_trashed_section(&mut self) {
        self.trashed_section_collapsed = !self.trashed_section_collapsed;
        self.rebuild_and_clamp_cursor();
    }

    pub fn toggle_hidden_section(&mut self) {
        if self.needs_you_only {
            self.flash_status("Needs you keeps the Hidden section open");
            return;
        }
        self.hidden_section_collapsed = !self.hidden_section_collapsed;
        let collapsed = self.hidden_section_collapsed;
        Self::persist_app_state("hidden section", |s| {
            s.hidden_section_collapsed = Some(collapsed)
        });
        self.rebuild_and_clamp_cursor();
    }

    pub fn toggle_archived_section(&mut self) {
        self.archived_section_collapsed = !self.archived_section_collapsed;
        let collapsed = self.archived_section_collapsed;
        Self::persist_app_state("archived section", |s| {
            s.archived_section_collapsed = Some(collapsed)
        });
        self.rebuild_and_clamp_cursor();
    }

    fn rebuild_and_clamp_cursor(&mut self) {
        self.rebuild_flat_items();
        if !self.flat_items.is_empty() && self.cursor >= self.flat_items.len() {
            self.cursor = self.flat_items.len() - 1;
        }
        self.update_selected();
    }
}
