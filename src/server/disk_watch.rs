//! Per-profile disk watches: wiring them up, tearing them down, and the
//! reload the watcher consumer drives.

use crate::file_watch::{FileMatcher, WatchSpec};
use std::sync::Arc;

use super::lifecycle_feed::ReadRetry;
use super::reload::reload_state_instances_from_disk;
use super::state::{AppState, DiskWatchEntry, StatusSource};
use super::structured_repair::live_structured_worker_records;

/// Build a per-profile disk-watch entry: register a `subscribe_channel`
/// against `<profile_dir>/{sessions,groups}.json` and spawn a forwarder
/// task that drains the receiver into `state.disk_changed`. Returns
/// `None` when the profile dir cannot be resolved or `subscribe_channel`
/// fails; both cases are logged. Polling stays canonical, so a `None`
/// here degrades propagation to the 2s tick rather than failing closed.
pub(super) async fn build_disk_watch_entry(
    state: &Arc<AppState>,
    profile: &str,
) -> Option<DiskWatchEntry> {
    let profile_dir = match crate::session::get_profile_dir_path(profile) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                target: "server.file_watch",
                profile = %profile,
                error = %e,
                "could not resolve profile dir; live propagation disabled"
            );
            return None;
        }
    };
    let sessions_path = profile_dir.join("sessions.json");
    let groups_path = profile_dir.join("groups.json");
    let spec = WatchSpec {
        dir: profile_dir,
        matcher: FileMatcher::AnyOf(vec![sessions_path, groups_path]),
        debounce: Some(std::time::Duration::from_millis(75)),
    };
    let (mut rx, handle) = match state.file_watch.subscribe_channel(spec, 16) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                target: "server.file_watch",
                profile = %profile,
                error = %e,
                "subscribe_channel failed; live propagation disabled for this profile"
            );
            return None;
        }
    };
    let signal = state.disk_changed.clone();
    let dirty = state.disk_watch_dirty.clone();
    let profile = profile.to_owned();
    let shutdown = state.shutdown.clone();
    let join = crate::task_util::spawn_supervised(
        "server.disk_watch.forwarder",
        crate::task_util::PanicPolicy::Log,
        async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    ev = rx.recv() => match ev {
                        Some(event) => {
                            let is_sessions_upsert =
                                event.kind == crate::file_watch::FileEventKind::Upserted
                                    && event.path.file_name().and_then(|n| n.to_str())
                                        == Some("sessions.json");
                            let mut guard = dirty
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if is_sessions_upsert {
                                guard.profiles.insert(profile.clone());
                            } else {
                                guard.all = true;
                            }
                            drop(guard);
                            signal.notify_one();
                        }
                        None => break,
                    }
                }
            }
            tracing::debug!(
                target: "server.file_watch",
                profile = %profile,
                "disk-watch forwarder exit"
            );
        },
    );
    // Test-only barrier.
    #[cfg(any(test, debug_assertions))]
    {
        let armed = disk_watch_build_barrier().lock().unwrap().clone();
        if let Some(barrier) = armed {
            barrier.entered.notify_one();
            barrier.release.notified().await;
        }
    }
    Some(DiskWatchEntry {
        handle,
        forwarder: join.abort_handle(),
    })
}

/// Test-only barrier installed inside `build_disk_watch_entry` to
/// deterministically pin a building task at a known point so a
/// concurrent same-profile remove can run against it. Not compiled
/// into production builds.
#[cfg(any(test, debug_assertions))]
pub(crate) struct DiskWatchBuildBarrier {
    pub(crate) entered: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) armed: tokio::sync::Notify,
}

#[cfg(any(test, debug_assertions))]
pub(crate) fn disk_watch_build_barrier(
) -> &'static std::sync::Mutex<Option<Arc<DiskWatchBuildBarrier>>> {
    static BARRIER: std::sync::OnceLock<std::sync::Mutex<Option<Arc<DiskWatchBuildBarrier>>>> =
        std::sync::OnceLock::new();
    BARRIER.get_or_init(|| std::sync::Mutex::new(None))
}

/// RAII guard for the test barrier slot: installs on construction and
/// clears unconditionally on drop, so a panicking test cannot leave
/// the slot armed for subsequent tests in the same process.
#[cfg(test)]
pub(crate) struct DiskWatchBuildBarrierGuard;

#[cfg(test)]
impl DiskWatchBuildBarrierGuard {
    pub(crate) fn install(barrier: Arc<DiskWatchBuildBarrier>) -> Self {
        *disk_watch_build_barrier().lock().unwrap() = Some(barrier);
        Self
    }
}

#[cfg(test)]
impl Drop for DiskWatchBuildBarrierGuard {
    fn drop(&mut self) {
        *disk_watch_build_barrier().lock().unwrap() = None;
    }
}

/// Drop the subscription handle FIRST so the dispatcher stops queuing
/// events on this id, then abort the forwarder; aborting first would
/// race a buffered `try_send`. Centralized so every teardown path keeps
/// the same canonical order.
pub(super) fn drop_disk_watch_entry(entry: DiskWatchEntry) {
    let DiskWatchEntry { handle, forwarder } = entry;
    drop(handle);
    forwarder.abort();
}

/// Install a disk-watch subscription for `profile` under one critical
/// section. If a prior entry exists for the same name, it is replaced
/// (drop handle, abort forwarder, then install the new entry).
///
/// Holding `disk_watch_handles` across `build_disk_watch_entry` is the
/// linearisation point: a concurrent `remove_profile_disk_watch` for
/// the same name cannot interleave between "subscription created" and
/// "entry installed" and silently leave a stale watcher behind for a
/// profile that was just removed.
pub(crate) async fn add_profile_disk_watch(state: &Arc<AppState>, profile: &str) {
    let mut handles = state.disk_watch_handles.lock().await;
    let Some(entry) = build_disk_watch_entry(state, profile).await else {
        return;
    };
    if let Some(prior) = handles.remove(profile) {
        drop_disk_watch_entry(prior);
    }
    handles.insert(profile.to_owned(), entry);
    tracing::debug!(
        target: "server.file_watch",
        profile = %profile,
        op = "add",
        "disk-watch subscription registered"
    );
}

/// Remove the disk-watch subscription for `profile` (no-op if absent).
pub(crate) async fn remove_profile_disk_watch(state: &Arc<AppState>, profile: &str) {
    let mut handles = state.disk_watch_handles.lock().await;
    state
        .disk_watch_self_writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(profile);
    if let Some(entry) = handles.remove(profile) {
        drop_disk_watch_entry(entry);
        tracing::debug!(
            target: "server.file_watch",
            profile = %profile,
            op = "remove",
            "disk-watch subscription removed"
        );
    }
}

/// Swap the disk-watch subscription from `old` to `new` under one
/// critical section. Concurrent same-name add/remove cannot interleave
/// between the two halves; this is concurrent-atomic, not
/// failure-atomic. On `build_disk_watch_entry` failure the `old` entry
/// is still removed because the production caller (rename_profile) has
/// already moved the on-disk directory and the old kernel watch points
/// at a path that no longer exists.
pub(crate) async fn rename_profile_disk_watch(state: &Arc<AppState>, old: &str, new: &str) {
    if old == new {
        return;
    }
    let mut handles = state.disk_watch_handles.lock().await;
    {
        let mut self_writes = state
            .disk_watch_self_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self_writes.remove(old);
        self_writes.remove(new);
    }
    if let Some(entry) = handles.remove(old) {
        drop_disk_watch_entry(entry);
    }
    let Some(entry) = build_disk_watch_entry(state, new).await else {
        return;
    };
    if let Some(prior) = handles.remove(new) {
        drop_disk_watch_entry(prior);
    }
    handles.insert(new.to_owned(), entry);
    tracing::debug!(
        target: "server.file_watch",
        old = %old,
        new = %new,
        op = "rename",
        "disk-watch subscription renamed"
    );
}

/// Wire up disk-watch subscriptions for every currently-active profile.
/// Called during startup before request serving begins so the initial
/// watcher set is in place before any handler mutates storage. Per-profile
/// `subscribe_channel` errors are logged and skipped; polling stays
/// canonical so propagation degrades to the 2s tick rather than failing
/// closed. Emits one bootstrap wake at the end so any write that landed
/// while we were walking the profile list is reconciled immediately once
/// the consumer begins awaiting `disk_changed`.
pub(crate) async fn init_disk_watch_subscriptions(state: Arc<AppState>) {
    init_disk_watch_subscriptions_inner(state, |_: &str| {}, false).await;
}

pub(super) async fn init_disk_watch_subscriptions_inner<F>(
    state: Arc<AppState>,
    mut hook: F,
    with_hook: bool,
) where
    F: FnMut(&str) + Send,
{
    let profiles = crate::session::list_profiles().unwrap_or_default();
    let count = profiles.len();
    for profile in &profiles {
        add_profile_disk_watch(&state, profile).await;
        hook(profile);
    }
    {
        let mut dirty = state
            .disk_watch_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dirty.all = true;
    }
    state.disk_changed.notify_one();
    let suffix = if with_hook { " (with hook)" } else { "" };
    tracing::info!(
        target: "server.file_watch",
        profiles_count = count,
        "disk-watch subscriptions initialized{suffix}",
    );
}

/// Check whether `root/rel` is a regular file whose exact bytes match `expected`.
/// Rejects non-regular files (such as FIFOs or symlinks) before reading so a
/// replaced registry path can never block or bypass reload.
fn regular_file_matches_digest(
    root: &std::path::Path,
    rel: &std::path::Path,
    expected: super::state::SelfWriteDigest,
) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(root.join(rel)) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != expected.len {
        return false;
    }
    let Ok(Some(bytes)) = crate::session::read_file_no_follow_bytes(root, rel) else {
        return false;
    };
    if bytes.len() as u64 != expected.len {
        return false;
    }
    use sha2::{Digest, Sha256};
    let actual: [u8; 32] = Sha256::digest(&bytes).into();
    actual == expected.sha256
}

fn should_skip_self_write_reload(
    dirty: super::state::DiskWatchDirty,
    self_writes: &std::sync::Mutex<
        std::collections::HashMap<String, super::state::SelfWriteDigest>,
    >,
    resolve_profile_dir: impl Fn(&str) -> Option<std::path::PathBuf>,
) -> bool {
    if dirty.all || dirty.profiles.is_empty() {
        return false;
    }
    let expected: Vec<(String, super::state::SelfWriteDigest)> = {
        let map = self_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::with_capacity(dirty.profiles.len());
        for profile in &dirty.profiles {
            let Some(&digest) = map.get(profile) else {
                return false;
            };
            out.push((profile.clone(), digest));
        }
        out
    };
    let rel = std::path::Path::new("sessions.json");
    let mut mismatched = Vec::new();
    for (profile, digest) in expected {
        let matched = resolve_profile_dir(&profile)
            .is_some_and(|dir| regular_file_matches_digest(&dir, rel, digest));
        if !matched {
            mismatched.push(profile);
        }
    }
    if mismatched.is_empty() {
        return true;
    }
    let mut map = self_writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for profile in mismatched {
        map.remove(&profile);
    }
    false
}

/// Background task: reload `state.instances` from disk on every wake of
/// `state.disk_changed`. Mirrors `status_poll_loop`'s lock-acquisition
/// pattern but does NOT touch tmux or `state.status_tx`. Polling stays
/// canonical; this task is pure latency reduction.
pub(super) async fn disk_watcher_consumer(state: Arc<AppState>) {
    disk_watcher_consumer_observed(
        state,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await;
}

pub(super) async fn disk_watcher_consumer_observed(
    state: Arc<AppState>,
    #[cfg(test)] events: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    #[cfg(test)] before_check_gate: Option<Arc<tokio::sync::RwLock<()>>>,
) {
    let mut retry = ReadRetry::default();
    let mut retry_in = None;
    let mut sessions_cache = super::reload::ProfileSessionsCache::default();
    loop {
        let fresh_wake = tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = state.disk_changed.notified() => true,
            _ = tokio::time::sleep(retry_in.unwrap_or_default()), if retry_in.is_some() => false,
        };
        let was_retrying = retry_in.is_some();
        retry_in = None;
        if state.shutdown.is_cancelled() {
            break;
        }
        #[cfg(test)]
        if let Some(gate) = &before_check_gate {
            let _guard = gate.read().await;
        }
        let dirty = {
            let mut guard = state
                .disk_watch_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let started = std::time::Instant::now();
        if fresh_wake && !was_retrying && !dirty.all && !dirty.profiles.is_empty() {
            let self_writes = state.disk_watch_self_writes.clone();
            let skip = tokio::task::spawn_blocking(move || {
                should_skip_self_write_reload(dirty, &self_writes, |profile| {
                    crate::session::get_profile_dir_path(profile).ok()
                })
            })
            .await
            .unwrap_or(false);
            if skip {
                tracing::trace!(
                    target: "server.file_watch",
                    "skipped self-write disk_watch echo reload"
                );
                #[cfg(test)]
                if let Some(tx) = &events {
                    let _ = tx.send(true);
                }
                continue;
            }
        }
        let namespace = state.profile_namespace.read().await;
        let reload_lane = state.reload_lane.lock().await;
        let lifecycle_turn = state.lifecycle.lock_reads().await;
        let snapshot_guard = state.session_service.disk_reload_guard().await;
        // Clear retained self-write digests on every non-skipped reload so a
        // digest never outlives the snapshot it describes.
        state
            .disk_watch_self_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let lifecycle_since = state.lifecycle.commit_generation();
        let file_watch_for_load = state.file_watch.clone();
        let loaded = match tokio::task::spawn_blocking(move || {
            let fresh = sessions_cache.load(&file_watch_for_load);
            drop(snapshot_guard);
            (fresh, live_structured_worker_records(), sessions_cache)
        })
        .await
        {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(
                    target: "server.file_watch",
                    error = %e,
                    "spawn_blocking joined with error"
                );
                state
                    .mark_reload_failure(crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::Metadata,
                        profiles: Vec::new(),
                    })
                    .await;
                sessions_cache = super::reload::ProfileSessionsCache::default();
                continue;
            }
        };
        let ((fresh, metadata), live_worker_records, returned_cache) = loaded;
        sessions_cache = returned_cache;
        // Diff before the reload consumes the rows. A session missing once is only a suspect,
        // a snapshot a commit overtook is dropped, and a failed read says nothing, so look
        // again shortly rather than waiting for the next file event.
        let observed = state.lifecycle.observe_disk(lifecycle_since, &fresh);
        drop(lifecycle_turn);
        retry_in = retry.next(observed, fresh_wake);
        let count = fresh.instances.len();
        reload_state_instances_from_disk(
            &state,
            fresh,
            live_worker_records,
            StatusSource::DiskOnly,
            read_epoch,
            metadata,
            Default::default(),
        )
        .await;
        drop(reload_lane);
        drop(namespace);
        #[cfg(test)]
        if let Some(tx) = &events {
            let _ = tx.send(false);
        }
        tracing::trace!(
            target: "server.file_watch",
            latency_us = started.elapsed().as_micros() as u64,
            instance_count = count,
            "disk reload completed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::FileWatchService;
    use crate::server::test_support;
    use crate::session::Instance;

    // Concurrent same-profile add and remove must converge to the last-completed call's
    // intent.
    #[tokio::test]
    #[serial_test::serial]
    async fn add_profile_disk_watch_resists_resurrection_under_concurrent_remove() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _ = crate::session::get_profile_dir("race-fix").expect("profile dir");

        let live = FileWatchService::new().expect("live svc");
        let state = test_support::build_test_app_state_configured(Vec::new(), |state| {
            test_support::replace_file_watch(state, live);
        });

        let barrier = Arc::new(DiskWatchBuildBarrier {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            armed: tokio::sync::Notify::new(),
        });
        let _barrier_guard = DiskWatchBuildBarrierGuard::install(barrier.clone());

        let s_a = state.clone();
        let task_a = tokio::spawn(async move {
            add_profile_disk_watch(&s_a, "race-fix").await;
        });

        // Wait deterministically until A is parked inside the barrier.
        barrier.entered.notified().await;

        let s_b = state.clone();
        let barrier_b = barrier.clone();
        let task_b = tokio::spawn(async move {
            // Signal "B is about to call remove" so the test can proceed to release A
            // without a fixed-time sleep.
            barrier_b.armed.notify_one();
            remove_profile_disk_watch(&s_b, "race-fix").await;
        });

        // Deterministic happens-before for B's lock attempt.
        barrier.armed.notified().await;
        tokio::task::yield_now().await;

        // Release A; it finishes building, installs the entry, and releases the lock.
        barrier.release.notify_one();

        task_a.await.expect("join A");
        task_b.await.expect("join B");

        let count = test_support::disk_watch_handle_count(&state).await;
        let live_subs = state.file_watch.subscriber_count();
        assert_eq!(
            count, 0,
            "B's remove must observe A's installed entry and tear it down. \
             A non-zero count here means a removed profile was resurrected by \
             an interleaved subscribe."
        );
        assert_eq!(
            live_subs, 0,
            "live subscription count must match the empty handle map; mismatch \
             indicates a leaked subscriber from a resurrected entry."
        );
    }

    /// A write made by another process (no commit observer here) is only seen through the
    /// file watch; the consumer must turn the reload into lifecycle changes.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_disk_consumer_publishes_lifecycle_changes_written_outside_the_daemon() {
        use crate::session::lifecycle::LifecycleKind;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _ = crate::session::get_profile_dir("lifecycle-p1").expect("profile dir");
        let live = FileWatchService::new().expect("live svc");
        let state = test_support::build_test_app_state_configured(Vec::new(), |state| {
            test_support::replace_file_watch(state, live);
        });
        let mut rx = state.lifecycle.subscribe();
        state.lifecycle.observe_disk(
            state.lifecycle.commit_generation(),
            &crate::server::reload::LoadedInstances::from(Vec::new()),
        );
        init_disk_watch_subscriptions(state.clone()).await;
        let consumer = tokio::spawn(disk_watcher_consumer(state.clone()));

        let mut inst = Instance::new("outside", "/tmp/outside");
        inst.source_profile = "lifecycle-p1".to_string();
        let storage = crate::session::Storage::new_unwatched("lifecycle-p1").expect("storage");
        let write = |archive: bool| {
            let mut inst = inst.clone();
            if archive {
                inst.archive();
            }
            storage
                .update(|rows, _| {
                    *rows = vec![inst];
                    Ok(())
                })
                .expect("write")
        };
        async fn next(
            rx: &mut tokio::sync::broadcast::Receiver<crate::session::lifecycle::LifecycleChange>,
        ) -> crate::session::lifecycle::LifecycleChange {
            tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("the consumer never published the change")
                .expect("feed closed")
        }

        write(false);
        // `Storage::new_unwatched` carries a noop watcher, so no in-process
        // notification fires; nudge the live file-watch service to simulate the
        // kernel event deterministically instead of waiting on FSEvents.
        crate::file_watch::test_support::notify_local_change(
            &state.file_watch,
            &crate::session::get_profile_dir_path("lifecycle-p1")
                .expect("profile dir")
                .join("sessions.json"),
        );
        let created = next(&mut rx).await;
        assert_eq!(created.kind, LifecycleKind::Created);
        assert_eq!(created.session_id, inst.id);
        write(true);
        crate::file_watch::test_support::notify_local_change(
            &state.file_watch,
            &crate::session::get_profile_dir_path("lifecycle-p1")
                .expect("profile dir")
                .join("sessions.json"),
        );
        assert_eq!(next(&mut rx).await.kind, LifecycleKind::Archived);

        consumer.abort();
    }

    // The mirror image of the delete case, and the reason `mutation_epoch` is not named
    // `delete_epoch`.
    #[tokio::test]
    async fn a_reload_predating_a_create_does_not_drop_the_new_row() {
        let existing = Instance::new("existing", "/tmp/existing");
        let created = Instance::new("created", "/tmp/created");
        // What a reloader read from disk before the create persisted.
        let stale_snapshot = vec![existing.clone()];

        // The create already committed.
        let state = test_support::build_test_app_state(vec![existing.clone(), created.clone()]);
        state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        let metadata = state.canonical_metadata.read().await.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            reload_state_instances_from_disk(
                &state,
                stale_snapshot.clone().into(),
                Vec::new(),
                StatusSource::DiskOnly,
                0,
                Ok(metadata),
                Default::default(),
            ),
        )
        .await
        .expect("stale create reload did not finish within 30 seconds");

        let titles: Vec<String> = state
            .instances
            .read()
            .await
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert!(
            titles.contains(&"created".to_string()),
            "a created session must survive a pre-create snapshot: {titles:?}"
        );

        // And the converse, which is what the create path's bump buys. The guard
        // must not work by dropping ids missing from the prior in-memory map: a
        // row this daemon never saw is still adopted at the current epoch.
        let unbumped = test_support::build_test_app_state(vec![existing.clone(), created.clone()]);
        let mut current_snapshot = stale_snapshot;
        current_snapshot.push(Instance::new("created-elsewhere", "/tmp/elsewhere"));
        let metadata = unbumped.canonical_metadata.read().await.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            reload_state_instances_from_disk(
                &unbumped,
                current_snapshot.into(),
                Vec::new(),
                StatusSource::DiskOnly,
                0,
                Ok(metadata),
                Default::default(),
            ),
        )
        .await
        .expect("current create reload did not finish within 30 seconds");
        let titles: Vec<String> = unbumped
            .instances
            .read()
            .await
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert_eq!(
            titles,
            vec!["existing".to_string(), "created-elsewhere".to_string()],
            "without the epoch bump the reload drops the created row"
        );
    }

    // The epoch comparison has to be atomic against the delete, not merely ordered by
    // `SeqCst`.
    #[tokio::test]
    async fn a_reload_parked_on_the_instances_lock_still_sees_a_delete_that_won_the_race() {
        let doomed = Instance::new("doomed", "/tmp/doomed");
        let survivor = Instance::new("survivor", "/tmp/survivor");
        let stale_snapshot = vec![doomed.clone(), survivor.clone()];

        let state = test_support::build_test_app_state(vec![survivor.clone()]);
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);

        // Hold the lock the reload needs, so it cannot get past it.
        let guard = state.instances.write().await;

        let reload_state = Arc::clone(&state);
        let reload = async move {
            let metadata = reload_state.canonical_metadata.read().await.clone();
            reload_state_instances_from_disk(
                &reload_state,
                stale_snapshot.into(),
                Vec::new(),
                StatusSource::DiskOnly,
                read_epoch,
                Ok(metadata),
                Default::default(),
            )
            .await;
        };
        tokio::pin!(reload);
        assert!(futures_util::poll!(&mut reload).is_pending());

        // The delete commits while the reload is parked.
        state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(guard);

        reload.await;

        let titles: Vec<String> = state
            .instances
            .read()
            .await
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert!(
            !titles.contains(&"doomed".to_string()),
            "a reload that was already waiting on the lock when the delete landed must still drop: {titles:?}"
        );
    }

    #[test]
    fn self_write_echo_skips_matching_repeats_and_fails_open_on_edit_or_fifo() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let original = br#"[{"id":"aaa"}]"#;
        std::fs::write(&path, original).unwrap();
        let digest = super::super::state::SelfWriteDigest {
            len: original.len() as u64,
            sha256: Sha256::digest(original).into(),
        };
        let self_writes = std::sync::Mutex::new(std::collections::HashMap::from([(
            "default".to_string(),
            digest,
        )]));
        let dirty = || super::super::state::DiskWatchDirty {
            all: false,
            profiles: std::collections::HashSet::from(["default".to_string()]),
        };
        let resolve = |_: &str| Some(dir.path().to_path_buf());
        assert!(should_skip_self_write_reload(
            dirty(),
            &self_writes,
            resolve
        ));
        assert!(should_skip_self_write_reload(
            dirty(),
            &self_writes,
            resolve
        ));

        std::fs::write(&path, br#"[{"id":"bbb"}]"#).unwrap();
        assert!(!should_skip_self_write_reload(
            dirty(),
            &self_writes,
            resolve
        ));
        assert!(self_writes.lock().unwrap().is_empty());

        #[cfg(unix)]
        {
            let fifo = dir.path().join("fifo.json");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
            assert!(!regular_file_matches_digest(
                dir.path(),
                std::path::Path::new("fifo.json"),
                digest
            ));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disk_watcher_consumer_skips_passive_flush_and_reloads_external_delete() {
        use crate::session::lifecycle::LifecycleKind;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _ = crate::session::get_profile_dir("echo-e2e").expect("profile dir");
        let live = FileWatchService::new().expect("live svc");
        let state = test_support::build_test_app_state_configured(Vec::new(), |state| {
            test_support::replace_file_watch(state, live);
        });
        let mut rx_life = state.lifecycle.subscribe();
        let (tx_ev, mut rx_ev) = tokio::sync::mpsc::unbounded_channel();
        let before_check_gate = Arc::new(tokio::sync::RwLock::new(()));
        init_disk_watch_subscriptions(state.clone()).await;
        let consumer = tokio::spawn(disk_watcher_consumer_observed(
            state.clone(),
            Some(tx_ev),
            Some(before_check_gate.clone()),
        ));
        // Consume bootstrap reload (false = full reload).
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("bootstrap reload")
            .expect("closed");
        assert!(!first);

        let mut a = Instance::new("a", "/tmp/a");
        a.source_profile = "echo-e2e".to_string();
        let mut b = Instance::new("b", "/tmp/b");
        b.source_profile = "echo-e2e".to_string();
        let seed_a = a.clone();
        let seed_b = b.clone();
        crate::session::Storage::new_unwatched("echo-e2e")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![seed_a, seed_b];
                Ok(())
            })
            .expect("seed");
        // Consume seed reload so lifecycle baseline has [a, b].
        assert!(
            !tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
                .await
                .expect("seed reload")
                .expect("closed")
        );

        let mut instances = vec![a.clone(), b.clone()];
        let baseline = instances.clone();
        let mut metadata = crate::server::reload::load_all_profiles(&state.file_watch)
            .unwrap()
            .metadata;
        let publication = tokio::sync::RwLock::new(());
        let transition = Arc::new(crate::session::StorageTransition::acquire().unwrap());
        let guard = publication.write().await;
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "echo-e2e".to_string(),
            crate::server::status_poll::PassiveTransitionWrites::for_test_unread(vec![a
                .id
                .clone()]),
        );
        // Hold the consumer gate until flush finishes registering the digest so the test
        // deterministically exercises echo suppression regardless of debounce timing.
        let hold = before_check_gate.write().await;
        crate::server::status_poll::flush_passive_transition_writes(
            state.file_watch.clone(),
            &mut instances,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            Some(crate::server::status_poll::PassiveEchoSuppression {
                baseline: &baseline,
                lifecycle: &state.lifecycle,
                self_writes: &state.disk_watch_self_writes,
            }),
        )
        .await
        .unwrap();
        drop(guard);
        drop(hold);
        let echo_ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("echo wake")
            .expect("closed");
        assert!(
            echo_ev,
            "pure passive flush echo must be skipped without a full reload"
        );

        // External delete of b must fail open, reload, and report Deleted.
        let keep_a = a.clone();
        crate::session::Storage::new_unwatched("echo-e2e")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![keep_a];
                Ok(())
            })
            .expect("delete b");
        let del_ev = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let ev = rx_ev.recv().await.expect("closed");
                if !ev {
                    break ev;
                }
            }
        })
        .await
        .expect("delete wake");
        assert!(!del_ev, "external delete must trigger full reload");
        let mut saw_deleted = false;
        while let Ok(Ok(change)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), rx_life.recv()).await
        {
            if change.kind == LifecycleKind::Deleted && change.session_id == b.id {
                saw_deleted = true;
                break;
            }
        }
        assert!(
            saw_deleted,
            "lifecycle subscribers must observe Deleted for b"
        );
        consumer.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disk_watcher_emits_deleted_when_passive_flush_absorbs_pre_load_delete() {
        use crate::session::lifecycle::LifecycleKind;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _ = crate::session::get_profile_dir("preload-del").expect("profile dir");
        let live = FileWatchService::new().expect("live svc");
        let state = test_support::build_test_app_state_configured(Vec::new(), |state| {
            test_support::replace_file_watch(state, live);
        });
        let mut rx_life = state.lifecycle.subscribe();
        let (tx_ev, mut rx_ev) = tokio::sync::mpsc::unbounded_channel();
        let before_check_gate = Arc::new(tokio::sync::RwLock::new(()));
        init_disk_watch_subscriptions(state.clone()).await;
        let consumer = tokio::spawn(disk_watcher_consumer_observed(
            state.clone(),
            Some(tx_ev),
            Some(before_check_gate.clone()),
        ));
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("bootstrap reload")
            .expect("closed");
        assert!(!first);

        let mut a = Instance::new("a", "/tmp/a");
        a.source_profile = "preload-del".to_string();
        let mut b = Instance::new("b", "/tmp/b");
        b.source_profile = "preload-del".to_string();
        let seed_a = a.clone();
        let seed_b = b.clone();
        crate::session::Storage::new_unwatched("preload-del")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![seed_a, seed_b];
                Ok(())
            })
            .expect("seed");
        assert!(
            !tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
                .await
                .expect("seed reload")
                .expect("closed")
        );

        let hold = before_check_gate.write().await;
        let keep_a = a.clone();
        crate::session::Storage::new_unwatched("preload-del")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![keep_a];
                Ok(())
            })
            .expect("external delete b");

        // Exercise the actual poll reload path reading disk after the external delete
        // while state.instances and state.lifecycle still hold [a, b].
        let loaded = crate::server::reload::load_all_profiles(&state.file_watch).unwrap();
        assert_eq!(loaded.instances.len(), 1);
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "preload-del".to_string(),
            crate::server::status_poll::PassiveTransitionWrites::for_test_unread(vec![a
                .id
                .clone()]),
        );
        reload_state_instances_from_disk(
            &state,
            loaded.instances.into(),
            Vec::new(),
            StatusSource::TmuxApplied,
            read_epoch,
            Ok(loaded.metadata),
            bundles,
        )
        .await;
        assert_eq!(state.instances.read().await.len(), 1);
        assert!(
            !state
                .disk_watch_self_writes
                .lock()
                .unwrap()
                .contains_key("preload-del"),
            "poll flush absorbing a pre-load external delete must not register a self-write digest"
        );
        drop(hold);

        let del_ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("delete wake")
            .expect("closed");
        assert!(
            !del_ev,
            "pre-load delete absorbed by poll flush must trigger a full reload"
        );
        let mut saw_deleted = false;
        while let Ok(Ok(change)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), rx_life.recv()).await
        {
            if change.kind == LifecycleKind::Deleted && change.session_id == b.id {
                saw_deleted = true;
                break;
            }
        }
        assert!(
            saw_deleted,
            "lifecycle subscribers must observe Deleted for b even after passive flush"
        );
        consumer.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disk_watcher_emits_deleted_when_lifecycle_lags_state_instances() {
        use crate::session::lifecycle::LifecycleKind;
        let temp = tempfile::tempdir().expect("tempdir");
        let _app_dir = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _ = crate::session::get_profile_dir("stale-life").expect("profile dir");
        let live = FileWatchService::new().expect("live svc");
        let state = test_support::build_test_app_state_configured(Vec::new(), |state| {
            test_support::replace_file_watch(state, live);
        });
        let mut rx_life = state.lifecycle.subscribe();
        let (tx_ev, mut rx_ev) = tokio::sync::mpsc::unbounded_channel();
        let before_check_gate = Arc::new(tokio::sync::RwLock::new(()));
        init_disk_watch_subscriptions(state.clone()).await;
        let consumer = tokio::spawn(disk_watcher_consumer_observed(
            state.clone(),
            Some(tx_ev),
            Some(before_check_gate.clone()),
        ));
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("bootstrap reload")
            .expect("closed");
        assert!(!first);

        let mut a = Instance::new("a", "/tmp/a");
        a.source_profile = "stale-life".to_string();
        let mut b = Instance::new("b", "/tmp/b");
        b.source_profile = "stale-life".to_string();
        let seed_a = a.clone();
        let seed_b = b.clone();
        crate::session::Storage::new_unwatched("stale-life")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![seed_a, seed_b];
                Ok(())
            })
            .expect("seed");
        assert!(
            !tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
                .await
                .expect("seed reload")
                .expect("closed")
        );

        let hold = before_check_gate.write().await;
        let keep_a = a.clone();
        crate::session::Storage::new_unwatched("stale-life")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![keep_a];
                Ok(())
            })
            .expect("external delete b");

        // First poll reload drops b from state.instances without calling observe_disk,
        // leaving state.lifecycle tracking [a, b].
        let first_poll = crate::server::reload::load_all_profiles(&state.file_watch).unwrap();
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        reload_state_instances_from_disk(
            &state,
            first_poll.instances.into(),
            Vec::new(),
            StatusSource::TmuxApplied,
            read_epoch,
            Ok(first_poll.metadata),
            Default::default(),
        )
        .await;
        assert_eq!(state.instances.read().await.len(), 1);

        // Second poll flush sees [a] in both baseline and loaded rows, yet must not
        // register a digest while state.lifecycle still tracks b.
        let second_poll = crate::server::reload::load_all_profiles(&state.file_watch).unwrap();
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "stale-life".to_string(),
            crate::server::status_poll::PassiveTransitionWrites::for_test_unread(vec![a
                .id
                .clone()]),
        );
        reload_state_instances_from_disk(
            &state,
            second_poll.instances.into(),
            Vec::new(),
            StatusSource::TmuxApplied,
            read_epoch,
            Ok(second_poll.metadata),
            bundles,
        )
        .await;
        assert!(
            !state
                .disk_watch_self_writes
                .lock()
                .unwrap()
                .contains_key("stale-life"),
            "passive flush must not register a digest while lifecycle tracker still holds b"
        );
        drop(hold);

        let del_ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx_ev.recv())
            .await
            .expect("delete wake")
            .expect("closed");
        assert!(
            !del_ev,
            "lagging lifecycle deletion must trigger a full reload"
        );
        let mut saw_deleted = false;
        while let Ok(Ok(change)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), rx_life.recv()).await
        {
            if change.kind == LifecycleKind::Deleted && change.session_id == b.id {
                saw_deleted = true;
                break;
            }
        }
        assert!(
            saw_deleted,
            "lifecycle subscribers must observe Deleted for b when lifecycle lags state.instances"
        );
        consumer.abort();
    }
}
