//! A committed change of a Session's status.

use super::Status;
use crate::time::Timestamp;

/// Process-local ordering shared by committed changes and publication starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PublicationFence(u64);

impl PublicationFence {
    pub fn capture() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// Committed status transitions consumed by push, callbacks and plugin workers.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusChange {
    pub instance_id: String,
    pub instance_title: String,
    /// The session's effective profile when the change was published, so an async consumer can
    /// still scope it after the row is gone.
    pub effective_profile: String,
    pub old: Status,
    pub new: Status,
    pub at: Timestamp,
    /// Commit fence used to share publications across status consumers.
    pub publication_fence: PublicationFence,
    /// Puts back the status a failed Retry's `Starting` replaced, rather than reporting a new one.
    pub restores_prior: bool,
    /// Corrects a status persisted before this daemon booted rather than reporting a live move,
    /// so push, callbacks and sound cues skip it.
    pub boot_seed: bool,
}

impl StatusChange {
    /// Only `server::push::publish_new_failure` sends a change that moves nothing; it is for push alone.
    pub fn rearms_error(&self) -> bool {
        self.old == self.new
    }

    /// An Idle entered from Stopped (a resume) or Starting (a launch reaching its prompt, or a
    /// cancelled Retry's rollback) ended no turn, so it is no idle cue.
    pub fn resumes_a_stop(&self) -> bool {
        self.new == Status::Idle && matches!(self.old, Status::Stopped | Status::Starting)
    }
}
