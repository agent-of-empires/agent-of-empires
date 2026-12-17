//! Home's Suggested row and the suggestions list it shows in the preview pane.

use ratatui::layout::Rect;
use ratatui::Frame;

use super::*;
use crate::tui::dialogs::{PaletteAction, PaletteCommand, PaletteGroup};
use crate::tui::styles::Theme;
use crate::tui::suggestions::SuggestionsView;

/// An associated record link shown in a Session's row menu and command palette.
pub(super) struct SessionSourceLink {
    pub provider: String,
    /// The record's own label from a plugin status item, empty for a suggestion source.
    pub label: String,
    /// The plugin that published a row status link, `None` for a suggestion source.
    pub plugin_id: Option<String>,
    /// The snapshot revision of a plugin row status link.
    pub revision: Option<u64>,
    pub url: String,
}

impl SessionSourceLink {
    pub(super) fn menu_label(&self) -> String {
        if self.label.is_empty() || self.label == self.url {
            format!("Open in {}", self.provider)
        } else {
            format!("Open in {}: {}", self.provider, self.label)
        }
    }
}

impl HomeView {
    /// Appends the Suggested row when the daemon's "Show in the sidebar" pref
    /// is on. Absent with nothing to list, unless a provider failed, so its
    /// error is not hidden with the row.
    pub(super) fn append_suggested(&self, items: &mut Vec<Item>) {
        let feed = &self.suggestions_feed;
        let total = feed.keys().len();
        let failed = feed.has_provider_failure();
        if feed.shown_on_home() && (total > 0 || failed) {
            items.push(Item::Suggested { total, failed });
        }
    }

    pub(super) fn on_suggested_row(&self) -> bool {
        matches!(
            self.flat_items.get(self.cursor),
            Some(Item::Suggested { .. })
        )
    }

    pub(super) fn suggested_row(&self) -> Option<usize> {
        self.flat_items
            .iter()
            .position(|item| matches!(item, Item::Suggested { .. }))
    }

    /// The suggestions list lost the keys, so a half-done permanent dismissal ends.
    pub(super) fn unfocus_suggestions(&mut self) {
        self.suggestions_focused = false;
        if let Some(view) = &mut self.suggestions_view {
            view.clear_forever_pending();
        }
    }

    /// Creates the list the preview pane shows, keeping one that exists so its
    /// selection survives the cursor leaving the row.
    pub(super) fn ensure_suggestions_view(&mut self) {
        if self.suggestions_view.is_none() {
            let mut view = SuggestionsView::new(&self.suggestions_feed);
            view.pretrusted = self.suggestions_feed.daemon_pre_trust().unwrap_or(false);
            self.suggestions_view = Some(view);
        }
        if let Some(view) = &mut self.suggestions_view {
            view.strict = self.strict_hotkeys;
        }
    }

    /// Enter, Tab or Right on the Suggested row moves the keys into its pane.
    /// False when the cursor is elsewhere.
    pub(super) fn focus_suggestions_pane(&mut self) -> bool {
        if !self.on_suggested_row() {
            return false;
        }
        self.focus_suggestions();
        true
    }

    /// Shows the suggestions list in the preview pane with the keys in it,
    /// with the cursor on the Suggested row when the sidebar lists it.
    pub(super) fn focus_suggestions(&mut self) {
        if let Some(state) = self.live_send.clone() {
            self.exit_live_send_and_restore_sizing(&state);
        }
        if let Some(row) = self.suggested_row() {
            self.cursor = row;
            self.update_selected();
        }
        self.ensure_suggestions_view();
        self.system_health_open = false;
        // A Trash transcript reader would otherwise take the keys first.
        self.retained_focus = None;
        if !self.suggestions_focused {
            crate::tui::telemetry::report_feature_use(
                crate::telemetry::feature_use::FeatureUse::SuggestFromTui,
            );
        }
        self.suggestions_focused = true;
    }

    /// A click on the suggestions pane moves the keys into it; true when it
    /// was on the pane.
    pub fn handle_suggestions_pane_click(&mut self, col: u16, row: u16) -> bool {
        if self.has_non_live_send_overlay()
            || !self.suggestions_pane_shown()
            || !self.hit_preview(col, row)
        {
            return false;
        }
        self.focus_suggestions();
        true
    }

    /// The suggestions pane has the keys, so app-level keys such as `q` reach it.
    pub(in crate::tui) fn suggestions_pane_focused(&self) -> bool {
        self.suggestions_focused
    }

    /// The preview pane shows the suggestions list.
    pub(super) fn suggestions_pane_shown(&self) -> bool {
        self.suggestions_view.is_some() && (self.suggestions_focused || self.on_suggested_row())
    }

    /// Selects the Session a suggestion was started as, expanding the Archived
    /// or Trash section and the repository subgroup it sits in. The reason
    /// when it cannot be shown (including another profile's).
    pub(super) fn try_open_linked_session(&mut self, id: &str) -> Result<(), String> {
        let Some(row) = self.session_feed.applied_session(id) else {
            return Err("That session no longer exists".into());
        };
        let (profile, trashed, archived) = (
            row.profile.clone(),
            row.trashed_at.is_some(),
            row.archived_at.is_some(),
        );
        if self.active_profile.as_deref().is_some_and(|p| p != profile) {
            return Err(format!(
                "That session is in profile {profile}. Switch to it to open it"
            ));
        }
        let sections = (
            self.trashed_section_collapsed,
            self.archived_section_collapsed,
        );
        let subgroups = self.project_group_collapsed.clone();
        if trashed {
            self.trashed_section_collapsed = false;
        } else if archived {
            self.archived_section_collapsed = false;
            self.expand_archived_subgroup(id);
        }
        self.rebuild_flat_items();
        self.jump_to_session_id(id);
        if self.selected_session.as_deref() == Some(id) {
            return Ok(());
        }
        (
            self.trashed_section_collapsed,
            self.archived_section_collapsed,
        ) = sections;
        self.project_group_collapsed = subgroups;
        self.rebuild_flat_items();
        Err("That session could not be shown".into())
    }

    /// Expands the archived Repository subgroup holding session `id`.
    fn expand_archived_subgroup(&mut self, id: &str) {
        let Some(inst) = self.get_instance(id) else {
            return;
        };
        if self.group_by == GroupByMode::Project {
            let path = crate::session::archived_project_sub_path(&super::project_group_key(inst));
            self.project_group_collapsed.insert(path, false);
        }
    }

    /// Associated record links for `inst`: its suggestion source first, then
    /// links carried by its row-badge and row-column plugin status entries.
    pub(super) fn session_source_links(&self, inst: &Instance) -> Vec<SessionSourceLink> {
        let mut links = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(origin) = inst.suggestion.as_ref() {
            if let Some(url) = origin
                .source_url
                .as_deref()
                .filter(|url| crate::util::is_http_url(url))
            {
                seen.insert(url.to_owned());
                links.push(SessionSourceLink {
                    provider: self.suggestions_feed.provider_label(&origin.provider_id),
                    label: String::new(),
                    plugin_id: None,
                    revision: None,
                    url: url.to_owned(),
                });
            }
        }
        let registry = crate::plugin::registry();
        let can_open = |plugin_id: &str| {
            registry.get(plugin_id).is_some_and(|plugin| {
                plugin.active()
                    && plugin
                        .manifest
                        .capabilities
                        .iter()
                        .any(|capability| capability.as_str() == "browser_open")
            })
        };
        for link in
            crate::tui::plugin_ui::session_row_links(&self.plugin_ui.snapshot, &inst.id, can_open)
        {
            if !seen.insert(link.url.clone()) {
                continue;
            }
            links.push(SessionSourceLink {
                provider: self.plugin_source_label(&link.plugin_id),
                label: crate::tui::suggestions::plain_line(&link.label),
                plugin_id: Some(link.plugin_id),
                revision: Some(link.revision),
                url: link.url,
            });
        }
        links
    }

    /// Whether `url` is still an associated-record link of the selected
    /// Session, published by `plugin_id` when that names a plugin.
    /// The snapshot `revision` is intentionally not checked: every plugin
    /// republish bumps it, so a valid link must not be refused just because
    /// the menu was open while the publisher refreshed.
    pub(super) fn source_link_is_current(
        &self,
        url: &str,
        plugin_id: Option<&str>,
        _revision: Option<u64>,
    ) -> bool {
        let Some(id) = self.selected_session.as_deref() else {
            return false;
        };
        let Some(inst) = self.get_instance(id) else {
            return false;
        };
        self.session_source_links(inst)
            .iter()
            .any(|link| link.url == url && link.plugin_id.as_deref() == plugin_id)
    }

    /// Display name for a plugin's row status links, sanitized for one line.
    fn plugin_source_label(&self, plugin_id: &str) -> String {
        let fallback = crate::tui::suggestions::plain_line(plugin_id);
        let known = self.suggestions_feed.provider_label(plugin_id);
        if known != fallback {
            return known;
        }
        crate::plugin::suggestions::provider_name(plugin_id)
            .map(|name| crate::tui::suggestions::plain_line(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback)
    }

    /// \"Open in <provider>\" palette commands for the selected Session's
    /// associated records.
    pub(super) fn selected_session_source_commands(&self) -> Vec<PaletteCommand> {
        let Some(id) = self.selected_session.as_deref() else {
            return Vec::new();
        };
        let Some(inst) = self.get_instance(id) else {
            return Vec::new();
        };
        self.session_source_links(inst)
            .into_iter()
            .map(|link| {
                let detail = if link.label.is_empty() || link.label == link.url {
                    inst.title.as_str()
                } else {
                    link.label.as_str()
                };
                let payload = match link.plugin_id {
                    Some(plugin_id) => PaletteAction::OpenPluginLink {
                        plugin_id,
                        url: link.url,
                        revision: link.revision.unwrap_or(0),
                    },
                    None => PaletteAction::OpenLink(link.url),
                };
                PaletteCommand {
                    id: "open-session-source",
                    title: format!("Open in {}: {}", link.provider, detail),
                    group: PaletteGroup::Actions,
                    keywords: vec!["open", "link", "source", "record", "browser", "session"],
                    hotkey: String::new(),
                    payload,
                }
            })
            .collect()
    }

    /// \"Open in <provider>\" for a suggestion, when its `source_url` is openable.
    pub(super) fn open_source_command(&self, key: &(String, String)) -> Option<PaletteCommand> {
        let (provider, url) = self.suggestions_feed.source_link(key)?;
        Some(PaletteCommand {
            id: "open-suggestion-source",
            title: format!("Open in {provider}"),
            group: PaletteGroup::Actions,
            keywords: vec!["open", "link", "source", "browser"],
            hotkey: String::new(),
            payload: PaletteAction::OpenLink(url?),
        })
    }

    /// Paints the suggestions list into the preview pane. False when the pane
    /// shows something else.
    pub(super) fn render_suggestions_pane(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
    ) -> bool {
        if !self.suggestions_pane_shown() {
            return false;
        }
        let Some(view) = &self.suggestions_view else {
            return false;
        };
        let activate_key = match super::bindings::label(
            super::bindings::ActionId::Activate,
            self.strict_hotkeys,
        ) {
            label if label == "Enter" => "↵".to_string(),
            label => label,
        };
        view.render(
            frame,
            area,
            theme,
            &self.suggestions_feed,
            self.session_feed.mutation_block(),
            (!self.suggestions_focused).then_some(activate_key.as_str()),
        );
        self.preview_outer_area = area;
        self.preview_area = area;
        self.preview_pane_area = area;
        self.preview_visible_rows = area.height as usize;
        self.sync_preview_capture_worker(None);
        true
    }
}
