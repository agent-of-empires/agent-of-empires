//! Moving and revealing the cursor.

use super::*;

impl HomeView {
    pub(super) fn session_row(&self, session_id: &str) -> Option<usize> {
        self.flat_items
            .iter()
            .position(|item| matches!(item, Item::Session { id, .. } if id == session_id))
    }

    /// Select `session_id`'s row, or its group header while the `y` filter hides it, so the
    /// selection never names a session the list does not show.
    pub fn select_session_by_id(&mut self, session_id: &str) {
        if let Some(idx) = self
            .session_row(session_id)
            .or_else(|| self.header_row_for_hidden_session(session_id))
        {
            self.cursor = idx;
            self.update_selected();
        }
    }

    /// Rebuild `flat_items` and move the cursor back onto the selected session or group.
    pub(super) fn rebuild_flat_items_keeping_cursor(&mut self) {
        let left = self.flat_items.get(self.cursor).cloned();
        let page_in_use = self.live_send.is_some() || self.pending_plugin_page.is_some();
        let starting = !page_in_use
            && (self.flat_items.iter()).all(|row| matches!(row, Item::PluginPage { .. }));
        self.rebuild_flat_items();
        if self.flat_items.is_empty() {
            self.cursor = 0;
            self.selected_session = None;
            self.selected_group = None;
            self.selected_group_profile = None;
            self.needs_you_kept = None;
            self.sessions_filter_kept = None;
            if left.is_some() {
                // Only a row's menu goes; the empty list has one of its own.
                self.context_menu = None;
            }
            return;
        }
        let restored = match (&self.selected_session, &self.selected_group) {
            (Some(sid), _) => self.session_row(sid),
            (None, Some(gpath)) => {
                // Two profiles can hold the same group path in the all-profiles list, and
                // landing on the wrong one leaves `selected_group_profile` pointing at the
                // other profile, which the next action would act on.
                let selected_profile = self.selected_group_profile.clone();
                self.flat_items
                    .iter()
                    .position(|item| {
                        matches!(item, Item::Group { path, profile, .. }
                            if path == gpath && *profile == selected_profile)
                    })
                    .or_else(|| {
                        self.flat_items.iter().position(
                            |item| matches!(item, Item::Group { path, .. } if path == gpath),
                        )
                    })
            }
            // A row that is neither, such as Suggested; once it is gone the cursor stays on the
            // index, which now holds its neighbour.
            (None, None) => {
                // The first sessions to arrive take the cursor from an unused plugin row above them.
                let first = self
                    .flat_items
                    .iter()
                    .position(|item| starting && !matches!(item, Item::PluginPage { .. }));
                let left = left.as_ref();
                first.or_else(|| {
                    self.flat_items.iter().position(|item| {
                        left.is_some_and(|left| super::input::same_row(item, left))
                    })
                })
            }
        };
        let hidden_header = restored
            .is_none()
            .then(|| self.selected_session.clone())
            .flatten()
            .and_then(|sid| self.header_row_for_hidden_session(&sid));
        if let Some(header) = hidden_header {
            self.cursor = header;
            self.update_selected();
            self.context_menu = None;
            return;
        }
        match restored {
            Some(idx) => self.cursor = idx,
            None if self.cursor >= self.flat_items.len() && !self.flat_items.is_empty() => {
                self.cursor = self.flat_items.len() - 1;
            }
            None => {}
        }
        let left = left.filter(|left| matches!(left, Item::PluginPage { .. }));
        if left.is_some_and(|left| !super::input::same_row(&self.flat_items[self.cursor], &left)) {
            // The page's menu would act on this other row.
            self.context_menu = None;
        }
    }

    /// Reveal the original session through profile-qualified canonical expansion.
    pub fn select_and_reveal_session(&mut self, session_id: &str) {
        if let Err(error) = self.reveal_session(session_id, false) {
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Session Not Revealed",
                &error.to_string(),
            ));
        }
    }

    pub(super) fn reveal_session(&mut self, id: &str, attach: bool) -> anyhow::Result<bool> {
        let row = self
            .session_feed
            .applied_session(id)
            .ok_or_else(|| anyhow::anyhow!("The original session is unavailable"))?;
        let intent = NamespaceIntent::Reveal {
            epoch: self
                .session_feed
                .applied_epoch()
                .unwrap_or_default()
                .to_owned(),
            profile: row.profile.clone(),
            id: row.id.clone(),
            generation: row.lifecycle_generation,
            created_at: row.created_at.clone(),
            group: row.group_path.clone(),
            attach,
        };
        self.continue_reveal(intent)
    }

    pub(super) fn continue_reveal(&mut self, intent: NamespaceIntent) -> anyhow::Result<bool> {
        let NamespaceIntent::Reveal {
            epoch,
            profile,
            id,
            generation,
            created_at,
            group,
            attach,
        } = &intent
        else {
            anyhow::bail!("No reveal is owed");
        };
        let valid = self.session_feed.applied_epoch() == Some(epoch.as_str())
            && self.session_feed.applied_session(id).is_some_and(|row| {
                row.profile == *profile
                    && row.lifecycle_generation == *generation
                    && row.created_at == *created_at
                    && row.group_path == *group
                    && row.trashed_at.is_none()
                    && row.archived_at.is_none()
            });
        if !valid {
            self.pending_created_attach = None;
            anyhow::bail!("The original session identity or runtime epoch changed; reveal and attachment cancelled");
        }
        let Some(instance) = self.get_instance(id) else {
            anyhow::bail!("Native metadata is not yet available for the original session");
        };
        match self.group_by {
            GroupByMode::Project => {
                // Expand the repository header and every Group nested under it.
                let path = project_view_path(instance);
                for (at, _) in path.match_indices('/') {
                    self.project_group_collapsed
                        .insert(path[..at].to_string(), false);
                }
                self.project_group_collapsed.insert(path, false);
                self.save_project_group_collapsed();
            }
            GroupByMode::Group => {
                let path = self.session_feed.applied_snapshot().and_then(|snapshot| {
                    snapshot
                        .contents
                        .profiles
                        .iter()
                        .find(|candidate| candidate.name == *profile)
                        .and_then(|owner| {
                            owner
                                .groups
                                .iter()
                                .filter(|candidate| {
                                    candidate.collapsed
                                        && (candidate.path == *group
                                            || group
                                                .strip_prefix(candidate.path.as_str())
                                                .is_some_and(|tail| tail.starts_with('/')))
                                })
                                .min_by_key(|candidate| candidate.path.len())
                                .map(|candidate| candidate.path.clone())
                        })
                });
                if let Some(path) = path {
                    let location = crate::daemon::GroupLocation {
                        profile: profile.clone(),
                        path,
                    };
                    self.set_group_collapsed(location, false, intent)?;
                    return Ok(false);
                }
            }
        }
        if self
            .get_instance(id)
            .is_some_and(|inst| self.in_hidden_section(inst))
        {
            self.reveal_hidden_section();
        }
        // A session asked for by name must show, so the needs-you filter and the Filter
        // dialog's picks step aside.
        let hidden_by_needs_you = self.needs_you_only
            && self
                .get_instance(id)
                .is_some_and(|inst| !self.listed_by_needs_you(inst));
        let hidden_by_sessions_filter = self.sessions_filter.is_active()
            && self
                .get_instance(id)
                .is_some_and(|inst| !self.sessions_filter.keeps(inst));
        if hidden_by_needs_you {
            self.needs_you_only = false;
        }
        if hidden_by_sessions_filter {
            self.sessions_filter.clear();
            self.sessions_filter_kept = None;
            self.session_filter_dialog = None;
        }
        if hidden_by_needs_you || hidden_by_sessions_filter {
            self.flash_status("Showing every session");
        }
        self.rebuild_flat_items();
        let position = self
            .session_row(id)
            .ok_or_else(|| anyhow::anyhow!("The original session is not visible in this view"))?;
        self.cursor = position;
        self.update_selected();
        // A successful explicit reveal selects its own row. Do not reopen an
        // unrelated send on top of it: pane preparation requires its owner to
        // be selected. The existing per-target draft remains available there.
        if self
            .refused_send
            .as_ref()
            .is_some_and(|(owner, ..)| owner != id)
        {
            self.keep_refused_send_as_draft();
        }
        self.preview_scroll_offset = 0;
        self.manual_unread_hold = None;
        if *attach {
            self.pending_created_attach = Some((
                epoch.clone(),
                profile.clone(),
                id.clone(),
                *generation,
                created_at.clone(),
            ));
        }
        Ok(true)
    }

    pub(in crate::tui) fn take_created_attach(&mut self) -> Option<String> {
        let (epoch, profile, id, generation, created_at) = self.pending_created_attach.as_ref()?;
        let identity_matches = self.session_feed.applied_epoch() == Some(epoch.as_str())
            && self.session_feed.applied_session(id).is_some_and(|row| {
                row.profile == *profile
                    && row.lifecycle_generation == *generation
                    && row.created_at == *created_at
                    && row.trashed_at.is_none()
                    && row.archived_at.is_none()
            });
        if !self.session_feed.mutations_available() || !identity_matches {
            self.pending_created_attach = None;
            return None;
        }
        if !self.session_feed.current_snapshot_applied() {
            return None;
        }
        self.pending_created_attach
            .take()
            .map(|(_, _, id, _, _)| id)
    }

    pub(super) fn offer_retained_reveal(&mut self) {
        if self.retained_reveal.is_none() {
            self.retained_reveal_dialog_pending = false;
            return;
        }
        if self.defer_runtime_dialogs
            || !self.runtime_dialog_surface_available()
            || self.runtime_dialog_input_blocked()
            || self.has_non_live_send_overlay()
        {
            self.retained_reveal_dialog_pending = true;
            return;
        }
        self.retained_reveal_dialog_pending = false;
        self.confirm_dialog = Some(ConfirmDialog::new(
            "Reveal Not Changed", "The original reveal is retained. Retry only after reviewing the current canonical state. A changed epoch or target cancels attachment.",
            "resume_reveal",
        ).buttons("Retry", "Keep Draft"));
    }
}
