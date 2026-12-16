//! The sidebar's Status, Agent and Project filter, the picks the web sidebar offers in its Filter
//! menu.
//!
//! Picks within one section combine with OR, and an empty section keeps every row, so an
//! unfiltered list has no test to run.

use std::collections::BTreeSet;
use std::path::Path;

use super::bindings::{self, ActionId};
use super::{HomeView, SessionFilterDialog, ViewMode};
use crate::session::projects::{canonical_key, repo_label};
use crate::session::{Instance, Status};

/// Statuses in the filter's order, as the web sidebar lists them.
pub(super) const MENU_STATUSES: [Status; 9] = [
    Status::Waiting,
    Status::Running,
    Status::Idle,
    Status::Error,
    Status::Starting,
    Status::Stopped,
    Status::Unknown,
    Status::Creating,
    Status::Deleting,
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::tui) struct SessionsFilter {
    pub(in crate::tui) statuses: Vec<Status>,
    pub(in crate::tui) agents: BTreeSet<String>,
    /// Repository paths, as `Instance::repo_path` reports them.
    pub(in crate::tui) projects: BTreeSet<String>,
}

impl SessionsFilter {
    pub(in crate::tui) fn is_active(&self) -> bool {
        !self.statuses.is_empty() || !self.agents.is_empty() || !self.projects.is_empty()
    }

    /// A row passes when each section it does not leave empty carries it: its Status, its Agent
    /// and its Repository are all picked, or their section is empty.
    pub(in crate::tui) fn keeps(&self, inst: &Instance) -> bool {
        (self.statuses.is_empty() || self.statuses.contains(&inst.status))
            && (self.agents.is_empty() || self.agents.contains(&inst.tool))
            && (self.projects.is_empty() || self.projects.contains(inst.repo_path()))
    }

    pub(in crate::tui) fn clear(&mut self) {
        self.statuses.clear();
        self.agents.clear();
        self.projects.clear();
    }
}

/// Rows per Status, Agent and Repository, for the dialog's counts and its rows.
#[derive(Debug, Clone, Default)]
pub(in crate::tui) struct FilterCounts {
    /// In `MENU_STATUSES` order, without the statuses no row carries.
    pub(in crate::tui) statuses: Vec<(Status, usize)>,
    /// By displayed Agent name, keyed by the row's `tool`.
    pub(in crate::tui) agents: Vec<(String, String, usize)>,
    /// By displayed Repository name, keyed by its path.
    pub(in crate::tui) projects: Vec<(String, String, usize)>,
}

impl FilterCounts {
    /// The counts over `rows`, as the web counts the rows above its footer whatever else is on.
    pub(in crate::tui) fn of<'a>(
        rows: impl IntoIterator<Item = &'a Instance>,
        registered: &[crate::session::Project],
    ) -> Self {
        let mut statuses = [0usize; MENU_STATUSES.len()];
        let mut agents: Vec<(String, String, usize)> = Vec::new();
        let mut projects: Vec<(String, String, usize)> = Vec::new();
        for inst in rows {
            if let Some(at) = MENU_STATUSES.iter().position(|s| *s == inst.status) {
                statuses[at] += 1;
            }
            bump_group(&mut agents, agent_label(&inst.tool), inst.tool.clone());
            bump_group(&mut projects, String::new(), inst.repo_path().to_string());
        }
        let labels = project_labels(&projects, registered);
        for ((label, _, _), named) in projects.iter_mut().zip(labels) {
            *label = named;
        }
        let statuses = MENU_STATUSES
            .into_iter()
            .zip(statuses)
            .filter(|(_, count)| *count > 0)
            .collect();
        sort_by_label(&mut agents);
        sort_by_label(&mut projects);
        Self {
            statuses,
            agents,
            projects,
        }
    }
}

/// Count one more row under `key`, labelled `label`, adding it on its first row.
pub(super) fn bump_group(groups: &mut Vec<(String, String, usize)>, label: String, key: String) {
    match groups.iter_mut().find(|(_, k, _)| *k == key) {
        Some((_, _, count)) => *count += 1,
        None => groups.push((label, key, 1)),
    }
}

/// Order by label, ignoring case, then by key so equal labels keep a stable order.
pub(super) fn sort_by_label(groups: &mut [(String, String, usize)]) {
    groups.sort_by(|(a, key_a, _), (b, key_b, _)| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then(key_a.cmp(key_b))
    });
}

/// Label each Repository path by its registered Project's name, else its folder, and add the
/// parent folder when two paths would read alike, as the web sidebar's `projectLabeller` does.
fn project_labels(
    groups: &[(String, String, usize)],
    registered: &[crate::session::Project],
) -> Vec<String> {
    let name = |path: &str| {
        registered
            .iter()
            .find(|p| canonical_key(p.path.as_str()) == canonical_key(path))
            .map_or_else(|| repo_label(path), |p| p.name.clone())
    };
    let labels: Vec<String> = groups.iter().map(|(_, path, _)| name(path)).collect();
    groups
        .iter()
        .enumerate()
        .map(|(at, (_, path, _))| {
            let label = &labels[at];
            let collides = labels.iter().filter(|other| *other == label).count() > 1;
            match (collides, parent_folder(path)) {
                (true, Some(parent)) => format!("{label} ({parent})"),
                _ => label.clone(),
            }
        })
        .collect()
}

/// The folder above a path, for telling two same-named Repositories apart.
fn parent_folder(path: &str) -> Option<String> {
    Path::new(path.trim_end_matches('/'))
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
}

/// The Agent's display name, else its `tool` as written.
pub(super) fn agent_label(tool: &str) -> String {
    crate::agents::labels_for(tool)
        .map(|(label, _)| label)
        .unwrap_or_else(|| tool.to_string())
}

impl HomeView {
    /// Open the filter dialog over the counts of the rows the other filters leave.
    pub(super) fn open_session_filter(&mut self) {
        let counts = FilterCounts::of(
            self.instances_other_filters_keep().iter(),
            &self.registered_projects,
        );
        self.session_filter_dialog = Some(SessionFilterDialog::new(
            self.sessions_filter.clone(),
            counts,
        ));
    }

    /// Copy the dialog's picks into the list's filter and rebuild the rows when they changed.
    pub(super) fn sync_session_filter(&mut self) {
        let Some(dialog) = &self.session_filter_dialog else {
            return;
        };
        let picked = dialog.filter().clone();
        if picked == self.sessions_filter {
            return;
        }
        self.sessions_filter = picked;
        // The picks the user just chose hide the selected row, as turning on needs-you does.
        self.sessions_filter_kept = None;
        self.rebuild_flat_items_keeping_cursor();
        self.update_selected();
    }

    /// Clear every pick from the list, as `c` in the dialog does.
    pub(super) fn clear_session_filter(&mut self) {
        if !self.sessions_filter.is_active() {
            return;
        }
        self.sessions_filter.clear();
        self.sessions_filter_kept = None;
        self.rebuild_flat_items_keeping_cursor();
        self.update_selected();
        self.flash_status("Showing every session");
    }

    /// Close the dialog, keeping the picks, and say what stayed on.
    pub(super) fn close_session_filter(&mut self) {
        self.session_filter_dialog = None;
        self.flash_status(self.filter_kept_hint());
    }

    fn filter_kept_hint(&self) -> String {
        if !self.sessions_filter.is_active() {
            return "Showing every session".to_string();
        }
        let change = bindings::label(ActionId::SessionFilter, self.strict_hotkeys);
        let clear = bindings::label(ActionId::ClearSessionFilter, self.strict_hotkeys);
        let mut hint = String::from("Filters kept");
        if change.is_empty() {
            hint.push_str("; open Filter from the command palette to change or clear");
        } else {
            hint.push_str(&format!("; {change} to change"));
            if matches!(self.view_mode, ViewMode::Terminal) || clear.is_empty() {
                hint.push_str("; c in the dialog to clear");
            } else {
                hint.push_str(&format!("; {clear} to clear"));
            }
        }
        hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_section_keeps_every_row_while_empty_and_or_combines_picks() {
        use crate::session::Status;

        let mut running = Instance::new("running", "/tmp/a");
        running.status = Status::Running;
        running.tool = "claude".to_string();
        let mut idle = Instance::new("idle", "/tmp/b");
        idle.status = Status::Idle;
        idle.tool = "codex".to_string();

        let empty = SessionsFilter::default();
        assert!(!empty.is_active());
        assert!(empty.keeps(&running) && empty.keeps(&idle));

        let mut filter = SessionsFilter {
            statuses: vec![Status::Running],
            agents: BTreeSet::new(),
            projects: BTreeSet::new(),
        };
        assert!(filter.is_active());
        assert!(filter.keeps(&running));
        assert!(!filter.keeps(&idle), "an unpicked Status drops the row");

        filter.agents.insert("codex".to_string());
        assert!(
            !filter.keeps(&idle),
            "picks across sections combine with AND"
        );

        filter.statuses.push(Status::Idle);
        assert!(
            filter.keeps(&idle),
            "picks within a section combine with OR"
        );
        assert!(!filter.keeps(&running), "the Agent pick still applies");

        filter.projects.insert("/tmp/a".to_string());
        assert!(
            !filter.keeps(&running),
            "the Agent pick still refuses the running row"
        );
        filter.agents.clear();
        assert!(filter.keeps(&running), "the Repository pick admits it now");
        assert!(
            !filter.keeps(&idle),
            "the Repository pick refuses the idle row"
        );

        filter.clear();
        assert_eq!(filter, SessionsFilter::default());
    }

    #[test]
    fn counts_list_statuses_in_menu_order_and_name_agents_by_display_name() {
        use crate::session::Status;

        let mut waiting = Instance::new("waiting", "/tmp/a");
        waiting.status = Status::Waiting;
        waiting.tool = "claude".to_string();
        let mut idle = Instance::new("idle", "/tmp/b");
        idle.status = Status::Idle;
        idle.tool = "claude".to_string();
        let mut running = Instance::new("running", "/tmp/c");
        running.status = Status::Running;
        running.tool = "codex".to_string();

        let counts = FilterCounts::of([&waiting, &idle, &running], &[]);
        assert_eq!(
            counts.statuses,
            vec![
                (Status::Waiting, 1),
                (Status::Running, 1),
                (Status::Idle, 1)
            ],
            "menu order, without the statuses no row carries"
        );
        assert_eq!(
            counts
                .agents
                .iter()
                .map(|(label, tool, count)| (label.as_str(), tool.as_str(), *count))
                .collect::<Vec<_>>(),
            vec![("Claude Code", "claude", 2), ("Codex", "codex", 1)]
        );
        assert_eq!(
            counts
                .projects
                .iter()
                .map(|(label, path, count)| (label.as_str(), path.as_str(), *count))
                .collect::<Vec<_>>(),
            vec![("a", "/tmp/a", 1), ("b", "/tmp/b", 1), ("c", "/tmp/c", 1)]
        );
    }

    #[test]
    fn repositories_with_one_folder_name_show_their_parent_and_a_registered_name_wins() {
        let one = Instance::new("one", "/a/api");
        let two = Instance::new("two", "/b/api");
        let counts = FilterCounts::of([&one, &two], &[]);
        assert_eq!(
            counts
                .projects
                .iter()
                .map(|(label, path, _)| (label.as_str(), path.as_str()))
                .collect::<Vec<_>>(),
            vec![("api (a)", "/a/api"), ("api (b)", "/b/api")]
        );

        let registered = crate::session::Project::new(
            "Payments",
            "/b/api",
            crate::session::ProjectScope::Global,
        );
        let other = Instance::new("other", "/c/payments");
        let counts = FilterCounts::of([&two, &other], &[registered]);
        assert_eq!(
            counts
                .projects
                .iter()
                .map(|(label, path, _)| (label.as_str(), path.as_str()))
                .collect::<Vec<_>>(),
            vec![("Payments", "/b/api"), ("payments", "/c/payments")]
        );
    }
}
