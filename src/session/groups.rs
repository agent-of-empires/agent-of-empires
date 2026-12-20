//! Group tree management

use crate::time::Timestamp;
pub use aoe_daemon_client::Group;
use std::cmp::Reverse;
use std::collections::HashMap;

use super::config::SortOrder;
use super::Instance;

/// Sentinel path used by the synthetic "Archived" sidebar section.
pub const ARCHIVED_SECTION_PATH: &str = "__aoe_archived_section__";
pub const ARCHIVED_SECTION_NAME: &str = "Archived";

/// Synthetic group path for the Trash shelf, sibling of the Archived section.
pub const TRASH_SECTION_PATH: &str = "__aoe_trash_section__";
pub const TRASH_SECTION_NAME: &str = "Trash";

/// Synthetic group path for the Hidden section, above Archived and Trash. Group paths refuse
/// control characters, so no stored group can have it.
pub const HIDDEN_SECTION_PATH: &str = "\u{1}hidden";
pub const HIDDEN_SECTION_NAME: &str = "Hidden";

/// Synthetic group identity for the scratch bucket in project mode.
pub const SCRATCH_GROUP_PATH: &str = "__aoe_scratch_group__";
/// Capitalized so the bucket reads as a system group rather than a repo basename, matching the web
/// sidebar's `Scratch` label.
pub const SCRATCH_GROUP_NAME: &str = "Scratch";

#[inline]
pub fn is_archived_section_path(path: &str) -> bool {
    path == ARCHIVED_SECTION_PATH
}

#[inline]
pub fn is_trash_section_path(path: &str) -> bool {
    path == TRASH_SECTION_PATH
}

#[inline]
pub fn is_hidden_section_path(path: &str) -> bool {
    path == HIDDEN_SECTION_PATH
}

/// The topmost hidden group at or above `path`, which hides a session in `path`.
pub fn hiding_group<'a>(path: &'a str, groups: &[Group]) -> Option<&'a str> {
    path_and_ancestors(path).find(|p| groups.iter().any(|g| g.path == *p && g.hidden_at.is_some()))
}

/// Whether the Hidden section lists a session that its own mark or a group hides: archived and
/// trashed ones keep to their own sections. The Daemon's `hidden` and the TUI share this rule.
pub fn listed_in_hidden(hidden: bool, archived: bool, trashed: bool) -> bool {
    hidden && !archived && !trashed
}

fn path_and_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(at, _)| &path[..at])
        .chain((!path.is_empty()).then_some(path))
}

/// Exact match for the synthetic scratch bucket's sentinel identity path.
#[inline]
fn is_scratch_group_path(path: &str) -> bool {
    path == SCRATCH_GROUP_PATH
}

/// True for the Trash section sentinel or anything nested under it. Mirrors
/// [`is_within_archived_section`] for the trash shelf.
#[inline]
pub fn is_within_trash_section(path: &str) -> bool {
    path == TRASH_SECTION_PATH || path.starts_with(&format!("{}/", TRASH_SECTION_PATH))
}

/// True for both the top-level Archived section sentinel and any synthetic child header pushed
/// under it (e.g. project sub-folders nested inside Archived in Project grouping mode).
#[inline]
pub fn is_within_archived_section(path: &str) -> bool {
    path == ARCHIVED_SECTION_PATH || path.starts_with(&format!("{}/", ARCHIVED_SECTION_PATH))
}

/// Build the synthetic sub-path for a per-project header rendered inside the Archived section.
#[inline]
pub fn archived_project_sub_path(project_name: &str) -> String {
    format!("{}/{}", ARCHIVED_SECTION_PATH, project_name)
}

/// True for any project-mode header that is synthetic rather than a real, pinnable repo: the
/// Archived/Trash shelves (and anything nested under them) and the scratch bucket.
#[inline]
pub fn is_synthetic_project_header(path: &str) -> bool {
    is_within_archived_section(path)
        || is_within_trash_section(path)
        || is_hidden_section_path(path)
        || is_scratch_group_path(path)
}

/// Map a project-mode group identity key to its human display label, for the sites that render a
/// raw `group_path` to the user.
#[inline]
pub fn project_group_display_name(key: &str) -> &str {
    if is_scratch_group_path(key) {
        SCRATCH_GROUP_NAME
    } else {
        key
    }
}

#[derive(Debug, Clone)]
pub struct GroupTree {
    roots: Vec<Group>,
    groups_by_path: HashMap<String, Group>,
    /// Tracks the first-seen insertion order of group paths (used as a stable base for other sorts).
    insertion_order: Vec<String>,
}

impl GroupTree {
    pub fn new_with_groups(instances: &[Instance], existing_groups: &[Group]) -> Self {
        Self::new_with_group_paths(
            instances
                .iter()
                .map(|instance| instance.group_path.as_str()),
            existing_groups,
        )
    }

    pub(crate) fn new_with_group_paths<'a>(
        paths: impl IntoIterator<Item = &'a str>,
        existing_groups: &[Group],
    ) -> Self {
        let mut tree = Self {
            roots: Vec::new(),
            groups_by_path: HashMap::new(),
            insertion_order: Vec::new(),
        };

        // Add existing groups in the order they appear on disk (preserves prior save order)
        for group in existing_groups {
            tree.groups_by_path
                .insert(group.path.clone(), group.clone());
            tree.insertion_order.push(group.path.clone());
        }

        for path in paths {
            if !path.is_empty() {
                tree.ensure_group_exists(path);
            }
        }

        // Build tree structure
        tree.rebuild_tree();

        tree
    }

    /// Adds `path` and any missing parent; a group without its parent is on no row.
    fn ensure_group_exists(&mut self, path: &str) {
        let parts: Vec<&str> = path.split('/').collect();
        let mut current_path = String::new();

        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                current_path.push('/');
            }
            current_path.push_str(part);

            if !self.groups_by_path.contains_key(&current_path) {
                let group = Group::new(part, &current_path);
                self.groups_by_path.insert(current_path.clone(), group);
                self.insertion_order.push(current_path.clone());
            }
        }
    }

    fn rebuild_tree(&mut self) {
        self.roots.clear();

        // Build root groups in insertion order (no '/' in path); flatten_tree applies sort order.
        let root_paths: Vec<String> = self
            .insertion_order
            .iter()
            .filter(|p| self.groups_by_path.contains_key(*p) && !p.contains('/'))
            .cloned()
            .collect();

        let mut root_groups: Vec<Group> = root_paths
            .iter()
            .filter_map(|p| self.groups_by_path.get(p).cloned())
            .collect();

        for root in &mut root_groups {
            self.build_children(root);
        }

        self.roots = root_groups;
    }

    fn build_children(&self, parent: &mut Group) {
        let prefix = format!("{}/", parent.path);

        // Build children in insertion order
        let child_paths: Vec<String> = self
            .insertion_order
            .iter()
            .filter(|p| {
                self.groups_by_path.contains_key(*p)
                    && p.starts_with(&prefix)
                    && !p[prefix.len()..].contains('/')
            })
            .cloned()
            .collect();

        let mut children: Vec<Group> = child_paths
            .iter()
            .filter_map(|p| self.groups_by_path.get(p).cloned())
            .collect();

        for child in &mut children {
            self.build_children(child);
        }

        parent.children = children;
    }

    /// Add `groups` after every existing one, keeping their display names; existing paths are skipped.
    pub fn append_groups(&mut self, groups: impl IntoIterator<Item = Group>) {
        for group in groups {
            if self.groups_by_path.contains_key(&group.path) {
                continue;
            }
            self.insertion_order.push(group.path.clone());
            self.groups_by_path.insert(group.path.clone(), group);
        }
        self.rebuild_tree();
    }

    pub fn create_group(&mut self, path: &str) {
        self.ensure_group_exists(path);
        self.rebuild_tree();
    }

    pub fn delete_group(&mut self, path: &str) {
        // Remove group and all children
        let prefix = format!("{}/", path);
        let to_remove: Vec<String> = self
            .groups_by_path
            .keys()
            .filter(|p| *p == path || p.starts_with(&prefix))
            .cloned()
            .collect();

        for p in &to_remove {
            self.groups_by_path.remove(p);
        }
        self.insertion_order.retain(|p| !to_remove.contains(p));

        self.rebuild_tree();
    }

    pub fn group_exists(&self, path: &str) -> bool {
        self.groups_by_path.contains_key(path)
    }

    /// Move `path` one slot toward the start (`delta < 0`) or end (`delta > 0`) among the
    /// groups sharing its parent, which is the order `get_all_groups` and therefore
    /// `groups.json` preserve. Siblings on the other side of the Hidden section, and with
    /// `shown` those it does not name, keep their slots. Returns false when it is already at that end, or unknown.
    pub fn move_group(&mut self, path: &str, delta: isize, shown: Option<&[String]>) -> bool {
        let parent = |p: &str| p.rsplit_once('/').map(|(head, _)| head.to_string());
        let Some(anchor_parent) = self.groups_by_path.get(path).map(|_| parent(path)) else {
            return false;
        };
        let hidden = self.hides_group(path);
        let siblings: Vec<usize> = self
            .insertion_order
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                parent(p) == anchor_parent
                    && self.hides_group(p) == hidden
                    && (*p == path || shown.is_none_or(|shown| shown.contains(p)))
            })
            .map(|(idx, _)| idx)
            .collect();
        let Some(at) = siblings
            .iter()
            .position(|idx| self.insertion_order[*idx] == path)
        else {
            return false;
        };
        let Some(target) = at.checked_add_signed(delta).filter(|t| *t < siblings.len()) else {
            return false;
        };
        self.insertion_order.swap(siblings[at], siblings[target]);
        self.rebuild_tree();
        true
    }

    /// Put `path` and its siblings named in `shown` in that order, each in one of the
    /// slots they held. Entries that are not siblings are ignored.
    pub fn arrange_siblings(&mut self, path: &str, shown: &[String]) {
        let parent = |p: &str| p.rsplit_once('/').map(|(head, _)| head.to_string());
        let anchor_parent = parent(path);
        let mut wanted: Vec<&String> = Vec::new();
        for entry in shown {
            if self.groups_by_path.contains_key(entry)
                && parent(entry) == anchor_parent
                && !wanted.contains(&entry)
            {
                wanted.push(entry);
            }
        }
        let slots: Vec<usize> = self
            .insertion_order
            .iter()
            .enumerate()
            .filter(|(_, p)| wanted.contains(p))
            .map(|(idx, _)| idx)
            .collect();
        for (slot, entry) in slots.into_iter().zip(wanted) {
            self.insertion_order[slot] = entry.clone();
        }
        self.rebuild_tree();
    }

    pub fn get_all_groups(&self) -> Vec<Group> {
        // Return in insertion order so groups.json preserves creation order
        self.insertion_order
            .iter()
            .filter_map(|p| self.groups_by_path.get(p).cloned())
            .collect()
    }

    pub fn get_roots(&self) -> &[Group] {
        &self.roots
    }

    pub fn toggle_collapsed(&mut self, path: &str) {
        if let Some(group) = self.groups_by_path.get_mut(path) {
            group.collapsed = !group.collapsed;
            self.rebuild_tree();
        }
    }

    pub fn set_collapsed(&mut self, path: &str, collapsed: bool) {
        if let Some(group) = self.groups_by_path.get_mut(path) {
            if group.collapsed != collapsed {
                group.collapsed = collapsed;
                self.rebuild_tree();
            }
        }
    }

    /// Toggle the archived state on the group itself.
    pub fn toggle_archived(&mut self, path: &str) -> Option<bool> {
        let new_state = {
            let group = self.groups_by_path.get_mut(path)?;
            if group.archived_at.is_some() {
                group.archived_at = None;
                false
            } else {
                group.archived_at = Some(Timestamp::now());
                true
            }
        };
        self.rebuild_tree();
        Some(new_state)
    }

    pub fn set_archived(&mut self, path: &str, archived: bool) {
        let mut changed = false;
        if let Some(group) = self.groups_by_path.get_mut(path) {
            // Skip redundant set_archived(true) so we don't churn the
            // timestamp on every UI re-archive.
            match (group.archived_at, archived) {
                (Some(_), true) | (None, false) => {}
                _ => {
                    group.archived_at = if archived {
                        Some(Timestamp::now())
                    } else {
                        None
                    };
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_tree();
        }
    }

    pub fn group_archived_at(&self, path: &str) -> Option<Timestamp> {
        self.groups_by_path.get(path).and_then(|g| g.archived_at)
    }

    pub fn group_hidden_at(&self, path: &str) -> Option<Timestamp> {
        self.groups_by_path.get(path).and_then(|g| g.hidden_at)
    }

    /// Repeating a value keeps the first timestamp.
    pub fn set_hidden(&mut self, path: &str, hidden: bool) {
        let Some(group) = self.groups_by_path.get_mut(path) else {
            return;
        };
        if group.hidden_at.is_some() != hidden {
            group.hidden_at = hidden.then(Timestamp::now);
            self.rebuild_tree();
        }
    }

    /// Whether a session in group `path` is hidden by that group or one above it.
    pub fn hides_group(&self, path: &str) -> bool {
        self.hiding_group(path).is_some()
    }

    /// The topmost hidden group at or above `path`.
    pub fn hiding_group<'a>(&self, path: &'a str) -> Option<&'a str> {
        path_and_ancestors(path).find(|p| {
            self.groups_by_path
                .get(*p)
                .is_some_and(|g| g.hidden_at.is_some())
        })
    }

    /// The hidden groups with no hidden group above them.
    fn hidden_roots(&self) -> Vec<&Group> {
        fn walk<'a>(groups: &'a [Group], out: &mut Vec<&'a Group>) {
            for group in groups {
                if group.hidden_at.is_some() {
                    out.push(group);
                } else {
                    walk(&group.children, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.roots, &mut out);
        out
    }

    /// Remove the copy that a rename of the hidden `source` left at `target` when it stopped
    /// before its rows followed: it holds none and carries the same mark.
    pub(crate) fn drop_unfinished_rename(&mut self, source: &str, target: &str, rows: &[Instance]) {
        let mark = self.group_hidden_at(target);
        let holds = |row: &Instance| path_and_ancestors(&row.group_path).any(|p| p == target);
        if source != target
            && mark.is_some()
            && mark == self.group_hidden_at(source)
            && !rows.iter().any(holds)
        {
            self.delete_group(target);
        }
    }

    /// Rename a group and all its descendants to a new path.
    /// If the target path already exists, the old group is merged into it.
    pub fn rename_group(&mut self, old_path: &str, new_path: &str) {
        if old_path == new_path || new_path.is_empty() {
            return;
        }

        let old_prefix = format!("{}/", old_path);

        // Collect all paths to rename: the group itself + descendants
        let paths_to_rename: Vec<String> = self
            .insertion_order
            .iter()
            .filter(|p| *p == old_path || p.starts_with(&old_prefix))
            .cloned()
            .collect();

        for old in &paths_to_rename {
            let new = if *old == old_path {
                new_path.to_string()
            } else {
                format!("{}{}", new_path, &old[old_path.len()..])
            };

            if let Some(mut group) = self.groups_by_path.remove(old) {
                if self.groups_by_path.contains_key(&new) {
                    // Target exists: merge (keep existing, drop old)
                } else {
                    // Derive new name from the last path segment
                    let new_name = new.rsplit('/').next().unwrap_or(&new).to_string();
                    group.name = new_name;
                    group.path = new.clone();
                    self.groups_by_path.insert(new.clone(), group);
                }
            }

            // Update insertion_order: replace old with new, or remove if merged
            if let Some(pos) = self.insertion_order.iter().position(|p| p == old) {
                if self.insertion_order.contains(&new) {
                    // Target already in order list (merge case)
                    self.insertion_order.remove(pos);
                } else {
                    self.insertion_order[pos] = new;
                }
            }
        }

        self.ensure_group_exists(new_path);

        self.rebuild_tree();
    }
}

/// Item represents either a group or an instance in the flattened tree view
#[derive(Debug, Clone)]
pub enum Item {
    Group {
        path: String,
        name: String,
        depth: usize,
        collapsed: bool,
        session_count: usize,
        /// Which profile this group belongs to (set in all-profiles mode)
        profile: Option<String>,
        /// When the group was archived (None = active).
        archived_at: Option<Timestamp>,
    },
    Session {
        id: String,
        depth: usize,
    },
    /// The Suggested row, just above Archived and Trash: `total` listed suggestions, and
    /// whether a provider failed to refresh. Its list shows in the preview pane.
    Suggested {
        total: usize,
        failed: bool,
    },
    /// A plugin page with a terminal view, above every other row.
    PluginPage {
        page: crate::plugin::ui_state::TerminalPage,
        count: u64,
    },
}

impl Item {
    pub fn depth(&self) -> usize {
        match self {
            Item::Group { depth, .. } => *depth,
            Item::Session { depth, .. } => *depth,
            Item::Suggested { .. } | Item::PluginPage { .. } => 0,
        }
    }
}

/// How the rows under each header are ordered: by `sort`, then with the `pinned`
/// workspaces lifted. A workspace spans headers, so `pinned` comes from every listed row.
#[derive(Clone, Copy)]
struct RowOrder<'a> {
    sort: SortOrder,
    pinned: &'a std::collections::HashSet<String>,
    /// Inside the Hidden section, which lists hidden groups; elsewhere they are left out.
    hidden_section: bool,
}

/// Sort a slice of session references by `order.sort`, then lift every row of a pinned
/// workspace with a stable pass, as the dashboard's `workspaceTriageTier` lifts its
/// workspace rows. Lifted rows keep the sort's order among themselves.
fn sort_sessions(sessions: &mut [&Instance], RowOrder { sort, pinned, .. }: RowOrder) {
    match sort {
        // Rows never moved sit on top, newest first.
        SortOrder::Custom => sessions.sort_by_key(|i| i.custom_order_key()),
        SortOrder::Newest => sessions.sort_by_key(|i| Reverse(i.created_at)),
        SortOrder::LastActivity => sessions.sort_by_key(|i| Reverse(i.last_activity_rank())),
        SortOrder::Name => sessions.sort_by_key(|i| i.title.to_lowercase()),
    }
    if !pinned.is_empty() {
        sessions.sort_by_cached_key(|i| !pinned.contains(&i.workspace_id()));
    }
}

/// The workspaces among `sessions` that the list lifts: those holding a live pin.
pub(crate) fn pinned_workspaces<'a>(
    sessions: impl IntoIterator<Item = &'a Instance>,
) -> std::collections::HashSet<String> {
    sessions
        .into_iter()
        .filter(|i| is_live_pin(i))
        .map(Instance::workspace_id)
        .collect()
}

/// Sort group references by `sort_order`. Under Custom they keep the order they arrive in.
/// A pinned row does not lift its header.
fn sort_groups<T>(
    items: &mut [T],
    sort_order: SortOrder,
    name: impl Fn(&T) -> &str,
    time: impl Fn(&T) -> Option<(u8, Timestamp)>,
) {
    match sort_order {
        SortOrder::Custom => {}
        SortOrder::Newest | SortOrder::LastActivity => items.sort_by_key(|g| Reverse(time(g))),
        SortOrder::Name => items.sort_by_key(|g| name(g).to_lowercase()),
    }
}

/// Sessions (direct and nested) that belong to `path` and are not archived.
fn group_members<'a>(
    path: &'a str,
    instances: &'a [Instance],
) -> impl Iterator<Item = &'a Instance> + 'a {
    let prefix = format!("{}/", path);
    instances.iter().filter(move |i| {
        (i.group_path == path || i.group_path.starts_with(&prefix))
            && !i.is_archived()
            && !i.is_trashed()
    })
}

/// The newest session's creation time under `path`; under Last activity the best rank
/// (waiting, running, then the rest, each by latest use). An empty group sorts last.
fn header_time(path: &str, instances: &[Instance], sort: SortOrder) -> Option<(u8, Timestamp)> {
    group_members(path, instances)
        .map(|i| match sort {
            SortOrder::LastActivity => i.last_activity_rank(),
            SortOrder::Custom | SortOrder::Newest | SortOrder::Name => (0, i.created_at),
        })
        .max()
}

/// A pinned row the list lifts: pinned and in the live list, not archived or trashed.
pub(crate) fn is_live_pin(inst: &Instance) -> bool {
    inst.is_pinned() && !inst.is_archived() && !inst.is_trashed()
}

/// Every profile's rows from `instances`, with headers ranked by `ranked`'s members, so a
/// filter that hides rows leaves the headers in place.
pub fn flatten_tree_all_profiles(
    instances: &[Instance],
    ranked: &[Instance],
    group_trees: &std::collections::HashMap<String, GroupTree>,
    sort_order: SortOrder,
) -> Vec<Item> {
    let mut items = Vec::new();

    // Archived sessions are excluded from the natural flow.
    let mut ungrouped: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.group_path.is_empty() && !i.is_archived() && !i.is_trashed())
        .collect();

    let pinned = pinned_workspaces(instances);
    let order = RowOrder {
        sort: sort_order,
        pinned: &pinned,
        hidden_section: false,
    };
    sort_sessions(&mut ungrouped, order);

    for inst in ungrouped {
        items.push(Item::Session {
            id: inst.id.clone(),
            depth: 0,
        });
    }

    // Collect and flatten groups from all profiles at depth 0
    let mut all_roots: Vec<(&str, &Group, Vec<Instance>, Vec<Instance>)> = Vec::new();
    // Iterating the map directly would order the profile blocks differently on every rebuild
    // under Custom, which keeps whatever order it is handed.
    let mut profiles: Vec<(&String, &GroupTree)> = group_trees.iter().collect();
    profiles.sort_by(|a, b| a.0.cmp(b.0));
    for (profile_name, tree) in profiles {
        let of_profile = |pool: &[Instance]| -> Vec<Instance> {
            pool.iter()
                .filter(|i| i.source_profile == *profile_name)
                .cloned()
                .collect()
        };
        let (listed, ranked) = (of_profile(instances), of_profile(ranked));
        for root in tree.get_roots().iter().filter(|g| g.hidden_at.is_none()) {
            all_roots.push((profile_name, root, listed.clone(), ranked.clone()));
        }
    }

    sort_groups(
        &mut all_roots,
        sort_order,
        |(_, g, _, _)| &g.name,
        |(_, g, _, ranked)| header_time(&g.path, ranked, sort_order),
    );

    for (profile_name, root, listed, ranked) in &all_roots {
        flatten_group(
            root,
            listed,
            ranked,
            &mut items,
            0,
            order,
            Some(profile_name),
        );
    }

    items
}

/// The rows from `instances`, with headers ranked by `ranked`'s members, so a filter that
/// hides rows leaves the headers in place.
pub fn flatten_tree(
    group_tree: &GroupTree,
    instances: &[Instance],
    ranked: &[Instance],
    sort_order: SortOrder,
) -> Vec<Item> {
    let mut items = Vec::new();

    // Archived sessions are excluded from the natural flow.
    let mut ungrouped: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.group_path.is_empty() && !i.is_archived() && !i.is_trashed())
        .collect();

    let pinned = pinned_workspaces(instances);
    let order = RowOrder {
        sort: sort_order,
        pinned: &pinned,
        hidden_section: false,
    };
    sort_sessions(&mut ungrouped, order);

    for inst in ungrouped {
        items.push(Item::Session {
            id: inst.id.clone(),
            depth: 0,
        });
    }

    // Add groups and their sessions
    let roots = group_tree.get_roots();
    let mut roots_to_iterate: Vec<&Group> =
        roots.iter().filter(|g| g.hidden_at.is_none()).collect();
    sort_groups(
        &mut roots_to_iterate,
        sort_order,
        |g| &g.name,
        |g| header_time(&g.path, ranked, sort_order),
    );

    for root in roots_to_iterate {
        flatten_group(root, instances, ranked, &mut items, 0, order, None);
    }

    items
}

fn flatten_group(
    group: &Group,
    instances: &[Instance],
    ranked: &[Instance],
    items: &mut Vec<Item>,
    depth: usize,
    order: RowOrder,
    profile: Option<&str>,
) {
    let session_count = count_sessions_in_group(&group.path, instances);

    items.push(Item::Group {
        path: group.path.clone(),
        name: group.name.clone(),
        depth,
        collapsed: group.collapsed,
        session_count,
        profile: profile.map(|s| s.to_string()),
        archived_at: group.archived_at,
    });

    if group.collapsed {
        return;
    }

    // Archived sessions are pulled out of the natural flow regardless of their group_path.
    let mut group_sessions: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.group_path == group.path && !i.is_archived() && !i.is_trashed())
        .collect();

    sort_sessions(&mut group_sessions, order);

    for inst in group_sessions {
        items.push(Item::Session {
            id: inst.id.clone(),
            depth: depth + 1,
        });
    }

    // Recursively add child groups (sort them if needed)
    let mut children_to_iterate: Vec<&Group> = group
        .children
        .iter()
        .filter(|g| order.hidden_section || g.hidden_at.is_none())
        .collect();
    sort_groups(
        &mut children_to_iterate,
        order.sort,
        |g| &g.name,
        |g| header_time(&g.path, ranked, order.sort),
    );

    for child in children_to_iterate {
        flatten_group(child, instances, ranked, items, depth + 1, order, profile);
    }
}

/// Count of the sessions that render under a group header.
fn count_sessions_in_group(path: &str, instances: &[Instance]) -> usize {
    group_members(path, instances).count()
}

/// Append the synthetic "Archived" section to `items`, pinned to the bottom of the sidebar across
/// every sort mode.
/// Append one flat, reverse-chronological section: its header, then its sessions
/// unless the header is collapsed.
fn append_section(
    items: &mut Vec<Item>,
    mut members: Vec<&Instance>,
    path: &str,
    name: &str,
    collapsed: bool,
    stamp: impl Fn(&Instance) -> Option<Timestamp>,
) {
    if members.is_empty() {
        return;
    }
    members.sort_by(|a, b| stamp(b).cmp(&stamp(a)).then_with(|| a.id.cmp(&b.id)));
    items.push(Item::Group {
        path: path.to_string(),
        name: name.to_string(),
        depth: 0,
        collapsed,
        session_count: members.len(),
        profile: None,
        archived_at: None,
    });
    if collapsed {
        return;
    }
    items.extend(members.into_iter().map(|inst| Item::Session {
        id: inst.id.clone(),
        depth: 1,
    }));
}

/// Append the Hidden section: the hidden groups as headers, then the sessions hidden on
/// their own. `hidden` holds the live hidden rows the filters keep, and `ranked` the rows
/// headers rank by when a filter drops some; `trees` pairs each listed profile (`None` when
/// one is shown) with its groups.
pub fn append_hidden_section(
    items: &mut Vec<Item>,
    hidden: &[Instance],
    ranked: Option<&[Instance]>,
    trees: &[(Option<&str>, &GroupTree)],
    collapsed: bool,
    sort: SortOrder,
) {
    if hidden.is_empty() && trees.iter().all(|(_, t)| t.hidden_roots().is_empty()) {
        return;
    }
    items.push(Item::Group {
        path: HIDDEN_SECTION_PATH.to_string(),
        name: HIDDEN_SECTION_NAME.to_string(),
        depth: 0,
        collapsed,
        session_count: hidden.len(),
        profile: None,
        archived_at: None,
    });
    if collapsed {
        return;
    }
    let pinned = pinned_workspaces(hidden);
    let order = RowOrder {
        sort,
        pinned: &pinned,
        hidden_section: true,
    };
    let members: Vec<(Vec<Instance>, Option<Vec<Instance>>)> = trees
        .iter()
        .map(|(profile, _)| {
            let own = |rows: &[Instance]| -> Vec<Instance> {
                let own = |i: &&Instance| profile.is_none_or(|p| i.source_profile == p);
                rows.iter().filter(own).cloned().collect()
            };
            (own(hidden), ranked.map(own))
        })
        .collect();
    let mut roots: Vec<(Option<&str>, &Group, &[Instance], &[Instance])> = Vec::new();
    for ((profile, tree), (members, ranked)) in trees.iter().zip(&members) {
        let ranked = ranked.as_ref().unwrap_or(members);
        roots.extend(
            tree.hidden_roots()
                .into_iter()
                .map(|g| (*profile, g, &members[..], &ranked[..])),
        );
    }
    sort_groups(
        &mut roots,
        sort,
        |(_, g, ..)| &g.name,
        |(_, g, _, ranked)| header_time(&g.path, ranked, sort),
    );
    for (profile, root, members, ranked) in roots {
        flatten_group(root, members, ranked, items, 1, order, profile);
    }
    let by_group = |i: &Instance| {
        trees
            .iter()
            .filter(|(p, _)| p.is_none_or(|p| i.source_profile == p))
            .any(|(_, tree)| tree.hides_group(&i.group_path))
    };
    let mut loose: Vec<&Instance> = hidden.iter().filter(|i| !by_group(i)).collect();
    sort_sessions(&mut loose, order);
    items.extend(loose.into_iter().map(|inst| Item::Session {
        id: inst.id.clone(),
        depth: 1,
    }));
}

pub fn append_archived_section(items: &mut Vec<Item>, instances: &[Instance], collapsed: bool) {
    let archived: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.is_archived() && !i.is_trashed())
        .collect();
    append_section(
        items,
        archived,
        ARCHIVED_SECTION_PATH,
        ARCHIVED_SECTION_NAME,
        collapsed,
        |i| i.archived_at,
    );
}

pub fn append_trash_section(items: &mut Vec<Item>, instances: &[Instance], collapsed: bool) {
    let trashed: Vec<&Instance> = instances.iter().filter(|i| i.is_trashed()).collect();
    append_section(
        items,
        trashed,
        TRASH_SECTION_PATH,
        TRASH_SECTION_NAME,
        collapsed,
        |i| i.trashed_at,
    );
}

pub fn append_archived_section_by_project(
    items: &mut Vec<Item>,
    instances: &[Instance],
    section_collapsed: bool,
    project_collapsed: &HashMap<String, bool>,
) {
    let archived: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.is_archived() && !i.is_trashed())
        .collect();
    if archived.is_empty() {
        return;
    }

    items.push(Item::Group {
        path: ARCHIVED_SECTION_PATH.to_string(),
        name: ARCHIVED_SECTION_NAME.to_string(),
        depth: 0,
        collapsed: section_collapsed,
        session_count: archived.len(),
        profile: None,
        archived_at: None,
    });

    if section_collapsed {
        return;
    }

    let mut by_project: HashMap<String, Vec<&Instance>> = HashMap::new();
    for inst in archived {
        by_project
            .entry(inst.group_path.clone())
            .or_default()
            .push(inst);
    }

    let mut buckets: Vec<(String, Vec<&Instance>)> = by_project.into_iter().collect();
    sort_archived_project_buckets(&mut buckets);

    for (project_name, mut sessions) in buckets {
        sessions.sort_by(|a, b| {
            b.archived_at
                .cmp(&a.archived_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let sub_path = archived_project_sub_path(&project_name);
        let sub_collapsed = project_collapsed.get(&sub_path).copied().unwrap_or(false);
        items.push(Item::Group {
            path: sub_path,
            name: project_group_display_name(&project_name).to_string(),
            depth: 1,
            collapsed: sub_collapsed,
            session_count: sessions.len(),
            profile: None,
            archived_at: None,
        });
        if sub_collapsed {
            continue;
        }
        for inst in sessions {
            items.push(Item::Session {
                id: inst.id.clone(),
                depth: 2,
            });
        }
    }
}

/// Archived project sub-folders, most recently archived first under every sort. Ties fall
/// back to the name, since the buckets arrive in `HashMap` order.
fn sort_archived_project_buckets(buckets: &mut [(String, Vec<&Instance>)]) {
    buckets.sort_by_cached_key(|(name, sessions)| {
        let newest = sessions
            .iter()
            .filter_map(|i| i.archived_at)
            .max()
            .unwrap_or(Timestamp::MIN);
        (Reverse(newest), name.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Duration;

    fn inst(title: &str, group: &str) -> Instance {
        let mut inst = Instance::new(title, &format!("/tmp/{title}"));
        inst.group_path = group.to_string();
        inst
    }

    fn group_names(items: &[Item]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Group { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    fn session_titles<'a>(items: &[Item], instances: &'a [Instance]) -> Vec<&'a str> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Session { id, .. } => instances
                    .iter()
                    .find(|inst| &inst.id == id)
                    .map(|inst| inst.title.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tree_creation_mutation_and_insertion_order() {
        let instances = vec![
            inst("test1", "work"),
            inst("test2", "work/frontend"),
            inst("test3", "personal"),
        ];
        let mut tree = GroupTree::new_with_groups(&instances, &[]);
        for path in ["work", "work/frontend", "personal"] {
            assert!(tree.group_exists(path), "{path}");
        }
        assert!(!tree.group_exists("nonexistent"));
        let roots: Vec<_> = tree.get_roots().iter().map(|g| g.name.as_str()).collect();
        assert_eq!(roots, ["work", "personal"]);

        tree.create_group("a/b/c");
        assert!(tree.group_exists("a") && tree.group_exists("a/b") && tree.group_exists("a/b/c"));
        tree.delete_group("work");
        assert!(!tree.group_exists("work") && !tree.group_exists("work/frontend"));
        tree.toggle_collapsed("nonexistent");

        let names = |tree: &GroupTree| -> Vec<String> {
            tree.get_all_groups().into_iter().map(|g| g.name).collect()
        };
        let instances = vec![inst("a", "alpha"), inst("b", "beta"), inst("g", "gamma")];
        let mut tree = GroupTree::new_with_groups(&instances, &[]);
        tree.delete_group("beta");
        tree.create_group("zeta");
        assert_eq!(names(&tree), ["alpha", "gamma", "zeta"]);

        let existing = [Group::new("gamma", "gamma"), Group::new("alpha", "alpha")];
        assert_eq!(
            names(&GroupTree::new_with_groups(&[], &existing)),
            ["gamma", "alpha"]
        );
    }

    #[test]
    fn rename_group() {
        let instances = vec![
            inst("test1", "work"),
            inst("test2", "work/frontend"),
            inst("test3", "existing"),
        ];
        let mut tree = GroupTree::new_with_groups(&instances, &[]);
        tree.rename_group("work", "work");
        tree.rename_group("work", "");
        assert!(tree.group_exists("work"), "same or empty target is a no-op");

        tree.rename_group("work", "projects");
        assert!(!tree.group_exists("work") && !tree.group_exists("work/frontend"));
        assert!(tree.group_exists("projects/frontend"));
        assert_eq!(tree.groups_by_path["projects"].name, "projects");

        tree.rename_group("projects", "existing");
        assert!(!tree.group_exists("projects") && tree.group_exists("existing"));

        tree.rename_group("existing", "team/apps");
        assert_eq!(tree.roots.len(), 1, "a missing parent is made");
        assert_eq!(tree.roots[0].children[0].path, "team/apps");
    }

    #[test]
    fn name_sorts_apply_to_groups_and_sessions() {
        // Each row is a day newer than the one before it.
        let aged = |rows: &[(&str, &str)]| -> Vec<Instance> {
            let count = rows.len() as i64;
            rows.iter()
                .enumerate()
                .map(|(at, (title, group))| {
                    let mut row = inst(title, group);
                    row.created_at = Timestamp::now() - Duration::days(count - at as i64);
                    row
                })
                .collect()
        };
        let groups = aged(&[("z", "zebra"), ("a", "apple"), ("m", "Mango")]);
        let tree = GroupTree::new_with_groups(&groups, &[]);
        let nested = aged(&[("p", "parent"), ("z", "parent/zeta"), ("a", "parent/alpha")]);
        let nested_tree = GroupTree::new_with_groups(&nested, &[]);
        for (order, want_groups, want_children) in [
            (
                SortOrder::Custom,
                ["zebra", "apple", "Mango"],
                ["zeta", "alpha"],
            ),
            (
                SortOrder::Name,
                ["apple", "Mango", "zebra"],
                ["alpha", "zeta"],
            ),
            (
                SortOrder::Newest,
                ["Mango", "apple", "zebra"],
                ["alpha", "zeta"],
            ),
        ] {
            let items = flatten_tree(&tree, &groups, &groups, order);
            assert_eq!(group_names(&items), want_groups, "{order:?}");
            let items = flatten_tree(&nested_tree, &nested, &nested, order);
            assert_eq!(group_names(&items)[1..], want_children, "{order:?}");
        }

        for group in ["", "work"] {
            let sessions = vec![
                inst("Mango", group),
                inst("Apple", group),
                inst("Zebra", group),
            ];
            let tree = GroupTree::new_with_groups(&sessions, &[]);
            let items = flatten_tree(&tree, &sessions, &sessions, SortOrder::Name);
            assert_eq!(
                session_titles(&items, &sessions),
                ["Apple", "Mango", "Zebra"],
                "{group:?}"
            );
        }
    }

    #[test]
    fn pin_archive_snooze_interactions() {
        let mut inst = inst("t", "");
        inst.archive();
        inst.pin();
        assert!(
            inst.is_pinned() && !inst.is_archived(),
            "pin clears archive"
        );
        inst.snooze(30);
        assert!(!inst.is_pinned(), "snooze clears pin");
        inst.pin();
        assert!(!inst.is_snoozed(), "pin clears snooze");

        inst.snooze(30);
        inst.archived_at = Some(Timestamp::now());
        inst.touch_last_accessed();
        assert!(
            !inst.is_archived() && !inst.is_snoozed(),
            "interaction wakes the session"
        );
        assert!(inst.last_accessed_at.is_some());

        inst.status = crate::session::Status::Waiting;
        inst.pin();
        inst.hide();
        assert!(!inst.is_pinned(), "hide clears pin");
        inst.touch_last_accessed();
        assert!(inst.is_hidden(), "use does not unhide");
        assert!(!inst.is_dismissed() && inst.needs_you());
        assert!(inst.counts_toward_plugin_session_cap());
        inst.archive();
        assert!(inst.is_hidden(), "archive keeps the mark");
        inst.pin();
        assert!(!inst.is_hidden(), "pin clears hide");
    }

    /// A move steps over the siblings listed in the other section, which keep their slots.
    #[test]
    fn a_group_moves_only_among_siblings_in_its_section() {
        let groups = ["one", "old", "two", "older"].map(|p| Group::new(p, p));
        let mut tree = GroupTree::new_with_groups(&[], &groups);
        tree.set_hidden("old", true);
        tree.set_hidden("older", true);
        let order = |tree: &GroupTree| -> Vec<String> {
            tree.get_all_groups().into_iter().map(|g| g.path).collect()
        };
        assert!(tree.move_group("one", 1, None));
        assert_eq!(order(&tree), ["two", "old", "one", "older"]);
        assert!(!tree.move_group("one", 1, None), "the last listed group");
        assert!(tree.move_group("older", -1, None));
        assert_eq!(order(&tree), ["two", "older", "one", "old"]);
    }

    /// A hidden group leaves the main flow with every session under it, one made after the
    /// hide included, and heads the Hidden section above the rows hidden on their own.
    #[test]
    fn hidden_groups_and_sessions_list_in_the_hidden_section() {
        let mut rows = vec![
            inst("kept", "work"),
            inst("old", "work/old"),
            inst("alone", "work"),
            inst("later", "work/old/new"),
        ];
        rows[2].hide();
        let mut tree = GroupTree::new_with_groups(&rows, &[]);
        tree.set_hidden("work/old", true);
        let (hidden, shown): (Vec<Instance>, Vec<Instance>) = rows
            .into_iter()
            .partition(|i| i.is_hidden() || tree.hides_group(&i.group_path));
        let mut items = flatten_tree(&tree, &shown, &shown, SortOrder::Name);
        assert_eq!(group_names(&items), ["work"]);
        assert_eq!(session_titles(&items, &shown), ["kept"]);

        let start = items.len();
        let trees = [(None, &tree)];
        append_hidden_section(&mut items, &hidden, None, &trees, true, SortOrder::Name);
        assert_eq!(group_names(&items[start..]), ["Hidden"], "folded");
        items.truncate(start);
        append_hidden_section(&mut items, &hidden, None, &trees, false, SortOrder::Name);
        assert_eq!(group_names(&items[start..]), ["Hidden", "old", "new"]);
        assert_eq!(
            session_titles(&items[start..], &hidden),
            ["old", "later", "alone"]
        );

        // Unhiding the group the Daemon names must show the session, so it names the topmost.
        tree.set_hidden("work/old/new", true);
        let groups = tree.get_all_groups();
        assert_eq!(hiding_group("work/old/new", &groups), Some("work/old"));
        assert_eq!(hiding_group("work", &groups), None);
    }

    /// Two profiles can hide a group of the same path; each ranks by its own sessions.
    #[test]
    fn hidden_groups_rank_by_their_own_profile() {
        let mut rows = [inst("older", "work"), inst("newer", "work")];
        for (row, profile) in rows.iter_mut().zip(["alpha", "beta"]) {
            row.source_profile = profile.into();
        }
        rows[0].created_at = rows[1].created_at - Duration::hours(1);
        rows[0].last_accessed_at = Some(rows[0].created_at);
        rows[1].last_accessed_at = Some(rows[1].created_at);
        let trees = ["alpha", "beta"].map(|profile| {
            let own = rows.iter().find(|row| row.source_profile == profile);
            let mut tree = GroupTree::new_with_groups(std::slice::from_ref(own.unwrap()), &[]);
            tree.set_hidden("work", true);
            (Some(profile), tree)
        });
        let trees = [(trees[0].0, &trees[0].1), (trees[1].0, &trees[1].1)];
        for sort in [SortOrder::Newest, SortOrder::LastActivity] {
            let mut items = Vec::new();
            append_hidden_section(&mut items, &rows, None, &trees, false, sort);
            assert_eq!(
                session_titles(&items, &rows),
                ["newer", "older"],
                "{sort:?}"
            );
        }
    }
}
