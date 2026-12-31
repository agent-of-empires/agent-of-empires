//! The rows on screen: reading instances and flattening them into the
//! tree, project, and org groupings.

use super::plugin_pages::PageKey;
use super::*;
use std::collections::HashSet;

/// Whether the `y` filter counts `inst` among the stopped rows to hide. Snoozed Sessions join
/// them when `hide_snoozed` is on; archived and trashed rows keep their own sections.
fn stopped_row_hidden_in_groups(inst: &Instance, hide_snoozed: bool) -> bool {
    inst.status == crate::session::Status::Stopped || (hide_snoozed && inst.is_snoozed())
}

/// Project-mode group key, including the distinct scratch sentinel.
pub(super) fn project_group_key(inst: &Instance) -> String {
    if inst.scratch {
        return crate::session::SCRATCH_GROUP_PATH.to_string();
    }

    crate::session::projects::repo_label(inst.repo_path())
}

/// Repository-mode tree path: the repository header, then the session's own Group nested
/// inside it. Repository labels are basenames, so the first segment is always the repository.
/// A Group named after its repository would repeat the header, so its rows sit under the header.
pub(super) fn project_view_path(inst: &Instance) -> String {
    let key = project_group_key(inst);
    if inst.scratch || inst.group_path.is_empty() || inst.group_path == key {
        key
    } else {
        format!("{key}/{}", inst.group_path)
    }
}

/// Split a Repository-mode header path into its repository label and nested Group path.
pub(super) fn split_project_view_path(path: &str) -> (&str, Option<&str>) {
    match path.split_once('/') {
        Some((repo, group)) => (repo, Some(group)),
        None => (path, None),
    }
}

/// Whether `path` is the header a Group named after its repository would draw inside it. Its
/// own rows sit under the repository header, so only a descendant Group recreates it.
fn repeats_its_repository(path: &str) -> bool {
    matches!(split_project_view_path(path), (label, Some(group)) if group == label)
}

/// Drops each header `repeats_its_repository` names and lifts its subtree one level, labelling
/// the lifted Groups by their full path so `api/sub` stays apart from a `sub` Group. Paths are
/// kept, so collapse and ordering still address the original Groups.
fn hide_repeated_repository_headers(items: Vec<Item>) -> Vec<Item> {
    let mut hidden: Option<(String, usize)> = None;
    let mut out = Vec::with_capacity(items.len());
    for mut item in items {
        if hidden.as_ref().is_some_and(|(_, at)| item.depth() <= *at) {
            hidden = None;
        }
        if let Item::Group { path, depth, .. } = &item {
            if hidden.is_none() && repeats_its_repository(path) {
                hidden = Some((split_project_view_path(path).0.to_string(), *depth));
                continue;
            }
        }
        if let Some((label, at)) = &hidden {
            match &mut item {
                Item::Group { name, depth, .. } => {
                    if *depth == at + 1 {
                        *name = format!("{label}/{name}");
                    }
                    *depth -= 1;
                }
                Item::Session { depth, .. } => *depth -= 1,
                Item::Suggested { .. } | Item::PluginPage { .. } => {}
            }
        }
        out.push(item);
    }
    out
}

/// Orders each repository header's own rows as the web does: ungrouped sessions, then those
/// of the Group named after the repository, each bucket keeping its sort.
fn ungrouped_rows_first(items: &mut [Item], in_repository_group: impl Fn(&str) -> bool) {
    let mut at = 0;
    while at < items.len() {
        let start = at + 1;
        let mut end = start;
        if matches!(items[at], Item::Group { depth: 0, .. }) {
            while matches!(items.get(end), Some(Item::Session { depth: 1, .. })) {
                end += 1;
            }
            items[start..end].sort_by_key(|item| match item {
                Item::Session { id, .. } => in_repository_group(id),
                _ => false,
            });
        }
        at = end.max(start);
    }
}

/// Header path to profile to the number of its sessions that need you.
#[derive(Default)]
pub(super) struct NeedsYouCounts(HashMap<String, HashMap<String, usize>>);

impl NeedsYouCounts {
    /// Under Groups a profile's header counts only its own profile's sessions.
    pub(super) fn under(&self, path: &str, profile: Option<&str>, group_by: GroupByMode) -> usize {
        let Some(by_profile) = self.0.get(path) else {
            return 0;
        };
        match (group_by, profile) {
            (GroupByMode::Group, Some(profile)) => by_profile.get(profile).copied().unwrap_or(0),
            _ => by_profile.values().sum(),
        }
    }
}

/// Orders Group paths as the Custom tree does: a Group before its descendants, siblings in
/// `order`, and siblings it lacks after the listed ones, by name. The web's `groupPathComparator`.
pub(super) fn compare_group_paths(order: &[String], a: &str, b: &str) -> std::cmp::Ordering {
    let rank = |path: &str| order.iter().position(|p| p == path).unwrap_or(usize::MAX);
    let left: Vec<&str> = a.split('/').collect();
    let right: Vec<&str> = b.split('/').collect();
    for i in 0..left.len().min(right.len()) {
        if left[i] == right[i] {
            continue;
        }
        return rank(&left[..=i].join("/"))
            .cmp(&rank(&right[..=i].join("/")))
            .then_with(|| left[i].to_lowercase().cmp(&right[i].to_lowercase()))
            .then_with(|| left[i].cmp(right[i]));
    }
    left.len().cmp(&right.len())
}

impl HomeView {
    /// The Group order behind headers that may merge profiles: the shown profile's
    /// `groups.json` order, or every profile's by profile name, each path where first seen.
    fn merged_group_order(&self) -> Vec<String> {
        let mut names: Vec<&String> = self
            .group_trees
            .keys()
            .filter(|name| self.active_profile.as_ref().is_none_or(|p| p == *name))
            .collect();
        names.sort();
        let mut order: Vec<String> = Vec::new();
        for group in names
            .into_iter()
            .flat_map(|n| self.group_trees[n].get_all_groups())
        {
            if !order.contains(&group.path) {
                order.push(group.path);
            }
        }
        order
    }

    pub fn instances(&self) -> impl ExactSizeIterator<Item = &Instance> + '_ {
        self.instances.values()
    }

    pub(in crate::tui) fn has_instances(&self) -> bool {
        !self.instances.is_empty()
    }

    pub fn get_instance(&self, id: &str) -> Option<&Instance> {
        self.instances.get(id)
    }

    /// Title of the currently selected session row, if the cursor is on one.
    pub(in crate::tui) fn selected_session_title(&self) -> Option<&str> {
        let id = self.selected_session.as_deref()?;
        Some(self.get_instance(id)?.title.as_str())
    }

    /// Materialize `self.instances` into a `Vec` for callsites that hand off
    /// a `&[Instance]` slice to a downstream API. Single seam so the day
    /// `HomeView` grows a cache, only this helper needs to change.
    pub(in crate::tui) fn cloned_instances(&self) -> Vec<Instance> {
        self.instances.values().cloned().collect()
    }

    pub(in crate::tui) fn cloned_instances_for_profile(&self, profile: &str) -> Vec<Instance> {
        self.instances
            .values()
            .filter(|i| i.source_profile == profile)
            .cloned()
            .collect()
    }

    /// Build the id-keyed `IndexMap` from a `Vec<Instance>` (the storage-load
    /// shape). Duplicate ids across profiles are ambiguous after an interrupted
    /// profile move: selecting either row by iteration order can route lifecycle
    /// work to the wrong profile. Exclude every copy and fail closed; the
    /// reload path runs `reconcile_profile_duplicates` first, so only
    /// legacy duplicates without journal evidence ever reach this state.
    pub(super) fn build_instances_map(
        all_instances: Vec<Instance>,
    ) -> indexmap::IndexMap<String, Instance> {
        let mut map: indexmap::IndexMap<String, Instance> =
            indexmap::IndexMap::with_capacity(all_instances.len());
        let mut duplicate_ids = HashSet::new();
        for inst in all_instances {
            if duplicate_ids.contains(&inst.id) {
                continue;
            }
            if let Some(previous) = map.shift_remove(&inst.id) {
                duplicate_ids.insert(inst.id.clone());
                tracing::error!(
                    target: "tui.home",
                    id = %inst.id,
                    first_profile = %previous.source_profile,
                    second_profile = %inst.source_profile,
                    "duplicate session id across profiles; excluding every copy until durable reconciliation"
                );
            } else {
                map.insert(inst.id.clone(), inst);
            }
        }
        map
    }

    /// `cloned_instances_for_profile` on `self.active_profile` when set,
    /// else the unfiltered `cloned_instances`. The scope every UI-facing
    /// build path (flat items, project view) shares.
    pub(in crate::tui) fn cloned_instances_in_active_view(&self) -> Vec<Instance> {
        match &self.active_profile {
            Some(profile) => self.cloned_instances_for_profile(profile),
            None => self.cloned_instances(),
        }
    }

    #[cfg(test)]
    #[track_caller]
    pub(in crate::tui) fn instance_at(&self, idx: usize) -> &Instance {
        self.instances
            .get_index(idx)
            .map(|(_, v)| v)
            .unwrap_or_else(|| {
                panic!(
                    "instance_at: idx {idx} out of bounds (len={})",
                    self.instances.len()
                )
            })
    }

    /// Returns true if any session has an animated status (Running, Waiting, Starting,
    /// Creating), which means the TUI needs periodic redraws for spinner animation.
    pub fn has_animated_sessions(&self) -> bool {
        use crate::session::Status;
        self.instances.values().any(|inst| {
            matches!(
                inst.status,
                Status::Running | Status::Waiting | Status::Starting | Status::Creating
            )
        })
    }

    /// Whether any interactive background action, reload kick, dialog poll,
    /// background diff scan, or hover dwell timer needs the fast tick
    /// (excluding periodic timers such as unread dwell or status flash).
    pub(in crate::tui) fn has_pending_async_work(&self) -> bool {
        self.pending_native_attachment.is_some()
            || self.hover_preview.has_pending_due()
            || self.diff_view.as_ref().is_some_and(|d| d.scan.is_some())
            || self.pending_plugin_page.is_some()
            || self.pending_extension_offer.is_some()
            || self.pending_extension_decision.is_some()
            || self.pending_creation.is_some()
            || self.pending_created_attach.is_some()
            || !self.restart_in_flight.is_empty()
            || self.pending_dashboard_launch.is_some()
            || self.pending_dashboard_stop.is_some()
            || self.pending_legacy_tool_preparation.is_some()
            || self.structured_preview_pending
            || self.sandbox_login_poller.is_some()
            || self.sandbox_login_retiring.iter().any(|r| !r.is_done())
            || self
                .plugin_manager_dialog
                .as_ref()
                .is_some_and(crate::tui::dialogs::PluginManagerDialog::has_pending)
            || self
                .skills_manager_dialog
                .as_ref()
                .is_some_and(crate::tui::dialogs::SkillsManagerDialog::has_pending)
            || self
                .mcp_login_dialog
                .as_ref()
                .is_some_and(crate::tui::dialogs::McpLoginDialog::has_pending)
            || self.structured_approval_poller.has_pending()
            || self.suggestions_feed.has_pending()
            || self.session_feed.any_pending()
            || self.retained_preview.as_ref().is_some_and(
                crate::tui::structured_view::embedded::RetainedView::has_in_flight_load,
            )
            || self
                .config_watch
                .dirty
                .load(std::sync::atomic::Ordering::Relaxed)
            || self
                .config_watch
                .link_policy_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Index of the first `flat_items` row that belongs to the pinned bottom
    /// shelf (the Suggested row, the synthetic Archived / Trash sections and the home
    /// terminal), or `None` when none is present. The shelf is always a contiguous suffix:
    /// `build_flat_items` appends them last, in that order, so the first such row
    /// marks where the workspace list ends. The renderer splits the sidebar here
    /// and hit-testing maps clicks in the shelf region back to this suffix.
    pub(in crate::tui) fn shelf_start(&self) -> Option<usize> {
        self.flat_items.iter().position(|it| match it {
            Item::Group { path, .. } => {
                crate::session::is_hidden_section_path(path)
                    || crate::session::is_within_archived_section(path)
                    || crate::session::is_within_trash_section(path)
            }
            Item::Suggested { .. } => true,
            Item::PluginPage { page, .. } => page.is_home_terminal(),
            Item::Session { .. } => false,
        })
    }

    /// Whether the Hidden section lists `inst`: live, and hidden by its own mark or by a
    /// hidden group above it.
    pub(super) fn in_hidden_section(&self, inst: &Instance) -> bool {
        let hidden = inst.is_hidden()
            || self
                .group_trees
                .get(&inst.source_profile)
                .is_some_and(|tree| tree.hides_group(&inst.group_path));
        crate::session::listed_in_hidden(hidden, inst.is_archived(), inst.is_trashed())
    }

    /// The trees whose hidden groups head the Hidden section, each with its profile when
    /// several are listed. None under Repository, where the section lists its rows flat.
    fn hidden_section_trees(&self) -> Vec<(Option<&str>, &GroupTree)> {
        if self.group_by == GroupByMode::Project {
            return Vec::new();
        }
        if let Some(profile) = &self.active_profile {
            return self
                .group_trees
                .get(profile)
                .map(|t| (None, t))
                .into_iter()
                .collect();
        }
        if self.storages.len() <= 1 {
            return self
                .group_trees
                .values()
                .next()
                .map(|t| (None, t))
                .into_iter()
                .collect();
        }
        let mut trees: Vec<_> = self
            .group_trees
            .iter()
            .map(|(profile, tree)| (Some(profile.as_str()), tree))
            .collect();
        trees.sort_by_key(|(profile, _)| *profile);
        trees
    }

    /// Under the needs-you filter the section opens, so the hidden sessions it keeps show.
    fn append_hidden(
        &self,
        items: &mut Vec<Item>,
        mut hidden: Vec<Instance>,
        needs_you_only: bool,
    ) {
        let ranked = needs_you_only.then(|| hidden.clone());
        if needs_you_only {
            hidden.retain(|inst| self.listed_by_needs_you(inst));
        }
        append_hidden_section(
            items,
            &hidden,
            ranked.as_deref(),
            &self.hidden_section_trees(),
            self.hidden_section_collapsed && !needs_you_only,
            self.sort_order,
        );
    }

    pub(in crate::tui) fn build_flat_items(&self) -> Vec<Item> {
        let mut items = self.plugin_page_rows();
        items.extend(self.build_flat_items_hiding(
            self.hide_stopped_in_groups,
            self.needs_you_only,
            true,
        ));
        items.extend(self.home_terminal_row());
        items
    }

    /// Rebuild the rows and, while stopped sessions are hidden, every group header's full count.
    pub(super) fn refresh_flat_items(&mut self) {
        let left = self.plugin_page_at_cursor().map(PageKey::of);
        self.flat_items = self.build_flat_items();
        // Unlike a session or group, a page has no selection to find its row by.
        let row = self.flat_items.iter().position(|item| match item {
            Item::PluginPage { page, .. } => left == Some(PageKey::of(page)),
            _ => false,
        });
        self.cursor = row.unwrap_or(self.cursor);
        self.group_totals = if self.hide_stopped_in_groups {
            self.build_flat_items_hiding(false, self.needs_you_only, true)
                .into_iter()
                .filter_map(|item| match item {
                    Item::Group {
                        path,
                        profile,
                        session_count,
                        ..
                    } => Some(((path, profile), session_count)),
                    Item::Session { .. } | Item::Suggested { .. } | Item::PluginPage { .. } => None,
                })
                .collect()
        } else {
            HashMap::new()
        };
        self.end_live_send_if_hidden();
    }

    pub(super) fn toggle_needs_you_only(&mut self) {
        self.needs_you_only = !self.needs_you_only;
        self.rebuild_flat_items_keeping_cursor();
        self.update_selected();
        self.flash_status(if self.needs_you_only {
            "Showing only sessions that need you"
        } else {
            "Showing every session"
        });
    }

    /// Sessions that need you under each header path, by profile, in one pass. Under
    /// Repository a header holds the rows at or beneath its `repo/group` path; under Groups,
    /// the rows at or beneath its group path. A hidden row counts nowhere, as on the web.
    pub(super) fn needs_you_counts(&self) -> NeedsYouCounts {
        let active = self.active_profile.as_deref();
        let mut counts = NeedsYouCounts::default();
        for inst in self.instances.values() {
            if !self.needs_you_outside_hidden(inst)
                || active.is_some_and(|p| inst.source_profile != p)
            {
                continue;
            }
            let path = match self.group_by {
                GroupByMode::Project => project_view_path(inst),
                GroupByMode::Group => inst.group_path.clone(),
            };
            let ends = path.match_indices('/').map(|(at, _)| at);
            for key in ends.chain([path.len()]).map(|end| &path[..end]) {
                *counts
                    .0
                    .entry(key.to_owned())
                    .or_default()
                    .entry(inst.source_profile.clone())
                    .or_default() += 1;
            }
        }
        counts
    }

    pub(super) fn toggle_hide_stopped_in_groups(&mut self) {
        self.hide_stopped_in_groups = !self.hide_stopped_in_groups;
        self.rebuild_flat_items_keeping_cursor();
        self.update_selected();
        self.flash_status(if !self.hide_stopped_in_groups {
            "Showing stopped sessions"
        } else if self.hide_snoozed_with_stopped {
            // Keep the recovery key on screen at the supported 48-column minimum.
            "Stopped and snoozed hidden (y to show)"
        } else {
            "Stopped sessions in groups hidden (y to show)"
        });
    }

    /// Whether the `y` filter, the needs-you filter or the Filter dialog is keeping `inst` out
    /// of the list.
    pub(super) fn hidden_by_filter(&self, inst: &Instance) -> bool {
        (self.needs_you_only && !self.listed_by_needs_you(inst))
            || self.hidden_as_stopped(inst)
            || !self.listed_by_sessions_filter(inst)
    }

    /// The sessions of the active view the `y` filter and the needs-you filter keep, without the
    /// archived and trashed ones, which sit in their own sections: the pool the Filter dialog
    /// counts, as the web counts the rows above its footer.
    pub(super) fn instances_other_filters_keep(&self) -> Vec<Instance> {
        self.cloned_instances_in_active_view()
            .into_iter()
            .filter(|inst| !inst.is_archived() && !inst.is_trashed())
            .filter(|inst| !self.hidden_as_stopped(inst))
            .filter(|inst| !self.needs_you_only || self.listed_by_needs_you(inst))
            .collect()
    }

    /// The sessions of the active view the Filter dialog keeps.
    fn passing_sessions_filter(&self) -> Vec<Instance> {
        self.cloned_instances_in_active_view()
            .into_iter()
            .filter(|inst| self.listed_by_sessions_filter(inst))
            .collect()
    }

    /// Whether the Filter dialog lists `inst`: its picks keep it, or it is the selection kept.
    pub(super) fn listed_by_sessions_filter(&self, inst: &Instance) -> bool {
        self.sessions_filter.keeps(inst)
            || self.sessions_filter_kept.as_deref() == Some(inst.id.as_str())
    }

    /// Keep the selected session listed under the Filter dialog's picks until the selection
    /// leaves it, as the needs-you filter does: a reply that moves a Waiting session to
    /// Running keeps its row under the cursor instead of dropping to a neighbour.
    pub(super) fn sync_sessions_filter_kept(&mut self) {
        let kept = self
            .selected_session
            .clone()
            .filter(|_| self.sessions_filter.is_active())
            .filter(|id| {
                self.get_instance(id)
                    .is_some_and(|inst| self.listed_by_sessions_filter(inst))
            });
        let released = std::mem::replace(&mut self.sessions_filter_kept, kept);
        if released.is_some()
            && released != self.sessions_filter_kept
            && self.sessions_filter.is_active()
            && released
                .as_deref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|inst| !self.sessions_filter.keeps(inst))
        {
            self.rebuild_flat_items_keeping_cursor();
            self.update_selected();
        }
    }

    /// Whether the needs-you filter lists `inst`: it needs you, or it is the selection kept,
    /// and it is not hidden.
    pub(super) fn listed_by_needs_you(&self, inst: &Instance) -> bool {
        let kept = self.needs_you_kept.as_deref() == Some(inst.id.as_str()) && !inst.is_dismissed();
        (inst.needs_you() || kept) && !self.stored_row_hidden(inst)
    }

    /// A hidden row needs you nowhere: no header counts it and the filter does not list it.
    fn needs_you_outside_hidden(&self, inst: &Instance) -> bool {
        inst.needs_you() && !self.stored_row_hidden(inst)
    }

    /// Repository grouping hands over a copy whose `group_path` is a display path, so the
    /// Hidden section is read from the stored row.
    fn stored_row_hidden(&self, inst: &Instance) -> bool {
        self.in_hidden_section(self.get_instance(&inst.id).unwrap_or(inst))
    }

    /// Keep the selected session listed under the needs-you filter until the selection leaves
    /// it, as a mail client keeps a message just read; the row left behind drops out at once.
    pub(super) fn sync_needs_you_kept(&mut self) {
        let kept = self
            .selected_session
            .clone()
            .filter(|_| self.needs_you_only)
            .filter(|id| {
                self.get_instance(id)
                    .is_some_and(|inst| self.listed_by_needs_you(inst))
            });
        let released = std::mem::replace(&mut self.needs_you_kept, kept);
        if released.is_some()
            && released != self.needs_you_kept
            && self.needs_you_only
            && released
                .as_deref()
                .and_then(|id| self.get_instance(id))
                .is_some_and(|inst| !inst.needs_you())
        {
            self.rebuild_flat_items_keeping_cursor();
            // The rebuild can drop the header under the cursor, leaving the selection on a row
            // no longer listed.
            self.update_selected();
        }
    }

    pub(super) fn hidden_as_stopped(&self, inst: &Instance) -> bool {
        self.hide_stopped_in_groups
            && stopped_row_hidden_in_groups(inst, self.hide_snoozed_with_stopped)
            && self.could_hide(inst)
    }

    /// Whether hiding could take `inst` out of the list once it is stopped.
    fn could_hide(&self, inst: &Instance) -> bool {
        let grouped = match self.group_by {
            GroupByMode::Group => !inst.group_path.is_empty(),
            GroupByMode::Project => true,
        };
        grouped && !inst.is_archived() && !inst.is_trashed()
    }

    /// The row of the group header session `id` sits under while a filter hides it, so a
    /// selection that drops out moves to its own group rather than to whichever row now has its
    /// index. Read from the unfiltered rows of the current grouping, where a session follows its
    /// own group's header. When the filter drops that header too, the nearest listed header
    /// before the session, or else after it.
    pub(super) fn header_row_for_hidden_session(&self, id: &str) -> Option<usize> {
        if !self
            .get_instance(id)
            .is_some_and(|inst| self.hidden_by_filter(inst))
        {
            return None;
        }
        let unfiltered = self.build_flat_items_hiding(false, false, false);
        let at = unfiltered
            .iter()
            .position(|item| matches!(item, Item::Session { id: sid, .. } if sid == id))?;
        let (before, after) = unfiltered.split_at(at);
        before.iter().rev().chain(after).find_map(|item| {
            let Item::Group { path, profile, .. } = item else {
                return None;
            };
            self.flat_items.iter().position(|row| {
                matches!(row, Item::Group { path: p, profile: pr, .. } if p == path && pr == profile)
            })
        })
    }

    /// `pool` without the sessions the `y` filter hides, when `hide_stopped` is on: stopped rows
    /// in a group, plus snoozed ones under `session.hide_snoozed_with_stopped`. Archived and
    /// trashed sessions keep their own sections, and a session in no manual group stays visible.
    fn shown_in_groups(&self, pool: Vec<Instance>, hide_stopped: bool) -> Vec<Instance> {
        if !hide_stopped {
            return pool;
        }
        let hide_snoozed = self.hide_snoozed_with_stopped;
        pool.into_iter()
            .filter(|i| {
                !stopped_row_hidden_in_groups(i, hide_snoozed)
                    || i.group_path.is_empty()
                    || i.is_archived()
                    || i.is_trashed()
            })
            .collect()
    }

    fn build_flat_items_hiding(
        &self,
        hide_stopped: bool,
        needs_you_only: bool,
        apply_sessions_filter: bool,
    ) -> Vec<Item> {
        if self.group_by == GroupByMode::Project {
            return self.build_flat_items_by_project(
                hide_stopped,
                needs_you_only,
                apply_sessions_filter,
            );
        }

        let (hidden, mut pool): (Vec<Instance>, Vec<Instance>) = self
            .shown_in_groups(
                if apply_sessions_filter {
                    self.passing_sessions_filter()
                } else {
                    self.cloned_instances_in_active_view()
                },
                hide_stopped,
            )
            .into_iter()
            .partition(|inst| self.in_hidden_section(inst));
        // Headers rank by every member, so the rows the filter hides do not move them.
        let ranked = needs_you_only.then(|| pool.clone());
        if needs_you_only {
            pool.retain(|inst| self.listed_by_needs_you(inst));
        }
        let ranked = ranked.as_deref().unwrap_or(&pool);
        let flatten = |tree| flatten_tree(tree, &pool, ranked, self.sort_order);
        let mut items = if let Some(profile) = &self.active_profile {
            self.group_trees.get(profile).map_or_else(Vec::new, flatten)
        } else if self.storages.len() <= 1 {
            self.group_trees
                .values()
                .next()
                .map_or_else(Vec::new, flatten)
        } else {
            flatten_tree_all_profiles(&pool, ranked, &self.group_trees, self.sort_order)
        };
        self.append_hidden(&mut items, hidden, needs_you_only);
        self.append_suggested(&mut items);
        append_archived_section(&mut items, &pool, self.archived_section_collapsed);
        append_trash_section(&mut items, &pool, self.trashed_section_collapsed);
        items
    }

    /// Repository mode: one header per repository with the session's Groups nested inside.
    /// Archived rows keep only their repository, which buckets the Archived section.
    fn build_flat_items_by_project(
        &self,
        hide_stopped: bool,
        needs_you_only: bool,
        apply_sessions_filter: bool,
    ) -> Vec<Item> {
        let (hidden, listed): (Vec<Instance>, Vec<Instance>) = self
            .cloned_instances_in_active_view()
            .into_iter()
            .filter(|inst| !apply_sessions_filter || self.listed_by_sessions_filter(inst))
            .partition(|inst| self.in_hidden_section(inst));
        let mut grouped: Vec<Instance> = listed
            .into_iter()
            .map(|mut inst| {
                inst.group_path = if inst.is_archived() || inst.is_trashed() {
                    project_group_key(&inst)
                } else {
                    project_view_path(&inst)
                };
                inst
            })
            .collect();
        // Headers never moved by hand sit newest first, then the shared repository order.
        let rank = |repo: &str| {
            let repo = repo.trim_end_matches('/');
            (self.sort_order == SortOrder::Custom)
                .then(|| {
                    self.repository_order
                        .iter()
                        .position(|r| r.trim_end_matches('/') == repo)
                })
                .flatten()
        };
        grouped.sort_by_key(|inst| std::cmp::Reverse(inst.created_at));
        grouped.sort_by_key(|inst| {
            let rank = rank(inst.repo_path());
            (rank.is_some(), rank)
        });
        let live: Vec<&Instance> = grouped
            .iter()
            .filter(|i| !i.is_archived() && !i.is_trashed())
            .collect();
        let populated_labels: HashSet<String> = live
            .iter()
            .map(|i| split_project_view_path(&i.group_path).0.to_string())
            .collect();
        // An archived-only repository must not seed a header: it would render as an empty,
        // undeletable phantom in the main flow.
        let seeded: Vec<&Instance> = live
            .iter()
            .copied()
            .filter(|i| i.group_path != crate::session::SCRATCH_GROUP_PATH)
            .collect();
        // Pinned registered projects with no live session render as empty headers, placed
        // among the others by the shared repository order.
        let mut headers: Vec<(Option<usize>, Group)> = Vec::new();
        for inst in &seeded {
            let label = split_project_view_path(&inst.group_path).0;
            if !headers.iter().any(|(_, group)| group.path == label) {
                headers.push((rank(inst.repo_path()), Group::new(label, label)));
            }
        }
        let unpopulated = if needs_you_only {
            Vec::new()
        } else {
            crate::session::projects::unpopulated_projects(
                &populated_labels,
                &self.registered_projects,
            )
        };
        for project in unpopulated {
            headers.push((
                rank(&project.path),
                Group::new(&project.label, &project.label),
            ));
        }
        headers.sort_by_key(|(rank, _)| (rank.is_some(), *rank));
        let mut headers: Vec<Group> = headers.into_iter().map(|(_, group)| group).collect();
        // Under Custom, nested Groups follow the Group order, as under Groups.
        if self.sort_order == SortOrder::Custom {
            let mut nested: Vec<(usize, String)> = Vec::new();
            for inst in &seeded {
                let (label, Some(group)) = split_project_view_path(&inst.group_path) else {
                    continue;
                };
                let Some(at) = headers.iter().position(|h| h.path == label) else {
                    continue;
                };
                let mut path = String::new();
                for part in group.split('/') {
                    if !path.is_empty() {
                        path.push('/');
                    }
                    path.push_str(part);
                    if !nested.iter().any(|(a, p)| *a == at && *p == path) {
                        nested.push((at, path.clone()));
                    }
                }
            }
            let order = self.merged_group_order();
            nested
                .sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| compare_group_paths(&order, x, y)));
            let nested: Vec<Group> = nested
                .into_iter()
                .map(|(at, path)| {
                    let name = path.rsplit('/').next().unwrap_or(&path);
                    Group::new(name, &format!("{}/{path}", headers[at].path))
                })
                .collect();
            headers.extend(nested);
        }
        let mut tree =
            GroupTree::new_with_group_paths(seeded.iter().map(|i| i.group_path.as_str()), &headers);
        let scratch = populated_labels
            .contains(crate::session::SCRATCH_GROUP_PATH)
            .then(|| {
                Group::new(
                    crate::session::SCRATCH_GROUP_NAME,
                    crate::session::SCRATCH_GROUP_PATH,
                )
            });
        tree.append_groups(scratch);
        for (path, _) in self
            .project_group_collapsed
            .iter()
            .filter(|(p, &c)| c && !repeats_its_repository(p))
        {
            tree.set_collapsed(path, true);
        }
        // Seeded and ranked before filtering, so a header keeps its place while its sessions
        // are hidden.
        let ranked = needs_you_only.then(|| self.shown_in_groups(grouped.clone(), hide_stopped));
        let listed_paths = needs_you_only.then(|| {
            grouped.retain(|inst| self.listed_by_needs_you(inst));
            let mut paths = HashSet::new();
            for inst in grouped
                .iter()
                .filter(|i| !i.is_archived() && !i.is_trashed())
            {
                let path = inst.group_path.as_str();
                paths.extend(
                    path.match_indices('/')
                        .map(|(at, _)| path[..at].to_string()),
                );
                paths.insert(path.to_string());
            }
            paths
        });
        let grouped = self.shown_in_groups(grouped, hide_stopped);
        let mut items = hide_repeated_repository_headers(flatten_tree(
            &tree,
            &grouped,
            ranked.as_deref().unwrap_or(&grouped),
            self.sort_order,
        ));
        ungrouped_rows_first(&mut items, |id| {
            self.get_instance(id)
                .is_some_and(|inst| !inst.scratch && inst.group_path == project_group_key(inst))
        });
        if let Some(paths) = listed_paths {
            items.retain(|item| match item {
                Item::Group { path, .. } => paths.contains(path),
                Item::Session { .. } | Item::Suggested { .. } | Item::PluginPage { .. } => true,
            });
        }
        let hide_snoozed = self.hide_snoozed_with_stopped;
        let hidden = hidden
            .into_iter()
            .filter(|i| !hide_stopped || !stopped_row_hidden_in_groups(i, hide_snoozed))
            .collect();
        self.append_hidden(&mut items, hidden, needs_you_only);
        self.append_suggested(&mut items);
        append_archived_section_by_project(
            &mut items,
            &grouped,
            self.archived_section_collapsed,
            &self.project_group_collapsed,
        );
        append_trash_section(&mut items, &grouped, self.trashed_section_collapsed);
        items
    }
}
