//! The live turn of one worker, so a cancel or stop can name the turn it means.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::acp::state::TurnIdentity;

/// What a conditional cancel did, as seen by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// `session/cancel` was sent to the turn.
    Requested,
    /// The turn was already being cancelled or stopped; nothing was sent.
    Cancelling,
    /// No turn was running, so an unconditional cancel ended the stale UI turn.
    CancelledIdle,
    /// The named turn is not the current one; nothing was sent or emitted.
    Stale,
}

/// A claim on the live turn: whether the caller may act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelClaim {
    Proceed,
    /// Another cancel or a stop already owns the turn.
    InProgress,
    Stale,
}

impl CancelClaim {
    /// The reply for a claim that must not act, `None` when it may proceed.
    pub(super) fn refusal(self) -> Option<CancelOutcome> {
        match self {
            Self::Proceed => None,
            Self::InProgress => Some(CancelOutcome::Cancelling),
            Self::Stale => Some(CancelOutcome::Stale),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Active,
    Cancelling,
    Stopping,
}

/// Shared by every connection of a session, so a reattach keeps counting.
pub struct TurnTracker {
    generation: AtomicU64,
    next_ordinal: AtomicU64,
    live: Mutex<Option<(TurnIdentity, Phase)>>,
}

impl Default for TurnTracker {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            // Clock-seeded so a restarted daemon never reuses a past ordinal of the same worker.
            next_ordinal: AtomicU64::new(crate::time::Timestamp::now().as_millis().max(0) as u64),
            live: Mutex::new(None),
        }
    }
}

impl TurnTracker {
    pub(crate) fn set_generation(&self, generation: u64) {
        self.generation.store(generation, Ordering::Relaxed);
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Option<(TurnIdentity, Phase)>> {
        self.live.lock().expect("turn tracker mutex poisoned")
    }

    /// Starts a turn, replacing any turn still recorded as live.
    pub(super) fn begin(&self) -> TurnIdentity {
        let identity = TurnIdentity {
            generation: self.generation.load(Ordering::Relaxed),
            ordinal: self.next_ordinal.fetch_add(1, Ordering::Relaxed),
        };
        *self.live() = Some((identity, Phase::Active));
        identity
    }

    pub(super) fn current(&self) -> Option<TurnIdentity> {
        self.live().map(|(identity, _)| identity)
    }

    /// Decides a cancel before any side effect. `None` is the unconditional
    /// cancel: it always proceeds.
    pub fn begin_cancel(&self, expected: Option<TurnIdentity>) -> CancelClaim {
        let mut live = self.live();
        let Some(expected) = expected else {
            if let Some((_, phase @ Phase::Active)) = live.as_mut() {
                *phase = Phase::Cancelling;
            }
            return CancelClaim::Proceed;
        };
        match live.as_mut() {
            Some((identity, phase)) if *identity == expected => match phase {
                Phase::Active => {
                    *phase = Phase::Cancelling;
                    CancelClaim::Proceed
                }
                Phase::Cancelling | Phase::Stopping => CancelClaim::InProgress,
            },
            _ => CancelClaim::Stale,
        }
    }

    /// Claims the turn for a stop: `Proceed` only for the first claimant of
    /// `expected`, which must still be the live turn.
    pub fn claim_stop(&self, expected: TurnIdentity) -> CancelClaim {
        match self.live().as_mut() {
            Some((identity, phase)) if *identity == expected => match phase {
                Phase::Stopping => CancelClaim::InProgress,
                Phase::Active | Phase::Cancelling => {
                    *phase = Phase::Stopping;
                    CancelClaim::Proceed
                }
            },
            _ => CancelClaim::Stale,
        }
    }

    /// Clears the live turn only when it is still `identity`, so a late
    /// terminal never ends a newer turn.
    pub(super) fn end(&self, identity: Option<TurnIdentity>) {
        let mut live = self.live();
        if identity.is_some() && live.map(|(current, _)| current) == identity {
            *live = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> TurnTracker {
        let tracker = TurnTracker::default();
        tracker.set_generation(7);
        tracker
    }

    #[test]
    fn begin_numbers_turns_within_the_generation() {
        let tracker = tracker();
        let (first, second) = (tracker.begin(), tracker.begin());
        assert_eq!(first.generation, 7);
        assert!(second.ordinal > first.ordinal);
        assert_eq!(tracker.current(), Some(second));
    }

    #[test]
    fn conditional_cancel_matches_only_the_live_turn() {
        let tracker = tracker();
        assert_eq!(tracker.begin_cancel(None), CancelClaim::Proceed);
        let old = tracker.begin();
        let live = tracker.begin();
        assert_eq!(tracker.begin_cancel(Some(old)), CancelClaim::Stale);
        assert_eq!(tracker.begin_cancel(Some(live)), CancelClaim::Proceed);
        assert_eq!(tracker.begin_cancel(Some(live)), CancelClaim::InProgress);
        // An unconditional cancel always proceeds, whatever the phase.
        assert_eq!(tracker.begin_cancel(None), CancelClaim::Proceed);
    }

    #[test]
    fn an_unconditional_cancel_marks_the_turn_cancelling() {
        let tracker = tracker();
        let live = tracker.begin();
        assert_eq!(tracker.begin_cancel(None), CancelClaim::Proceed);
        assert_eq!(tracker.begin_cancel(Some(live)), CancelClaim::InProgress);
    }

    #[test]
    fn a_stop_is_claimed_once_and_blocks_a_later_cancel() {
        let tracker = tracker();
        let live = tracker.begin();
        assert_eq!(tracker.claim_stop(live), CancelClaim::Proceed);
        assert_eq!(tracker.claim_stop(live), CancelClaim::InProgress);
        assert_eq!(tracker.begin_cancel(Some(live)), CancelClaim::InProgress);
        let other = TurnIdentity {
            ordinal: live.ordinal + 1,
            ..live
        };
        assert_eq!(tracker.claim_stop(other), CancelClaim::Stale);
    }

    #[test]
    fn a_stop_can_follow_a_cancel() {
        let tracker = tracker();
        let live = tracker.begin();
        assert_eq!(tracker.begin_cancel(Some(live)), CancelClaim::Proceed);
        assert_eq!(tracker.claim_stop(live), CancelClaim::Proceed);
    }

    #[test]
    fn end_clears_only_the_turn_it_names() {
        let tracker = tracker();
        let old = tracker.begin();
        let newer = tracker.begin();
        tracker.end(Some(old));
        assert_eq!(tracker.current(), Some(newer));
        tracker.end(None);
        assert_eq!(tracker.current(), Some(newer));
        tracker.end(Some(newer));
        assert_eq!(tracker.current(), None);
        assert_eq!(tracker.begin_cancel(Some(newer)), CancelClaim::Stale);
    }
}
