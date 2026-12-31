//! A Session's state in a word and its color, for every place that shows it.

use std::time::Duration;

use ratatui::style::Color;

use crate::session::{Instance, Status};
use crate::time::Timestamp;
use crate::tui::styles::Theme;

/// The color of a Session's status, resolved once a theme is at hand.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StatusColor {
    status: Status,
    is_dormant: bool,
    idle_age: Option<Duration>,
    idle_decay_window: Duration,
}

impl StatusColor {
    pub fn of(inst: &Instance, idle_decay_window: Duration) -> Self {
        Self {
            status: inst.status,
            is_dormant: inst.is_shown_dormant(),
            idle_age: inst.idle_age(),
            idle_decay_window,
        }
    }

    pub fn on(self, theme: &Theme) -> Color {
        if self.is_dormant {
            return theme.dormant();
        }
        match self.status {
            Status::Running => theme.running,
            Status::Waiting | Status::Unknown | Status::Deleting => theme.waiting,
            Status::Idle => theme.idle_color_at_age(self.idle_age, self.idle_decay_window),
            Status::Stopped | Status::Starting => theme.dimmed,
            Status::Error => theme.error,
            Status::Creating => theme.accent,
        }
    }
}

/// A Session's state for the end of a list row.
#[derive(Debug, Clone, Copy)]
pub struct SessionState {
    pub text: &'static str,
    /// Since when, where that is known.
    pub at: Option<Timestamp>,
    /// `None` for a Session that was put away.
    color: Option<StatusColor>,
}

impl SessionState {
    /// The words of `sessionStateText` in the web dashboard, except that Deleting also shows on a
    /// Session that was put away: Stop and Delete do nothing for it.
    pub fn of(inst: &Instance, idle_decay_window: Duration) -> Self {
        let put_away = |text, at| Self {
            text,
            at,
            color: None,
        };
        if inst.status != Status::Deleting {
            if inst.is_trashed() {
                return put_away("In Trash", inst.trashed_at);
            }
            if inst.is_archived() {
                return put_away("Archived", inst.archived_at);
            }
            if inst.is_snoozed() {
                return put_away("Snoozed", None);
            }
        }
        let is_idle = inst.status == Status::Idle && !inst.is_shown_dormant();
        let text = match inst.status {
            _ if inst.is_shown_dormant() => "Dormant",
            Status::Running => "Running",
            Status::Waiting => "Waiting",
            Status::Idle => "Idle",
            Status::Unknown => "Unknown",
            Status::Stopped => "Stopped",
            Status::Error => "Error",
            Status::Starting => "Starting",
            Status::Deleting => "Deleting…",
            Status::Creating => "Creating",
        };
        Self {
            text,
            at: inst.idle_entered_at.filter(|_| is_idle),
            color: Some(StatusColor::of(inst, idle_decay_window)),
        }
    }

    pub fn color(&self, theme: &Theme) -> Color {
        self.color.map_or(theme.dimmed, |color| color.on(theme))
    }
}
