//! A Watch: a Session's standing request to be woken when other Sessions enter a status.

use serde::{Deserialize, Serialize};

use super::Status;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FireMode {
    /// Fires on every matching transition until the watch is removed.
    #[default]
    Every,
    /// Fires once per target; the watch ends after every target fired.
    Each,
    /// Fires on the first matching transition of any target, then ends.
    First,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchTarget {
    pub session_id: String,
    /// The status this watch last evaluated for the target; `None` until it has seen one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_acted: Option<Status>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusWatch {
    pub id: u64,
    pub statuses: Vec<Status>,
    #[serde(default)]
    pub fire: FireMode,
    pub targets: Vec<WatchTarget>,
}

impl StatusWatch {
    pub const MAX_TARGETS: usize = 50;
    pub const MAX_PER_WATCHER: usize = 100;

    /// Whether `status` may be watched; the transient and terminal bookkeeping statuses may not.
    pub fn watchable(status: Status) -> bool {
        matches!(
            status,
            Status::Running
                | Status::Waiting
                | Status::Idle
                | Status::Error
                | Status::Stopped
                | Status::Starting
        )
    }
}
