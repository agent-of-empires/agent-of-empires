//! When a Session counts as unused (CONTEXT.md **Unused**). This is what its stored row can
//! tell; `server::unused` adds what only the Daemon sees, such as an open view.

use std::collections::HashSet;

use super::{Instance, Status};
use crate::time::{Duration, Timestamp};

/// Unused this long, a Session is marked.
pub const MARK_AFTER: Duration = Duration::days(3);
/// Unused this long, "Mark and archive" archives it.
pub const ARCHIVE_AFTER: Duration = Duration::days(7);

impl Instance {
    pub fn restart_unused_count(&mut self) {
        self.unused_reset_at = Some(Timestamp::now());
    }

    /// Where the count of unused days starts: the last use, or a later restart. A snooze that
    /// ran out is still on the row and marks its own end.
    pub fn unused_count_start(&self) -> Timestamp {
        let restarts = [self.unused_reset_at, self.snoozed_until];
        let last_use = self.last_activity_at();
        restarts.into_iter().flatten().fold(last_use, Ord::max)
    }

    /// The start of the count, or `None` while the row itself shows the Session in use or kept.
    /// A pin keeps every Session of its workspace, as it lifts them all: `pinned` comes from
    /// [`super::pinned_workspaces`].
    pub fn unused_since(&self, pinned: &HashSet<String>) -> Option<Timestamp> {
        let kept = !matches!(self.shown_status(), Status::Idle | Status::Stopped)
            || self.is_dismissed()
            || self.is_hidden()
            || self.pending_initial_turn.is_some()
            || !self.queued_prompts.is_empty()
            || !self.scheduled_prompts.is_empty()
            || self.needs_you()
            || pinned.contains(&self.workspace_id());
        (!kept).then(|| self.unused_count_start())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unused_row() -> Instance {
        let mut row = Instance::new("unused", "/tmp/unused");
        row.created_at = Timestamp::now() - Duration::days(10);
        row
    }

    fn since(row: &Instance) -> Option<Timestamp> {
        row.unused_since(&HashSet::new())
    }

    #[test]
    fn counts_from_the_last_use_unless_the_row_is_kept() {
        let row = unused_row();
        assert_eq!(since(&row), Some(row.created_at));
        let pinned = HashSet::from([row.workspace_id()]);
        assert_eq!(row.unused_since(&pinned), None, "its workspace is pinned");

        let kept: [(&str, fn(&mut Instance)); 7] = [
            ("running", |row| row.status = Status::Running),
            ("waiting", |row| row.status = Status::Waiting),
            ("in error", |row| row.status = Status::Error),
            ("a shell stored as Idle", |row| row.tool = "shell".into()),
            ("hidden", |row| row.hide()),
            ("unread", |row| row.mark_unread()),
            ("scheduled message", |row| {
                let later = r#"[{"id":"1","text":"check"}]"#;
                row.scheduled_prompts = serde_json::from_str(later).unwrap();
            }),
        ];
        for (name, keep) in kept {
            let mut row = row.clone();
            keep(&mut row);
            assert_eq!(since(&row), None, "{name}");
        }
    }

    #[test]
    fn the_end_of_what_kept_a_session_restarts_its_count() {
        let mut row = unused_row();
        row.snoozed_until = Some(Timestamp::now() - Duration::days(4));
        assert_eq!(since(&row), row.snoozed_until, "snooze that ran out");

        let restarts: [(&str, fn(&mut Instance)); 4] = [
            ("snooze ended early", |row| row.unsnooze()),
            ("unarchive", |row| {
                row.archive();
                row.unarchive();
            }),
            ("restore", |row| {
                row.trash();
                row.untrash();
            }),
            ("short pin", |row| {
                row.pin();
                row.unpin();
            }),
        ];
        let (before, last_use) = (Timestamp::now(), row.last_activity_at());
        for (name, restart) in restarts {
            let mut row = row.clone();
            restart(&mut row);
            assert!(since(&row) >= Some(before), "{name}");
            assert_eq!(row.last_activity_at(), last_use, "{name} is not a use");
        }
    }
}
