//! Expiring leases: a dead proxy's holds drain on their own.

use super::{LeaseKind, LeaseOp, LeaseVerb, RunState};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// More simultaneous leases than any real agent holds; a larger table is a
/// contract violation. Explicit and derived leases share it, and so do the
/// derived leases that lapsed and are not yet reported.
pub const MAX_LEASES: usize = 256;

/// Bounds retained recovery identifiers as well as the handoff frame.
pub(crate) const MAX_RECOVERY_ID_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("lease table is full ({MAX_LEASES})")]
pub struct LeaseTableFull;

/// Leases derived from a background task or workflow run live apart from
/// explicit ones, so an id cannot collide across them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseNamespace {
    Explicit,
    BackgroundTask,
    WorkflowRun,
}

type Key = (LeaseNamespace, String);

#[derive(Debug)]
struct HeldLease {
    kind: LeaseKind,
    deadline: i64,
}

/// Time is injected as epoch milliseconds so expiry is testable.
#[derive(Debug, Default)]
pub struct LeaseTable {
    held: Mutex<HashMap<Key, HeldLease>>,
    /// Derived leases that expired and are not yet reported by `drain_expired`.
    /// Always locked after `held`.
    lapsed: Mutex<Vec<Key>>,
    /// Work observed without taking a lease. Locked after `held`, before `wakeup_only`.
    untaken_work: Mutex<UntakenWork>,
    /// Explicit leases that cover only a pending wakeup. Kept past expiry, so a
    /// late renewal is not taken for work. Always locked after `held`.
    wakeup_only: Mutex<WakeupMarks>,
}

#[derive(Debug, Default)]
struct WakeupMarks {
    short: HashSet<String>,
    /// A separate MAX_LEASES cap costs at most 8 KiB of digests, excluding table
    /// overhead, and cannot displace marks eligible for runner handoff.
    long: HashSet<[u8; 32]>,
}

impl WakeupMarks {
    fn digest(id: &str) -> [u8; 32] {
        Sha256::digest(id.as_bytes()).into()
    }

    fn contains(&self, id: &str) -> bool {
        if id.len() <= MAX_RECOVERY_ID_BYTES {
            self.short.contains(id)
        } else {
            !self.long.is_empty() && self.long.contains(&Self::digest(id))
        }
    }

    fn remove(&mut self, id: &str) {
        if id.len() <= MAX_RECOVERY_ID_BYTES {
            self.short.remove(id);
        } else if !self.long.is_empty() {
            self.long.remove(&Self::digest(id));
        }
    }

    fn insert_long(&mut self, id: &str, held: &HashMap<Key, HeldLease>) {
        let digest = Self::digest(id);
        if self.long.len() >= MAX_LEASES && !self.long.contains(&digest) {
            let held_digests: HashSet<_> = held
                .keys()
                .filter(|(ns, id)| {
                    *ns == LeaseNamespace::Explicit && id.len() > MAX_RECOVERY_ID_BYTES
                })
                .map(|(_, id)| Self::digest(id))
                .collect();
            // The new digest belongs to a held lease, so at least one mark is stale.
            let Some(stale) = self.long.difference(&held_digests).next().copied() else {
                return;
            };
            self.long.remove(&stale);
        }
        self.long.insert(digest);
    }
}

#[derive(Debug, Default)]
struct UntakenWork {
    /// Classification evidence only; these times never contribute a hold.
    until: HashMap<String, i64>,
    /// Latest possible expiry of work ids not retained individually.
    overflow_until: Option<i64>,
}

impl UntakenWork {
    fn expire(&mut self, now_ms: i64) {
        self.until.retain(|_, until| *until > now_ms);
        if self.overflow_until.is_some_and(|until| until <= now_ms) {
            self.overflow_until = None;
        }
    }

    fn extend_overflow(&mut self, until: i64) {
        if let Some(overflow) = &mut self.overflow_until {
            *overflow = (*overflow).max(until);
        }
    }
}

/// The lease op a `started` or `ended` frame derives: `started` acquires or
/// renews a task lease for `ttl_ms`; `ended` releases it.
pub fn derived_op(id: &str, state: RunState, ttl_ms: Option<u64>) -> LeaseOp {
    LeaseOp {
        id: id.to_string(),
        kind: LeaseKind::Task,
        op: match state {
            RunState::Started => LeaseVerb::Acquire,
            RunState::Ended => LeaseVerb::Release,
        },
        ttl_ms,
    }
}

impl LeaseTable {
    /// Applies the ops of one frame together: all, or none when the new keys do
    /// not fit beside the held leases and the unreported lapses. Returns per op
    /// whether its id was held, lapsed and not yet reported, or observed as work
    /// in an untaken frame. A renew of an unknown or expired id
    /// re-acquires it: the renew can race the expiry.
    pub fn apply_all(
        &self,
        ops: &[(LeaseNamespace, LeaseOp)],
        now_ms: i64,
    ) -> Result<Vec<bool>, LeaseTableFull> {
        let mut held = self.held.lock().expect("lease table mutex poisoned");
        let mut lapsed = self.lapsed.lock().expect("lease table mutex poisoned");
        let mut untaken_work = self
            .untaken_work
            .lock()
            .expect("lease table mutex poisoned");
        let mut wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        Self::expire(&mut held, &mut lapsed, now_ms);
        untaken_work.expire(now_ms);
        let mut added = HashSet::new();
        let mut freed = HashSet::new();
        for (ns, op) in ops {
            let key = (*ns, op.id.clone());
            match op.op {
                LeaseVerb::Release if held.contains_key(&key) || lapsed.contains(&key) => {
                    freed.insert(key);
                }
                LeaseVerb::Acquire | LeaseVerb::Renew
                    if !held.contains_key(&key) && !lapsed.contains(&key) =>
                {
                    added.insert(key);
                }
                _ => {}
            }
        }
        if held.len() + lapsed.len() + added.len() - freed.len() > MAX_LEASES {
            return Err(LeaseTableFull);
        }
        let mut open = Vec::with_capacity(ops.len());
        for (ns, op) in ops {
            let key = (*ns, op.id.clone());
            let observed_work =
                *ns == LeaseNamespace::Explicit && untaken_work.until.remove(&op.id).is_some();
            let was_open = held.contains_key(&key) || lapsed.contains(&key) || observed_work;
            open.push(was_open);
            match op.op {
                LeaseVerb::Release => {
                    if *ns == LeaseNamespace::Explicit {
                        wakeup_only.remove(&op.id);
                    }
                    lapsed.retain(|k| *k != key);
                    held.remove(&key);
                }
                LeaseVerb::Acquire | LeaseVerb::Renew => {
                    // The frame itself reports this id's state, so a lapse is stale.
                    lapsed.retain(|k| *k != key);
                    let ttl = op.ttl_ms.unwrap_or(0).min(i64::MAX as u64) as i64;
                    let until = now_ms.saturating_add(ttl);
                    if *ns == LeaseNamespace::Explicit && !was_open && !wakeup_only.contains(&op.id)
                    {
                        untaken_work.extend_overflow(until);
                    }
                    let lease = held.entry(key).or_insert(HeldLease {
                        kind: op.kind,
                        deadline: until,
                    });
                    lease.kind = op.kind;
                    lease.deadline = until;
                }
            }
        }
        Ok(open)
    }

    fn expire(held: &mut HashMap<Key, HeldLease>, lapsed: &mut Vec<Key>, now_ms: i64) {
        held.retain(|key, lease| {
            let live = lease.deadline > now_ms;
            if !live && key.0 != LeaseNamespace::Explicit {
                lapsed.push(key.clone());
            }
            live
        });
    }

    /// Derived leases that expired without an `ended`, each reported once.
    pub fn drain_expired(&self, now_ms: i64) -> Vec<(LeaseNamespace, String)> {
        let mut held = self.held.lock().expect("lease table mutex poisoned");
        let mut lapsed = self.lapsed.lock().expect("lease table mutex poisoned");
        Self::expire(&mut held, &mut lapsed, now_ms);
        std::mem::take(&mut *lapsed)
    }

    /// Drops every lease and returns the derived ones still open: held, or
    /// lapsed and not yet reported.
    pub fn clear(&self) -> Vec<(LeaseNamespace, String)> {
        let mut held = self.held.lock().expect("lease table mutex poisoned");
        let mut lapsed = self.lapsed.lock().expect("lease table mutex poisoned");
        *self
            .untaken_work
            .lock()
            .expect("lease table mutex poisoned") = Default::default();
        let mut wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        wakeup_only.short.clear();
        wakeup_only.long.clear();
        let mut open = std::mem::take(&mut *lapsed);
        open.extend(held.drain().map(|(key, _)| key));
        open.retain(|(ns, _)| *ns != LeaseNamespace::Explicit);
        open
    }

    /// Records that an explicit lease was first acquired for a wakeup. At the
    /// bound, the mark of a lease no longer held makes room.
    fn mark_wakeup_only(&self, id: &str) {
        let held = self.held.lock().expect("lease table mutex poisoned");
        let untaken_work = self
            .untaken_work
            .lock()
            .expect("lease table mutex poisoned");
        if untaken_work.overflow_until.is_some() || untaken_work.until.contains_key(id) {
            return;
        }
        let mut wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        if id.len() > MAX_RECOVERY_ID_BYTES {
            if held
                .keys()
                .any(|(ns, held_id)| *ns == LeaseNamespace::Explicit && held_id == id)
            {
                wakeup_only.insert_long(id, &held);
            }
            return;
        }
        let short = &mut wakeup_only.short;
        if short.contains(id) {
            return;
        }
        if short.len() >= MAX_LEASES {
            let stale = short
                .iter()
                .find(|mark| !held.contains_key(&(LeaseNamespace::Explicit, (*mark).clone())))
                .cloned();
            let Some(stale) = stale else {
                return;
            };
            short.remove(&stale);
        }
        short.insert(id.to_string());
    }

    /// Marks an explicit lease first acquired on a frame carrying `wakeup`; one
    /// already open keeps what it covers.
    pub(crate) fn classify(&self, lease: &LeaseOp, wakeup: bool, was_open: bool) {
        if wakeup && !was_open && lease.op != LeaseVerb::Release {
            self.mark_wakeup_only(&lease.id);
        }
    }

    /// Keeps the mark current for a frame whose lease is not taken.
    pub(crate) fn classify_untaken(&self, lease: &LeaseOp, wakeup: bool, now_ms: i64) {
        let long = lease.id.len() > MAX_RECOVERY_ID_BYTES;
        // Untaken long IDs can clear an existing mark but add no evidence.
        if long && lease.op != LeaseVerb::Release {
            return;
        }
        let held = self.held.lock().expect("lease table mutex poisoned");
        let live = if long {
            held.iter().any(|((ns, id), held)| {
                *ns == LeaseNamespace::Explicit && id == &lease.id && held.deadline > now_ms
            })
        } else {
            held.get(&(LeaseNamespace::Explicit, lease.id.clone()))
                .is_some_and(|lease| lease.deadline > now_ms)
        };
        if live {
            return;
        }
        let mut work = self
            .untaken_work
            .lock()
            .expect("lease table mutex poisoned");
        work.expire(now_ms);
        let mut wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        if lease.op == LeaseVerb::Release {
            work.until.remove(&lease.id);
            wakeup_only.remove(&lease.id);
        } else {
            let ttl = lease.ttl_ms.unwrap_or(0).min(i64::MAX as u64) as i64;
            let until = now_ms.saturating_add(ttl);
            let observed_work = work.until.contains_key(&lease.id);
            let known_wakeup = wakeup_only.contains(&lease.id);
            if !observed_work && !known_wakeup {
                work.extend_overflow(until);
            }
            if observed_work || (!wakeup && !known_wakeup) {
                if work.until.len() < MAX_LEASES || observed_work {
                    work.until.insert(lease.id.clone(), until);
                } else {
                    work.overflow_until = Some(work.overflow_until.unwrap_or(until).max(until));
                }
            } else {
                drop(wakeup_only);
                drop(work);
                drop(held);
                self.classify(lease, wakeup, false);
            }
        }
    }

    pub(crate) fn wakeup_only_ids(&self) -> Vec<String> {
        let wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        wakeup_only.short.iter().cloned().collect()
    }

    /// Takes over the marks a runner kept. Acquires no lease and sets no deadline.
    pub(crate) fn restore_wakeup_only(&self, ids: Vec<String>) {
        let mut wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        for id in ids
            .into_iter()
            .filter(|id| id.len() <= MAX_RECOVERY_ID_BYTES)
            .take(MAX_LEASES)
        {
            if wakeup_only.short.len() == MAX_LEASES {
                break;
            }
            wakeup_only.short.insert(id);
        }
    }

    fn live_besides_wakeups(&self, now_ms: i64, counts: impl Fn(LeaseKind) -> bool) -> bool {
        let held = self.held.lock().expect("lease table mutex poisoned");
        let wakeup_only = self.wakeup_only.lock().expect("lease table mutex poisoned");
        held.iter().any(|((ns, id), lease)| {
            lease.deadline > now_ms
                && counts(lease.kind)
                && !(*ns == LeaseNamespace::Explicit && wakeup_only.contains(id))
        })
    }

    /// Any lease but a wakeup-only one: what refuses a conversation reset.
    pub fn holds_reset(&self, now_ms: i64) -> bool {
        self.live_besides_wakeups(now_ms, |_| true)
    }

    /// [`Self::working`] without the wakeup-only leases.
    pub fn working_besides_wakeups(&self, now_ms: i64) -> bool {
        self.live_besides_wakeups(now_ms, |kind| kind != LeaseKind::Compaction)
    }

    pub fn live(&self, kind: LeaseKind, now_ms: i64) -> bool {
        self.held
            .lock()
            .expect("lease table mutex poisoned")
            .values()
            .any(|lease| lease.kind == kind && lease.deadline > now_ms)
    }

    /// A busy or task lease: the agent is still working with no frames.
    pub fn working(&self, now_ms: i64) -> bool {
        self.live(LeaseKind::Busy, now_ms) || self.live(LeaseKind::Task, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(id: &str, kind: LeaseKind, verb: LeaseVerb, ttl_ms: Option<u64>) -> LeaseOp {
        LeaseOp {
            id: id.into(),
            kind,
            op: verb,
            ttl_ms,
        }
    }

    fn apply(t: &LeaseTable, op: &LeaseOp, now_ms: i64) -> Result<(), LeaseTableFull> {
        let ops = [(LeaseNamespace::Explicit, op.clone())];
        t.apply_all(&ops, now_ms).map(|_| ())
    }

    #[test]
    fn a_restored_wakeup_mark_holds_nothing_of_its_own_and_ends_on_release() {
        let t = LeaseTable::default();
        t.restore_wakeup_only(vec!["wake".into()]);
        assert!(!t.working(0), "restoring acquires nothing");
        let renew = op("wake", LeaseKind::Task, LeaseVerb::Renew, Some(10));
        apply(&t, &renew, 100).unwrap();
        assert!(t.working(100) && !t.holds_reset(100));
        assert!(!t.working(200), "no deadline is restored");
        apply(&t, &renew, 200).unwrap();
        assert!(!t.holds_reset(200), "a late renewal is still wakeup-only");
        t.classify_untaken(
            &op("wake", LeaseKind::Task, LeaseVerb::Release, None),
            false,
            200,
        );
        assert!(
            !t.holds_reset(200),
            "a release not taken keeps the held mark"
        );
        let release = op("wake", LeaseKind::Task, LeaseVerb::Release, None);
        apply(&t, &release, 300).unwrap();
        apply(&t, &renew, 300).unwrap();
        assert!(
            t.holds_reset(300),
            "the id is ordinary work after a release"
        );

        // Frames that take no lease still end and start a mark.
        t.restore_wakeup_only(vec!["late".into()]);
        let release = op("late", LeaseKind::Task, LeaseVerb::Release, None);
        t.classify_untaken(&release, false, 400);
        assert!(t.wakeup_only_ids().is_empty());
        let late = op("late", LeaseKind::Task, LeaseVerb::Renew, Some(10));
        t.classify_untaken(&late, true, 400);
        assert_eq!(t.wakeup_only_ids(), ["late"]);
        let long = "x".repeat(MAX_RECOVERY_ID_BYTES + 1);
        let acquire = op(&long, LeaseKind::Task, LeaseVerb::Acquire, Some(10));
        apply(&t, &acquire, 400).unwrap();
        t.classify(&acquire, true, false);
        assert_eq!(t.wakeup_only_ids(), ["late"], "too long to hand over");
    }

    #[test]
    fn untaken_work_keeps_its_classification_without_a_hold() {
        let t = LeaseTable::default();
        let acquire = op("work", LeaseKind::Task, LeaseVerb::Acquire, Some(10));
        let renew = op("work", LeaseKind::Task, LeaseVerb::Renew, Some(10));
        t.classify_untaken(&acquire, false, 100);
        t.classify_untaken(&renew, true, 105);
        assert!(t.wakeup_only_ids().is_empty());
        assert!(!t.working(105), "classification grants no lease");

        let ops = [(LeaseNamespace::Explicit, renew.clone())];
        let was_open = t.apply_all(&ops, 106).unwrap();
        t.classify(&renew, true, was_open[0]);
        assert!(t.wakeup_only_ids().is_empty());
        t.classify_untaken(&renew, true, 110);
        assert!(t.working(115));
        assert!(
            !t.working(116),
            "an untaken renewal does not extend the hold"
        );
    }

    #[test]
    fn untaken_work_evidence_ends_without_changing_lease_expiry() {
        for end in ["release", "expiry", "reset"] {
            let t = LeaseTable::default();
            let work = op("w", LeaseKind::Task, LeaseVerb::Acquire, Some(10));
            t.classify_untaken(&work, false, 100);
            match end {
                "release" => t.classify_untaken(
                    &op("w", LeaseKind::Task, LeaseVerb::Release, None),
                    false,
                    105,
                ),
                "expiry" => {}
                "reset" => {
                    t.clear();
                }
                _ => unreachable!(),
            }
            let now = if end == "expiry" { 110 } else { 105 };
            t.classify_untaken(&work, true, now);
            assert_eq!(t.wakeup_only_ids(), ["w"], "{end}");
            assert!(!t.working(now), "classification grants no lease");
        }
    }

    #[test]
    fn overflow_evidence_expires_after_its_latest_renewal() {
        for (renew_admitted, admitted) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let t = LeaseTable::default();
            for id in 0..=MAX_LEASES {
                t.classify_untaken(
                    &op(
                        &id.to_string(),
                        LeaseKind::Task,
                        LeaseVerb::Acquire,
                        Some(10),
                    ),
                    false,
                    100,
                );
            }
            let renew = op(
                &MAX_LEASES.to_string(),
                LeaseKind::Task,
                LeaseVerb::Renew,
                Some(20),
            );
            if renew_admitted {
                let was_open = t
                    .apply_all(&[(LeaseNamespace::Explicit, renew.clone())], 109)
                    .unwrap();
                t.classify(&renew, true, was_open[0]);
            } else {
                t.classify_untaken(&renew, true, 109);
            }
            t.classify_untaken(
                &op("tail", LeaseKind::Task, LeaseVerb::Acquire, Some(1)),
                false,
                109,
            );
            let wake = op("wake", LeaseKind::Task, LeaseVerb::Acquire, Some(1));
            t.classify_untaken(&wake, true, 128);
            assert!(
                t.wakeup_only_ids().is_empty(),
                "overflow renewal is still live"
            );
            if admitted {
                let was_open = t
                    .apply_all(&[(LeaseNamespace::Explicit, wake.clone())], 129)
                    .unwrap();
                t.classify(&wake, true, was_open[0]);
            } else {
                t.classify_untaken(&wake, true, 129);
            }
            assert_eq!(t.wakeup_only_ids(), ["wake"], "admitted={admitted}");
            assert!(!t.working(130), "classification extends no held deadline");
        }
    }

    #[test]
    fn known_wakeup_renewal_does_not_extend_overflow() {
        for (admitted, id) in [
            (false, "wake".to_string()),
            (true, "wake".to_string()),
            (false, "x".repeat(MAX_RECOVERY_ID_BYTES + 1)),
            (true, "x".repeat(MAX_RECOVERY_ID_BYTES + 1)),
        ] {
            let t = LeaseTable::default();
            let acquire = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(5));
            apply(&t, &acquire, 100).unwrap();
            t.classify(&acquire, true, false);
            for i in 0..=MAX_LEASES {
                let work = op(
                    &i.to_string(),
                    LeaseKind::Task,
                    LeaseVerb::Acquire,
                    Some(10),
                );
                t.classify_untaken(&work, false, 100);
            }
            let renew = op(&id, LeaseKind::Task, LeaseVerb::Renew, Some(20));
            if admitted {
                apply(&t, &renew, 109).unwrap();
            } else {
                t.classify_untaken(&renew, false, 109);
            }
            let fresh = op("fresh", LeaseKind::Task, LeaseVerb::Acquire, Some(10));
            t.classify_untaken(&fresh, true, 110);
            assert!(
                t.wakeup_only_ids().iter().any(|id| id == "fresh"),
                "id length={}, admitted={admitted}",
                id.len()
            );
        }
    }

    #[test]
    fn a_late_plain_long_wakeup_renewal_still_allows_clear() {
        let t = LeaseTable::default();
        let id = "é".repeat(MAX_RECOVERY_ID_BYTES / 2 + 1);
        let acquire = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(10));
        apply(&t, &acquire, 100).unwrap();
        t.classify(&acquire, true, false);
        assert!(t.working(109) && !t.holds_reset(109));
        assert!(t.drain_expired(110).is_empty());
        assert!(!t.working(110));

        let renew = op(&id, LeaseKind::Task, LeaseVerb::Renew, Some(10));
        let was_open = t
            .apply_all(&[(LeaseNamespace::Explicit, renew.clone())], 120)
            .unwrap()[0];
        t.classify(&renew, false, was_open);
        assert!(t.working(129), "a renewal still holds the watchdogs");
        assert!(!t.holds_reset(129), "the lease does not refuse /clear");
        assert!(!t.working_besides_wakeups(129));
        assert!(!t.working(130));
        assert!(t.wakeup_only_ids().is_empty(), "no runner handoff");
    }

    #[test]
    fn long_wakeup_marks_end_on_admitted_release_or_reset() {
        for reset in [false, true] {
            let t = LeaseTable::default();
            let id = "x".repeat(MAX_RECOVERY_ID_BYTES + 1);
            let acquire = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(10));
            apply(&t, &acquire, 100).unwrap();
            t.classify(&acquire, true, false);
            t.drain_expired(110);
            if reset {
                t.clear();
            } else {
                let release = op(&id, LeaseKind::Task, LeaseVerb::Release, None);
                apply(&t, &release, 110).unwrap();
            }
            let renew = op(&id, LeaseKind::Task, LeaseVerb::Renew, Some(10));
            apply(&t, &renew, 111).unwrap();
            assert!(t.holds_reset(111), "reset={reset}: the id now covers work");
        }
    }

    #[test]
    fn recovery_identifiers_are_bounded_before_retention() {
        for (id, retained) in [
            ("é".repeat(MAX_RECOVERY_ID_BYTES / 2 + 1), false),
            ("x".repeat(MAX_RECOVERY_ID_BYTES), true),
        ] {
            let t = LeaseTable::default();
            let acquire = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(10));
            t.classify_untaken(&acquire, false, 100);
            assert_eq!(
                t.untaken_work.lock().unwrap().until.contains_key(&id),
                retained
            );
            t.clear();
            apply(&t, &acquire, 100).unwrap();
            t.classify(&acquire, true, false);
            assert_eq!(t.wakeup_only_ids().contains(&id), retained);
            assert!(t.working(109));
            assert!(!t.working(110));
            t.clear();
            t.restore_wakeup_only(vec![id.clone()]);
            assert_eq!(t.wakeup_only.lock().unwrap().contains(&id), retained);
            assert!(!t.working(110), "restoring marks grants no lease");
        }
    }

    #[test]
    fn untaken_release_clears_the_mark_at_the_lease_deadline() {
        for id in ["wake".to_owned(), "x".repeat(MAX_RECOVERY_ID_BYTES + 1)] {
            let t = LeaseTable::default();
            let acquire = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(10));
            let release = op(&id, LeaseKind::Task, LeaseVerb::Release, None);
            apply(&t, &acquire, 100).unwrap();
            t.classify(&acquire, true, false);

            t.classify_untaken(&release, false, 109);
            assert!(t.working(109) && !t.holds_reset(109));
            t.classify_untaken(&release, false, 110);
            let renew = op(&id, LeaseKind::Task, LeaseVerb::Renew, Some(10));
            apply(&t, &renew, 110).unwrap();
            assert!(t.holds_reset(110));
        }
    }

    fn apply_derived(
        t: &LeaseTable,
        ns: LeaseNamespace,
        id: &str,
        state: RunState,
        ttl_ms: Option<u64>,
        now_ms: i64,
    ) -> Result<bool, LeaseTableFull> {
        let ops = [(ns, derived_op(id, state, ttl_ms))];
        t.apply_all(&ops, now_ms).map(|open| open[0])
    }
    #[test]
    fn lease_lifecycle() {
        use LeaseKind::*;
        use LeaseVerb::*;
        let t = LeaseTable::default();
        apply(&t, &op("a", Busy, Acquire, Some(1000)), 0).unwrap();
        assert!(t.working(999), "live before expiry");
        assert!(!t.working(1000), "expired with no further frames");

        apply(&t, &op("a", Busy, Acquire, Some(1000)), 0).unwrap();
        apply(&t, &op("a", Busy, Renew, Some(1000)), 900).unwrap();
        assert!(t.working(1800), "renew extends the deadline");
        assert!(!t.working(1900));

        apply(&t, &op("b", Task, Acquire, Some(5000)), 0).unwrap();
        apply(&t, &op("b", Task, Release, None), 10).unwrap();
        assert!(!t.live(Task, 11), "release drops it at once");

        apply(&t, &op("c", Compaction, Renew, Some(100)), 0).unwrap();
        assert!(t.live(Compaction, 99), "renew of an unknown id re-acquires");
        assert!(!t.live(Task, 99), "compaction does not count as a task");
    }

    #[test]
    fn a_wakeup_only_lease_holds_the_turn_but_not_a_reset() {
        use LeaseVerb::*;
        let step = |verb, ttl, now, wakeup| (verb, ttl, now, wakeup);
        let acquire = |now, wakeup| step(Acquire, Some(100), now, wakeup);
        // (name, steps as (op, at, frame carries wakeup), holds a reset)
        let cases = [
            ("wakeup only", vec![acquire(0, true)], false),
            (
                "renewed",
                vec![acquire(0, true), step(Renew, Some(100), 50, false)],
                false,
            ),
            (
                "renewed after expiry",
                vec![acquire(0, true), acquire(200, false)],
                false,
            ),
            ("work", vec![acquire(0, false)], true),
            (
                "work seen on a wakeup frame",
                vec![acquire(0, false), acquire(50, true)],
                true,
            ),
            (
                "released, then work",
                vec![
                    acquire(0, true),
                    step(Release, None, 10, false),
                    acquire(20, false),
                ],
                true,
            ),
        ];
        for id in ["w".to_owned(), "x".repeat(MAX_RECOVERY_ID_BYTES + 1)] {
            for (name, steps, holds) in &cases {
                let t = LeaseTable::default();
                let mut at = 0;
                for &(verb, ttl, now, wakeup) in steps {
                    let lease = op(&id, LeaseKind::Task, verb, ttl);
                    let ops = [(LeaseNamespace::Explicit, lease.clone())];
                    let was_open = t.apply_all(&ops, now).unwrap()[0];
                    t.classify(&lease, wakeup, was_open);
                    at = now;
                }
                assert_eq!(t.holds_reset(at), *holds, "{name}");
                assert_eq!(t.working_besides_wakeups(at), *holds, "{name}");
                assert!(t.working(at), "{name}: watchdogs stay held");
            }
        }
    }

    #[test]
    fn a_full_set_of_marks_makes_room_for_a_new_wakeup_lease() {
        let t = LeaseTable::default();
        let acquire = |id: &str, now| {
            let lease = op(id, LeaseKind::Task, LeaseVerb::Acquire, Some(100));
            apply(&t, &lease, now).unwrap();
            t.mark_wakeup_only(id);
        };
        for n in 0..MAX_LEASES {
            acquire(&n.to_string(), 0);
        }
        let untaken = op("untaken", LeaseKind::Task, LeaseVerb::Acquire, Some(100));
        t.classify_untaken(&untaken, true, 1);
        assert_eq!(t.wakeup_only_ids().len(), MAX_LEASES);
        acquire("new", 200);
        assert_eq!(t.wakeup_only_ids().len(), MAX_LEASES);
        assert!(!t.holds_reset(200));
    }

    #[test]
    fn long_mark_cap_evicts_an_expired_mark_without_displacing_short_handoff() {
        let t = LeaseTable::default();
        t.restore_wakeup_only((0..MAX_LEASES).map(|n| n.to_string()).collect());
        let prefix = "x".repeat(MAX_RECOVERY_ID_BYTES);
        let acquire = |n, ttl, now| {
            let id = format!("{prefix}{n}");
            let lease = op(&id, LeaseKind::Task, LeaseVerb::Acquire, Some(ttl));
            apply(&t, &lease, now).unwrap();
            t.classify(&lease, true, false);
        };
        acquire(0, 1, 0);
        for n in 1..MAX_LEASES {
            acquire(n, 100, 0);
        }
        acquire(MAX_LEASES, 100, 1);
        assert_eq!(t.wakeup_only.lock().unwrap().long.len(), MAX_LEASES);
        assert_eq!(t.wakeup_only_ids().len(), MAX_LEASES);
        assert!(!t.holds_reset(1), "live wakeup marks are kept");

        let renew = op(
            &format!("{prefix}0"),
            LeaseKind::Task,
            LeaseVerb::Renew,
            Some(10),
        );
        apply(&t, &renew, 101).unwrap();
        assert!(t.holds_reset(101), "the evicted id now covers work");
    }

    #[test]
    fn derived_leases_are_keyed_apart_from_explicit_ones() {
        use LeaseNamespace::*;
        let t = LeaseTable::default();
        let started = |ns, id: &str, ttl, now| {
            apply_derived(&t, ns, id, RunState::Started, Some(ttl), now).unwrap()
        };
        let ended =
            |ns, id: &str, now| apply_derived(&t, ns, id, RunState::Ended, None, now).unwrap();
        apply(
            &t,
            &op("x", LeaseKind::Compaction, LeaseVerb::Acquire, Some(5000)),
            0,
        )
        .unwrap();
        started(BackgroundTask, "x", 1000, 0);
        assert!(t.live(LeaseKind::Task, 999));
        ended(BackgroundTask, "x", 10);
        assert!(
            !t.live(LeaseKind::Task, 11),
            "ended releases the task lease"
        );
        assert!(
            t.live(LeaseKind::Compaction, 11),
            "the explicit lease is untouched"
        );

        started(WorkflowRun, "x", 1000, 0);
        ended(BackgroundTask, "x", 10);
        assert!(t.live(LeaseKind::Task, 11), "namespaces do not collide");

        started(WorkflowRun, "x", 1000, 900);
        assert!(t.working(1800), "a repeated started renews");
        assert!(t.live(LeaseKind::Task, 1899));
        assert!(!t.live(LeaseKind::Task, 1900), "and it expires on its own");
    }

    #[test]
    fn expired_derived_leases_are_reported_once() {
        use LeaseNamespace::*;
        let t = LeaseTable::default();
        let start = |ns, id: &str, now| {
            apply_derived(&t, ns, id, RunState::Started, Some(100), now).unwrap()
        };
        start(BackgroundTask, "t", 0);
        start(WorkflowRun, "w", 0);
        apply(
            &t,
            &op("e", LeaseKind::Busy, LeaseVerb::Acquire, Some(100)),
            0,
        )
        .unwrap();
        assert!(t.drain_expired(99).is_empty(), "nothing has expired yet");
        let mut got = t.drain_expired(100);
        got.sort_by_key(|(_, id)| id.clone());
        assert_eq!(
            got,
            [
                (BackgroundTask, "t".to_string()),
                (WorkflowRun, "w".to_string())
            ],
            "the explicit lease is not reported"
        );
        assert!(t.drain_expired(200).is_empty(), "reported once");
    }
}
