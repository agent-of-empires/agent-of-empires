//! Publishes session lifecycle changes (created, archived, trashed, renamed, deleted ...).
//!
//! One shared tracker, two producers. The commit observer reports every write this process
//! commits through `Storage::update`, exactly. The disk consumer diffs what it reloads, which
//! also covers writers in other processes and profile moves, but is debounced.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;

use super::reload::LoadedInstances;
use crate::session::lifecycle::{
    self, CommitObserverGuard, LifecycleChange, LifecycleRow, LifecycleTracker,
};

/// Room for a burst of lifecycle changes, such as a bulk delete, before a slow subscriber lags.
const LIFECYCLE_CHANNEL_CAPACITY: usize = 256;

/// Reads of the baseline before giving up on a quiet moment between commits.
const BASELINE_ATTEMPTS: usize = 5;

/// Wait before looking again at a missing session or an overtaken snapshot.
const AGAIN_DELAY: Duration = Duration::from_millis(250);

/// Observations repeated after a failed read before waiting for the next filesystem event.
const READ_RETRY_ATTEMPTS: u32 = 5;

/// Wait before the first read retry; each further one doubles it.
const READ_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

/// What an observation asks of the consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Observed {
    Settled,
    /// A missing session awaits a second look, or a commit overtook the snapshot and nothing
    /// was applied. `read_healthy` is whether every profile was listed and read.
    Again {
        read_healthy: bool,
    },
    /// The profile listing or a profile's storage could not be read.
    ReadFailed,
}

/// Paces repeated observations. Read failures draw on a bounded budget that a healthy read or
/// fresh filesystem activity refills, so a profile that stays unreadable is not reloaded
/// forever.
#[derive(Default)]
pub(super) struct ReadRetry {
    failures: u32,
}

impl ReadRetry {
    /// How long to wait before observing again; `None` waits for the next filesystem event.
    /// `fresh` is whether this observation was woken by filesystem activity, not by a retry.
    pub(super) fn next(&mut self, observed: Observed, fresh: bool) -> Option<Duration> {
        if fresh {
            self.failures = 0;
        }
        match observed {
            Observed::Settled => {
                self.failures = 0;
                None
            }
            Observed::Again { read_healthy } => {
                if read_healthy {
                    self.failures = 0;
                }
                Some(AGAIN_DELAY)
            }
            Observed::ReadFailed if self.failures < READ_RETRY_ATTEMPTS => {
                let delay = READ_RETRY_BASE_DELAY * 2u32.pow(self.failures);
                self.failures += 1;
                Some(delay)
            }
            Observed::ReadFailed => None,
        }
    }
}

pub struct LifecycleFeed {
    tracker: Mutex<LifecycleTracker>,
    tx: broadcast::Sender<LifecycleChange>,
    /// Held by whoever reads the store for the tracker, from before the read to after the apply.
    read_gate: tokio::sync::Mutex<()>,
}

impl LifecycleFeed {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tracker: Mutex::new(LifecycleTracker::default()),
            tx: broadcast::channel(LIFECYCLE_CHANNEL_CAPACITY).0,
            read_gate: tokio::sync::Mutex::new(()),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LifecycleChange> {
        self.tx.subscribe()
    }

    /// Commits applied so far. Read before loading from disk, then hand to `observe_disk`,
    /// which refuses a snapshot a commit has overtaken.
    pub fn commit_generation(&self) -> u64 {
        self.tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commits()
    }

    /// Diff the freshly loaded sessions of every profile, read after `since` was taken from
    /// [`Self::commit_generation`].
    pub(super) fn observe_disk(&self, since: u64, loaded: &LoadedInstances) -> Observed {
        let health = &loaded.cache.health;
        if health.enumeration_failed {
            // An empty listing says nothing about which sessions exist.
            self.apply(|tracker| {
                tracker.baseline_unavailable();
                (Vec::new(), ())
            });
            return Observed::ReadFailed;
        }
        let rows: Vec<LifecycleRow> = loaded
            .instances
            .iter()
            .map(|inst| LifecycleRow::of(inst, &inst.effective_profile()))
            .collect();
        let unread: Vec<String> = health.unreadable_profiles.iter().cloned().collect();
        let read_healthy = unread.is_empty();
        self.apply(|tracker| {
            if tracker.commits() != since {
                return (Vec::new(), Observed::Again { read_healthy });
            }
            let changes = tracker.observe(&rows, &unread);
            let observed = if tracker.has_suspects(&unread) {
                Observed::Again { read_healthy }
            } else if read_healthy {
                Observed::Settled
            } else {
                Observed::ReadFailed
            };
            (changes, observed)
        })
    }

    /// Apply one committed write of a profile's rows.
    pub(crate) fn on_commit(&self, before: &[LifecycleRow], after: &[LifecycleRow]) {
        self.apply(|tracker| (tracker.commit(before, after), ()));
    }

    /// Return `true` only when the tracker has a settled baseline for `profile`
    /// with no pending deletion suspects and matches `instances` across its
    /// lifecycle-tracked fields.
    pub(super) fn matches_profile_instances(
        &self,
        profile: &str,
        instances: &[crate::session::Instance],
    ) -> bool {
        if instances
            .iter()
            .any(|inst| inst.effective_profile() != profile)
        {
            return false;
        }
        let rows = crate::session::lifecycle::rows_of(instances, profile);
        self.tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .matches_profile(profile, &rows)
    }

    /// Record what is on disk before any worker can list sessions, so every later change is
    /// reported against it. A commit that lands while loading makes the snapshot stale, and a
    /// failed profile listing is no snapshot, so both read again; the commit observer must
    /// already be installed to count commits. Returns whether a baseline was established.
    pub(super) async fn establish_baseline(
        self: &Arc<Self>,
        load: impl FnMut() -> LoadedInstances + Send + 'static,
    ) -> bool {
        let _reading = self.lock_reads().await;
        let feed = Arc::clone(self);
        tokio::task::spawn_blocking(move || feed.baseline_with(load))
            .await
            .unwrap_or(false)
    }

    /// Take the turn to read the store and apply what was read, held from before the read to
    /// after the apply. Without it a reader that is mid-read could apply an older snapshot
    /// over a newer one that another reader applied meanwhile.
    pub(super) async fn lock_reads(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.read_gate.lock().await
    }

    fn baseline_with(&self, load: impl FnMut() -> LoadedInstances) -> bool {
        let established = self.read_baseline(load);
        if !established {
            // Workers start anyway. Until a read is accepted, each profile starts from its
            // first commit's before rows instead of dropping the commit.
            self.apply(|tracker| {
                tracker.baseline_unavailable();
                (Vec::new(), ())
            });
        }
        established
    }

    fn read_baseline(&self, mut load: impl FnMut() -> LoadedInstances) -> bool {
        for _ in 0..BASELINE_ATTEMPTS {
            let since = self.commit_generation();
            let loaded = load();
            if loaded.cache.health.enumeration_failed {
                continue;
            }
            if !matches!(self.observe_disk(since, &loaded), Observed::Again { .. }) {
                return true;
            }
        }
        false
    }

    /// Report every `Storage::update` commit of this process, until the guard drops. The
    /// observer runs under the storage lock, so it only takes the tracker briefly and sends on
    /// a broadcast channel.
    pub fn install_commit_observer(self: &Arc<Self>) -> CommitObserverGuard {
        let feed = Arc::clone(self);
        lifecycle::install_commit_observer(move |_profile, before, after| {
            feed.on_commit(before, after);
        })
    }

    /// Mutate the tracker and publish what it reports before releasing it, so subscribers see
    /// changes in the order the tracker applied them.
    fn apply<R>(&self, f: impl FnOnce(&mut LifecycleTracker) -> (Vec<LifecycleChange>, R)) -> R {
        let mut tracker = self.tracker.lock().unwrap_or_else(|p| p.into_inner());
        let (changes, result) = f(&mut tracker);
        for change in changes {
            // No subscriber (no plugin host) is fine.
            let _ = self.tx.send(change);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::lifecycle::LifecycleKind;
    use crate::session::{Instance, Storage};

    fn instance(title: &str, profile: &str) -> Instance {
        let mut inst = Instance::new(title, &format!("/tmp/feed-{title}"));
        inst.source_profile = profile.to_string();
        inst
    }

    /// A read that saw every profile.
    fn complete(instances: Vec<Instance>) -> LoadedInstances {
        LoadedInstances::from(instances)
    }

    /// A read that could not load the storage of `unread` profiles.
    fn partial(instances: Vec<Instance>, unread: &[&str]) -> LoadedInstances {
        let mut loaded = LoadedInstances::from(instances);
        loaded.cache.health.unreadable_profiles = unread.iter().map(|p| p.to_string()).collect();
        loaded
    }

    /// A read that could not even list the profiles.
    fn listing_failed() -> LoadedInstances {
        let mut loaded = LoadedInstances::default();
        loaded.cache.health.enumeration_failed = true;
        loaded
    }

    /// A complete disk read taken just now.
    fn observe(feed: &LifecycleFeed, instances: Vec<Instance>) -> bool {
        matches!(
            feed.observe_disk(feed.commit_generation(), &complete(instances)),
            Observed::Again { .. }
        )
    }

    #[test]
    fn observe_disk_asks_to_be_repeated_until_a_missing_row_is_confirmed_gone() {
        let feed = LifecycleFeed::new();
        let mut rx = feed.subscribe();
        let a = instance("a", "p");
        let b = instance("b", "p");
        observe(&feed, vec![a.clone(), b.clone()]);

        assert!(observe(&feed, vec![a.clone()]), "b is only a suspect");
        assert!(rx.try_recv().is_err());
        assert!(!observe(&feed, vec![a]), "the second miss confirms it");
        let change = rx.try_recv().expect("b was deleted");
        assert_eq!(change.kind, LifecycleKind::Deleted);
        assert_eq!(change.session_id, b.id);
    }

    /// A commit made in this process is published exactly once: the observer reports it, and
    /// the later disk diff finds nothing new.
    #[test]
    #[serial_test::serial]
    fn the_commit_observer_publishes_storage_commits_once() {
        let _home = crate::session::test_support::isolate_app_dir();
        let feed = LifecycleFeed::new();
        let mut rx = feed.subscribe();
        observe(&feed, Vec::new());
        let guard = feed.install_commit_observer();

        let inst = instance("committed", "feed-hook");
        Storage::new_unwatched("feed-hook")
            .unwrap()
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        drop(guard);

        let change = rx.try_recv().expect("the commit is published at once");
        assert_eq!(change.kind, LifecycleKind::Created);
        assert_eq!(change.session_id, inst.id);
        assert_eq!(change.effective_profile, "feed-hook");

        observe(&feed, vec![inst]);
        assert!(rx.try_recv().is_err(), "the disk diff must not repeat it");
    }

    fn row_of(inst: &Instance) -> LifecycleRow {
        LifecycleRow::of(inst, &inst.effective_profile())
    }

    /// A snapshot read before a commit must not be applied after it: that would undo the
    /// rename the commit just published, and report the rename back.
    #[test]
    fn a_disk_snapshot_a_commit_overtook_is_dropped() {
        let feed = LifecycleFeed::new();
        let mut rx = feed.subscribe();
        let before = instance("a", "p");
        observe(&feed, vec![before.clone()]);

        // The consumer takes its generation, then loads the old title from disk ...
        let since = feed.commit_generation();
        let stale = complete(vec![before.clone()]);
        // ... a rename commits and is published ...
        let mut after = before.clone();
        after.title = "renamed".to_string();
        feed.on_commit(&[row_of(&before)], &[row_of(&after)]);
        assert_eq!(
            rx.try_recv().expect("the commit is published").kind,
            LifecycleKind::Renamed
        );

        // ... and only then is the old snapshot observed.
        assert_eq!(
            feed.observe_disk(since, &stale),
            Observed::Again { read_healthy: true },
            "dropped, so observe again"
        );
        assert!(rx.try_recv().is_err(), "no reverse rename");

        assert!(!observe(&feed, vec![after]), "a fresh read agrees with it");
        assert!(rx.try_recv().is_err());
    }

    /// A profile whose storage failed to load is not a profile with no sessions.
    #[test]
    fn an_unreadable_profile_is_not_reported_deleted_and_back_created() {
        let feed = LifecycleFeed::new();
        let mut rx = feed.subscribe();
        let kept = instance("kept", "p1");
        let held = instance("held", "p2");
        observe(&feed, vec![kept.clone(), held.clone()]);

        let failed_read = |feed: &LifecycleFeed| {
            feed.observe_disk(
                feed.commit_generation(),
                &partial(vec![kept.clone()], &["p2"]),
            )
        };
        // Two failed reads, as when the scheduled retry also fails.
        assert_eq!(failed_read(&feed), Observed::ReadFailed);
        assert_eq!(failed_read(&feed), Observed::ReadFailed);
        assert!(rx.try_recv().is_err(), "held was not deleted");

        // The profile recovers with its session intact: nothing is created.
        observe(&feed, vec![kept.clone(), held]);
        assert!(rx.try_recv().is_err(), "held was not created again");

        // Failing to list profiles at all is no evidence either.
        for _ in 0..2 {
            assert_eq!(
                feed.observe_disk(feed.commit_generation(), &listing_failed()),
                Observed::ReadFailed
            );
        }
        assert!(rx.try_recv().is_err(), "an empty listing deleted nothing");
    }

    #[test]
    fn a_rename_consumed_by_a_failed_read_is_published_when_the_retry_reads() {
        let feed = LifecycleFeed::new();
        let mut rx = feed.subscribe();
        let a = instance("a", "p1");
        let b = instance("b", "p2");
        observe(&feed, vec![a.clone(), b.clone()]);
        let mut renamed = b.clone();
        renamed.title = "renamed".to_string();

        let mut retry = ReadRetry::default();
        let read = |feed: &LifecycleFeed, loaded: LoadedInstances| {
            feed.observe_disk(feed.commit_generation(), &loaded)
        };
        // The wake finds p2 unreadable ...
        let observed = read(&feed, partial(vec![a.clone()], &["p2"]));
        assert_eq!(observed, Observed::ReadFailed);
        assert!(retry.next(observed, true).is_some(), "a retry is scheduled");
        assert!(rx.try_recv().is_err());
        // ... and with no new event the retry reads it back.
        let observed = read(&feed, complete(vec![a, renamed]));
        assert_eq!(observed, Observed::Settled);
        assert_eq!(rx.try_recv().unwrap().kind, LifecycleKind::Renamed);
        assert_eq!(retry.next(observed, false), None);
    }
}
