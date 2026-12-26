//! When a Session counts as unused (CONTEXT.md **Unused**). This is what its stored row can
//! tell; `server::unused` adds what only the Daemon sees, such as an open view.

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
    pub fn unused_since(&self) -> Option<Timestamp> {
        let kept = !matches!(self.shown_status(), Status::Idle | Status::Stopped)
            || self.is_dismissed()
            || self.is_pinned()
            || self.is_hidden()
            || self.pending_initial_turn.is_some()
            || !self.queued_prompts.is_empty()
            || !self.scheduled_prompts.is_empty()
            || self.needs_you();
        (!kept).then(|| self.unused_count_start())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_from_the_last_use_unless_the_row_is_kept() {
        let ago = |days| Timestamp::now() - Duration::days(days);
        let used = ago(10);
        let mut row = Instance::new("unused", "/tmp/unused");
        row.created_at = used;
        assert_eq!(row.unused_since(), Some(used));

        let kept: [(&str, fn(&mut Instance)); 8] = [
            ("running", |row| row.status = Status::Running),
            ("waiting", |row| row.status = Status::Waiting),
            ("in error", |row| row.status = Status::Error),
            ("a shell stored as Idle", |row| row.tool = "shell".into()),
            ("pinned", |row| row.pin()),
            ("hidden", |row| row.hide()),
            ("unread", |row| row.mark_unread()),
            ("scheduled message", |row| {
                row.scheduled_prompts = vec![crate::session::ScheduledPrompt {
                    id: "later".into(),
                    text: "check".into(),
                    due_at: None,
                    delivery_started: false,
                    delivery_attempt: None,
                }]
            }),
        ];
        for (name, keep) in kept {
            let mut row = row.clone();
            keep(&mut row);
            assert_eq!(row.unused_since(), None, "{name}");
        }

        row.snoozed_until = Some(ago(4));
        assert_eq!(row.unused_since(), row.snoozed_until, "snooze that ran out");

        let restarts: [(&str, fn(&mut Instance)); 3] = [
            ("snooze ended early", |row| row.unsnooze()),
            ("unarchive", |row| {
                row.archive();
                row.unarchive();
            }),
            ("restore", |row| {
                row.trash();
                row.untrash();
            }),
        ];
        for (name, restart) in restarts {
            let mut row = row.clone();
            restart(&mut row);
            assert!(row.unused_since() > Some(ago(1)), "{name}");
            assert_eq!(row.last_activity_at(), used, "{name} is not a use");
        }
    }
}
