//! Who owns a Session row's `Starting` during a Retry. `server::acp_events` starts and settles
//! the attempts.

#[cfg(any(test, debug_assertions))]
pub mod retry_test_gate;

/// Host-only journal events that cannot change Retry status or its startup diagnostic.
pub fn neutral_after_retry_failure(
    event: &crate::acp::state::Event,
    metadata: &crate::acp::event_sender::EventMetadata,
) -> bool {
    use crate::acp::event_sender::EventMetadata;
    use crate::acp::state::Event;

    matches!(
        event,
        Event::ConversationSummary { .. }
            | Event::PromptHandoffFailed { .. }
            | Event::SessionNotice { key: None, .. }
    ) && *metadata == EventMetadata::host(event)
}

/// The Retry attempt that owns a row's `Starting`, by session id; a frame that settles the row
/// removes its entry. Never held across an await. Order: `instances`, then the supervisor's
/// `workers`, then this map; a session's seq counter may be held when this map is taken
/// ([`StartupErrorClaim`]), so nothing takes a counter while holding it. `retired_through` is
/// read before this map is locked.
pub type RetryStarting = std::sync::Mutex<std::collections::HashMap<String, RetryAttempt>>;

/// A failed attempt's right to publish its startup error, checked at allocation and delivery.
/// Watermarks are read under the owner lock, so the error is either allocated below a later
/// attempt's watermark or not at all.
#[derive(Clone)]
pub struct StartupErrorClaim {
    pub owners: std::sync::Arc<RetryStarting>,
    pub id: String,
    pub attempt: u64,
}

impl StartupErrorClaim {
    /// The owner lock, while this attempt still owns an unsettled row.
    pub(crate) fn owned(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, std::collections::HashMap<String, RetryAttempt>>> {
        #[cfg(any(test, debug_assertions))]
        retry_test_gate::BlockingGate::wait(&format!("{}#claim", self.id));
        self.delivery_owner()
    }

    /// Recheck after the queue wait, not while submitting to the writer.
    /// The caller must not acquire the sequence counter or rows under this lock.
    pub(crate) fn delivery_owner(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, std::collections::HashMap<String, RetryAttempt>>> {
        let owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        if !owners
            .get(&self.id)
            .is_some_and(|owner| owner.attempt == self.attempt && !owner.rolled_back)
        {
            return None;
        }
        Some(owners)
    }
}

/// Carries a Retry claim into the supervisor and its publication result back out.
pub struct RetryStartupReport {
    pub(crate) claim: StartupErrorClaim,
    pub(crate) origin: RetryOrigin,
    pub publication: RetryStartupPublication,
}

impl RetryStartupReport {
    pub fn new(claim: StartupErrorClaim, origin: RetryOrigin) -> Self {
        Self {
            claim,
            origin,
            publication: RetryStartupPublication::NotReported,
        }
    }
}

/// The startup journal result, independent of the original launch error.
#[derive(Default)]
pub enum RetryStartupPublication {
    /// No claimed startup publication was needed or reached.
    #[default]
    NotReported,
    /// The report lock failed without revoking the current attempt.
    Unavailable,
    /// The row, claim or counter refused publication.
    Rejected,
    /// No acknowledged primary. The frontier fences any acknowledged detail.
    Unacknowledged {
        seq: u64,
        life: u64,
        detail: Option<Box<crate::acp::state::Event>>,
    },
    /// A receipt for projection of both the row's status and the start-error cache.
    Stored {
        seq: u64,
        life: u64,
        event: Box<crate::acp::state::Event>,
        detail: Option<Box<crate::acp::state::Event>>,
    },
}

/// Identity of the resumed row. A durable Stop or a different Session cannot
/// inherit a prior quiet rollback's Retry origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRowIdentity {
    created_at: crate::time::Timestamp,
    generation: u64,
    profile: String,
}

impl RetryRowIdentity {
    pub fn of(row: &crate::session::Instance) -> Self {
        Self {
            created_at: row.created_at,
            generation: row.lifecycle_generation,
            profile: row.source_profile.clone(),
        }
    }

    pub fn matches(&self, row: &crate::session::Instance) -> bool {
        self.created_at == row.created_at
            && self.generation == row.lifecycle_generation
            && self.profile == row.source_profile
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryAttempt {
    pub attempt: u64,
    /// The latest event seq when the attempt began: frames at or below it are a retired worker's.
    pub watermark: u64,
    /// The launch's epoch, once admitted: once its worker is installed, the attempt can no
    /// longer roll back. `None` while a resumed stop's sandbox is still being prepared.
    pub epoch: Option<u64>,
    /// The status the first attempt started from; a takeover keeps it.
    pub origin: RetryOrigin,
    /// The attempt's launch failed and its rollback restored the Error. Kept until the new worker
    /// reports past its cutoff, since its startup error can arrive after the rollback.
    pub rolled_back: bool,
    /// Row identity when Starting is armed; only a quiet rollback that actually restores
    /// its own Idle becomes eligible to carry ResumedStop to the next Retry.
    pub resumed_row: Option<RetryRowIdentity>,
    pub restored_idle: bool,
}

#[cfg(any(test, debug_assertions))]
impl RetryAttempt {
    pub fn is_rolled_back(&self) -> bool {
        self.rolled_back
    }

    /// Marks `id`'s attempt rolled back, keeping its epoch and watermark.
    pub fn mark_rolled_back_for_test(retry_starting: &RetryStarting, id: &str) {
        retry_starting
            .lock()
            .unwrap()
            .get_mut(id)
            .expect("a Retry owns the row")
            .rolled_back = true;
    }

    pub fn rolled_back_for_test() -> Self {
        Self {
            attempt: 0,
            watermark: 0,
            epoch: None,
            origin: RetryOrigin::Error,
            rolled_back: true,
            resumed_row: None,
            restored_idle: false,
        }
    }
}

impl RetryAttempt {
    pub fn matches_resumed_row(&self, row: &crate::session::Instance) -> bool {
        self.origin == RetryOrigin::ResumedStop && self.matches_retry_row(row)
    }

    pub fn matches_retry_row(&self, row: &crate::session::Instance) -> bool {
        !row.is_idle_dormant()
            && self
                .resumed_row
                .as_ref()
                .is_some_and(|identity| identity.matches(row))
    }

    pub fn was_resumed_idle(&self, row: &crate::session::Instance) -> bool {
        self.rolled_back
            && self.restored_idle
            && row.status == crate::session::Status::Idle
            && self.matches_resumed_row(row)
    }

    /// The seq through which frames are a retired worker's: the watermark, or past what this
    /// attempt's install published for the worker it replaced (cancelled requests, detached
    /// background work). `retired` is the supervisor's `retired_through` for the session.
    pub fn retired_through(&self, retired: Option<(u64, u64)>) -> u64 {
        match retired {
            Some((epoch, seq)) if Some(epoch) == self.epoch => self.watermark.max(seq),
            _ => self.watermark,
        }
    }
}

/// The status a Retry starts from, which decides what a failed launch leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOrigin {
    Error,
    /// A `Stopped` row that `resume_structured_stop` saved `Idle`.
    ResumedStop,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Instance, Status};

    #[test]
    fn resumed_retry_origin_requires_its_row_identity_and_keeps_retirement_cutoff() {
        let mut row = Instance::new("retry-6640", "/tmp/retry-6640");
        row.status = Status::Starting;
        row.source_profile = "default".into();
        let mut owner = RetryAttempt {
            attempt: 1,
            watermark: 10,
            epoch: Some(7),
            origin: RetryOrigin::ResumedStop,
            rolled_back: false,
            resumed_row: Some(RetryRowIdentity::of(&row)),
            restored_idle: false,
        };
        assert!(owner.matches_resumed_row(&row));
        assert!(!owner.was_resumed_idle(&row));
        row.status = Status::Idle;
        owner.rolled_back = true;
        assert!(!owner.was_resumed_idle(&row));
        owner.restored_idle = true;
        assert!(owner.was_resumed_idle(&row));

        let mut replacement = row.clone();
        replacement.lifecycle_generation += 1;
        assert!(!owner.matches_resumed_row(&replacement));
        assert!(!owner.was_resumed_idle(&replacement));
        let mut replacement = row.clone();
        replacement.source_profile = "other".into();
        assert!(!owner.was_resumed_idle(&replacement));
        let mut replacement = row.clone();
        replacement.created_at = crate::time::Timestamp::from_unix_secs(0).unwrap();
        assert!(!owner.was_resumed_idle(&replacement));
        row.mark_idle_dormant();
        assert!(!owner.was_resumed_idle(&row));

        assert_eq!(owner.retired_through(Some((7, 13))), 13);
        assert_eq!(owner.retired_through(Some((8, 13))), 10);
    }
}
