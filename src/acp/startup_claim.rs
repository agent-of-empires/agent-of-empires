//! Who owns a Session row's `Starting` during a Retry. `server::acp_events` starts and settles
//! the attempts.

#[cfg(any(test, debug_assertions))]
pub mod retry_test_gate;

/// The Retry attempt that owns a row's `Starting`, by session id; a frame that settles the row
/// removes its entry. Never held across an await. Order: `instances`, then the supervisor's
/// `workers`, then this map; a session's seq counter may be held when this map is taken
/// ([`StartupErrorClaim`]), so nothing takes a counter while holding it. `retired_through` is
/// read before this map is locked.
pub type RetryStarting = std::sync::Mutex<std::collections::HashMap<String, RetryAttempt>>;

/// A failed attempt's right to publish its startup error, re-checked when its seq is allocated.
/// Watermarks are read under the owner lock, so the error is either allocated below a later
/// attempt's watermark or not at all.
pub struct StartupErrorClaim<'a> {
    pub owners: &'a RetryStarting,
    pub id: &'a str,
    pub attempt: u64,
}

impl StartupErrorClaim<'_> {
    /// The owner lock, while this attempt still owns an unsettled row.
    pub(crate) fn owned(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, std::collections::HashMap<String, RetryAttempt>>> {
        #[cfg(any(test, debug_assertions))]
        retry_test_gate::BlockingGate::wait(&format!("{}#claim", self.id));
        let owners = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        if !owners
            .get(self.id)
            .is_some_and(|owner| owner.attempt == self.attempt && !owner.rolled_back)
        {
            return None;
        }
        Some(owners)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAttempt {
    pub attempt: u64,
    /// The latest event seq when the attempt began: frames at or below it are a retired worker's.
    pub watermark: u64,
    /// The launch's epoch, once admitted: once its worker is installed, the attempt can no
    /// longer roll back. `None` while a resumed stop's sandbox is still being prepared.
    pub epoch: Option<u64>,
    /// The status the first attempt started from; a takeover keeps it.
    pub origin: RetryOrigin,
    /// Row generation of a resumed stop, before or after launch admission. Only a quiet
    /// rollback of that same row can carry this origin into its next preparation.
    pub resumed_stop_generation: Option<u64>,
    /// The attempt's launch failed and its rollback restored the Error. Kept until the new worker
    /// reports past its cutoff, since its startup error can arrive after the rollback.
    pub rolled_back: bool,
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
            resumed_stop_generation: None,
            rolled_back: true,
        }
    }
}

impl RetryAttempt {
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
