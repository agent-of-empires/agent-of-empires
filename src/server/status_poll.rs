//! The status poll loop and the passive transitions it decides and writes.

use crate::session::Instance;
use crate::session::Status;
use std::sync::Arc;

use super::idle_reap::reap_idle_sessions;
#[cfg(test)]
use super::reload::load_all_profiles;
use super::reload::{
    apply_tick_status_decisions, observed_transitions, reload_state_instances_from_disk,
    seed_tick_tracking, PriorTickTracking,
};
use super::session_identity::drain_session_id_updates_in_state;
use super::sleep_inhibit::update_sleep_inhibit;
use super::state::{AppState, StatusSource};
use super::structured_repair::live_structured_worker_records;
use crate::server::acp_reconciler;

/// What to do with one instance's status_poll_loop diff, once a genuine
/// `old != inst.status` transition (against the tick's `prev` snapshot) has
/// already been established by the caller.
pub(super) struct PassiveTransitionDecision {
    /// `None` for structured (ACP) sessions: their `status` isn't
    /// poller-authoritative (see the `is_structured()` guard in
    /// `update_status_with_metadata_inner`, and `apply_acp_overlay_inplace`,
    /// which is the sole authority for their status/timestamps). Persisting
    /// a patch here would write a bogus tmux-derived status to disk for a
    /// session the poller never actually controls. Locked by
    /// `decide_passive_transition_skips_patch_for_structured_session`
    /// (a `#[cfg(test)]` item; kept as a code-span rather than an
    /// intra-doc link that would degrade to literal text under
    /// `cargo doc`).
    patch: Option<crate::session::PassiveStatusPatch>,
    /// Always `false` for structured / ACP sessions: `should_mark_acp_unread`,
    /// driven off the live ACP turn-end event, is the sole producer of their
    /// automatic mark. See the gate in `decide_passive_transition`.
    mark_unread: bool,
}

/// Compute the passive-status write decision for one instance whose
/// `status` differs from the tick's `prev` snapshot. The full
/// contract lives on the return type at [`PassiveTransitionDecision`]:
/// `patch: None` for structured / ACP sessions (the ACP overlay is the
/// sole authority), and `mark_unread: true` only on a genuine
/// Running -> Idle for a *terminal* session when unread is enabled and the
/// row is not already unread.
pub(super) fn decide_passive_transition(
    inst: &Instance,
    old_status: Status,
    unread_enabled: bool,
) -> PassiveTransitionDecision {
    // Launch owns Starting until it commits or rolls back. A missing pane may
    // make the sampled row look Error/Stopped, but the poller has no authority
    // to overwrite either the pre-launch status or a row with a fresh durable
    // lifecycle reservation.
    let lifecycle_owned = inst.status == Status::Starting
        || inst.has_fresh_lifecycle_reservation(crate::time::Timestamp::now());
    let patch = (!inst.is_structured() && !lifecycle_owned)
        .then(|| crate::session::PassiveStatusPatch::from_instance(inst));
    // Structured rows are excluded for the same reason as the patch: the poll
    // loop has no authority over a paneless row, and since #3162 one never
    // reaches here anyway (it compares equal to `prev`, so `observed_transitions`
    // does not report it). `should_mark_acp_unread`, driven off the live ACP
    // `Stopped` event, is the sole producer for them; the gate is what stops a
    // later change to this loop from quietly re-marking from two daemon paths.
    let mark_unread = unread_enabled
        && !inst.is_structured()
        && !lifecycle_owned
        && old_status == Status::Running
        && inst.status == Status::Idle
        && !inst.unread;
    PassiveTransitionDecision { patch, mark_unread }
}

/// Passive observations batched by profile. Lifecycle generations protect
/// patches and their unread marks from concurrent lifecycle commits.
#[derive(Default)]
pub(super) struct PassiveTransitionWrites {
    patches: std::collections::HashMap<String, crate::session::PassiveStatusPatch>,
    unread_ids: Vec<String>,
}

#[cfg(test)]
impl PassiveTransitionWrites {
    pub(super) fn for_test_unread(unread_ids: Vec<String>) -> Self {
        Self {
            patches: std::collections::HashMap::new(),
            unread_ids,
        }
    }
}

/// Extract sorted lifecycle-relevant identity fields excluding passive `status`
/// and `unread`, which are the only fields `flush_passive_transition_writes` updates.
fn passive_lifecycle_fingerprint(
    instances: &[Instance],
    profile: &str,
) -> Vec<(
    String,
    String,
    bool,
    bool,
    Vec<String>,
    u64,
    String,
    String,
    String,
)> {
    let mut rows: Vec<_> = instances
        .iter()
        .filter(|inst| inst.source_profile == profile)
        .map(|inst| {
            let mut checkouts: Vec<String> = std::iter::once(inst.project_path.clone())
                .chain(inst.worktree_info.iter().map(|w| w.main_repo_path.clone()))
                .chain(inst.all_repos().iter().map(|r| r.source_path.clone()))
                .collect();
            checkouts.sort_unstable();
            (
                inst.id.clone(),
                inst.title.clone(),
                inst.is_archived(),
                inst.is_trashed(),
                checkouts,
                inst.lifecycle_generation,
                inst.group_path.clone(),
                inst.command.clone(),
                inst.tool.clone(),
            )
        })
        .collect();
    rows.sort();
    rows
}

/// State consulted before recording a self-write echo digest for a passive flush.
#[derive(Clone, Copy)]
pub(super) struct PassiveEchoSuppression<'a> {
    /// Canonical in-memory rows before the reload adopts `fresh`.
    pub(super) baseline: &'a [Instance],
    /// Lifecycle tracker whose settled rows must also match before suppressing wakes.
    pub(super) lifecycle: &'a super::lifecycle_feed::LifecycleFeed,
    /// Per-profile digest map checked by `disk_watcher_consumer`.
    pub(super) self_writes:
        &'a Arc<std::sync::Mutex<std::collections::HashMap<String, super::state::SelfWriteDigest>>>,
}

/// Apply passive writes and retain their exact rows/groups before publication.
pub(super) async fn flush_passive_transition_writes(
    file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    instances: &mut Vec<Instance>,
    metadata: &mut super::reload::CanonicalMetadata,
    bundles: std::collections::HashMap<String, PassiveTransitionWrites>,
    transition: &Arc<crate::session::StorageTransition>,
    _publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
    echo_suppression: Option<PassiveEchoSuppression<'_>>,
) -> Result<(), super::reload::ReloadFailure> {
    let self_writes = echo_suppression.map(|suppression| suppression.self_writes);
    let mut staged_digests: Vec<(String, Option<super::state::SelfWriteDigest>)> = Vec::new();
    for (
        profile,
        PassiveTransitionWrites {
            patches,
            unread_ids,
        },
    ) in bundles
    {
        let patch_count = patches.len();
        let unread_count = unread_ids.len();
        let before_lifecycle = echo_suppression
            .map(|suppression| passive_lifecycle_fingerprint(suppression.baseline, &profile));
        let file_watch = file_watch.clone();
        let storage_profile = profile.clone();
        let transition = transition.clone();
        let persisted = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let storage = crate::session::Storage::open(&storage_profile, file_watch)?;
            let (patches, rows, groups) =
                transition.update_with_snapshot(&storage, |insts, _| {
                    for inst in insts.iter_mut() {
                        if inst.is_structured() {
                            continue;
                        }
                        if let Some((id, patch)) = patches.get_key_value(&inst.id) {
                            inst.merge_passive_status_patch(id, patch);
                        }
                    }
                    for id in unread_ids {
                        let Some(inst) = insts.iter_mut().find(|inst| inst.id == id) else {
                            continue;
                        };
                        if inst.is_structured()
                            || patches.get(&id).is_some_and(|patch| {
                                patch.lifecycle_generation < inst.lifecycle_generation
                            })
                        {
                            continue;
                        }
                        inst.mark_unread();
                    }
                    Ok(patches)
                })?;
            let digest = storage
                .take_last_sessions_digest()
                .map(|(len, sha256)| super::state::SelfWriteDigest { len, sha256 });
            Ok((patches, rows, groups, digest))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        tracing::debug!(
            target: "session.store",
            profile = %profile,
            patches = patch_count,
            unread = unread_count,
            ok = persisted.is_ok(),
            "persisted passive-status batch"
        );
        let (patches, rows, groups, digest) = match persisted {
            Ok(val) => val,
            Err(error) => {
                if let Some(self_writes) = self_writes {
                    let mut map = self_writes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map.remove(&profile);
                    for (staged_profile, _) in staged_digests {
                        map.remove(&staged_profile);
                    }
                }
                return Err(super::reload::ReloadFailure {
                    health: crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::ProfileData,
                        profiles: vec![profile.clone()],
                    },
                    source: error,
                });
            }
        };
        if let (Some(before_lifecycle), Some(suppression)) = (before_lifecycle, echo_suppression) {
            let after_lifecycle = passive_lifecycle_fingerprint(&rows, &profile);
            let entry = if before_lifecycle == after_lifecycle
                && suppression
                    .lifecycle
                    .matches_profile_instances(&profile, &rows)
            {
                digest
            } else {
                None
            };
            staged_digests.push((profile.clone(), entry));
        }
        super::reload::replace_committed_profiles(
            instances,
            metadata,
            [(&profile, rows, groups)],
            |id| {
                patches
                    .contains_key(id)
                    .then_some(super::reload::StatusCommit::Passive)
            },
        )?;
    }
    if let Some(self_writes) = self_writes {
        // Entries carry no TTL; any non-matching, non-regular, or non-skipped disk read clears them.
        let mut map = self_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (profile, digest) in staged_digests {
            if let Some(digest) = digest {
                map.insert(profile, digest);
            } else {
                map.remove(&profile);
            }
        }
    }
    Ok(())
}

/// Drop entries whose session id is no longer live from the persistent
/// per-session reconciler maps the status loop owns. Without this sweep a
/// long-uptime daemon accumulates one entry per ever-observed instance id in
/// each map, so the footprint grows with lifetime-observed sessions rather than
/// with the live-session count (#2758).
///
/// The reconciler also retains these maps, but against its resume-eligible
/// subset (structured, not archived / snoozed / trashed / idle-dormant) and
/// only when the tmux scrape succeeds and the reconciler runs. This sweep runs
/// at the top of every tick against the full live-instance set, so deletion GC
/// is guaranteed even on a tick whose scrape fails, and entries for a session
/// that is merely paused (archived / snoozed / idle-dormant) are not needed to
/// be re-derived here.
pub(super) fn gc_reconciler_session_maps(
    live_ids: &std::collections::HashSet<&str>,
    attempted: &mut std::collections::HashSet<String>,
    respawn_history: &mut std::collections::HashMap<String, Vec<std::time::Instant>>,
    parked: &mut std::collections::HashSet<String>,
    resume_deferred: &mut std::collections::HashMap<String, super::acp_reconciler::ResumeDeferral>,
) {
    attempted.retain(|id| live_ids.contains(id.as_str()));
    respawn_history.retain(|id, _| live_ids.contains(id.as_str()));
    parked.retain(|id| live_ids.contains(id.as_str()));
    resume_deferred.retain(|id, _| live_ids.contains(id.as_str()));
}

async fn sample_sandbox_health(
    state: &AppState,
) -> Arc<std::collections::HashMap<String, super::reload::SandboxHealth>> {
    let candidates: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| {
            row.is_sandboxed()
                && !row.is_trashed()
                && !matches!(
                    row.status,
                    Status::Starting | Status::Creating | Status::Deleting
                )
                && !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
        })
        .filter_map(|row| {
            row.sandbox_info.as_ref().map(|sandbox| {
                (
                    row.id.clone(),
                    row.lifecycle_generation,
                    sandbox.container_name.clone(),
                )
            })
        })
        .collect();
    if candidates.is_empty() {
        return Arc::default();
    }
    match tokio::task::spawn_blocking(move || {
        let states = crate::containers::batch_container_health();
        candidates
            .into_iter()
            .filter_map(|(id, generation, container_name)| {
                states.get(&container_name).copied().map(|running| {
                    (
                        id,
                        super::reload::SandboxHealth {
                            generation,
                            container_name,
                            running,
                        },
                    )
                })
            })
            .collect()
    })
    .await
    {
        Ok(health) => Arc::new(health),
        Err(error) => {
            tracing::error!(target: "server.maintenance", %error, "sandbox health worker failed");
            Arc::default()
        }
    }
}

async fn refresh_sandbox_stores(state: &Arc<AppState>) {
    use crate::session::config::container_config::{self, CredentialFold};
    use crate::session::SessionStore;
    let candidates: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.is_sandboxed() && !row.is_trashed())
        .map(|row| row.id.clone())
        .collect();
    if candidates.is_empty() {
        return;
    }
    let auto_propagate = match tokio::task::spawn_blocking(|| {
        crate::session::Config::load().map(|config| config.skills.auto_propagate)
    })
    .await
    {
        Ok(Ok(enabled)) => enabled,
        result => {
            tracing::warn!(target: "server.maintenance", ?result, "sandbox refresh configuration unavailable");
            return;
        }
    };
    for id in candidates {
        if state.shutdown.is_cancelled() {
            return;
        }
        let namespace = state.profile_namespace.read().await;
        let worker_state = state.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _identity = crate::session::acquire_session_identity_lock()?;
            let profile = worker_state
                .instances
                .blocking_read()
                .iter()
                .find(|row| row.id == id)
                .map(|row| row.source_profile.clone());
            let Some(profile) = profile else {
                return Ok(());
            };
            let store = super::session_store::NativeSessionStore::open(
                worker_state.clone(),
                &profile,
                None,
            )?;
            let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&id)?;
            store.check_available()?;
            let Some(row) = store.load()?.into_iter().find(|row| row.id == id) else {
                return Ok(());
            };
            if !row.is_sandboxed()
                || row.is_trashed()
                || matches!(
                    row.status,
                    Status::Starting | Status::Creating | Status::Deleting
                )
                || row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
                || row.sandbox_store_generation < container_config::CURRENT_SANDBOX_STORE_GENERATION
            {
                return Ok(());
            }
            let config = store.configuration(Some(store.storage().profile()))?;
            let container = crate::containers::DockerContainer::from_session_id(&id);
            let command = row.get_tool_command();
            if row.predates_shared_credential(&container, &command, &config.session)? {
                return Ok(());
            }
            store.check_available()?;
            if worker_state.shutdown.is_cancelled() {
                return Ok(());
            }
            container_config::refresh_agent_configs_for_instance(
                &config,
                &id,
                &row.tool,
                Some(&command),
                CredentialFold::SeedOnly,
                auto_propagate,
            );
            Ok(())
        })
        .await;
        drop(namespace);
        match result {
            Ok(Ok(())) => {}
            result => {
                tracing::warn!(target: "server.maintenance", ?result, "sandbox store refresh failed")
            }
        }
    }
}

/// Slow maintenance never delays the native terminal sampler.
pub(super) async fn maintenance_loop(
    state: Arc<AppState>,
    health: tokio::sync::watch::Sender<
        Arc<std::collections::HashMap<String, super::reload::SandboxHealth>>,
    >,
) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut attempted_acp_spawns: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut acp_reap_cadence = acp_reconciler::ReapCadence::default();
    let mut last_session_idle_reap: Option<std::time::Instant> = None;
    let mut sleep_inhibitor: Option<Box<dyn crate::process::SleepInhibit>> = None;
    let mut last_sleep_inhibit_reconcile: Option<std::time::Instant> = None;
    let mut acp_respawn_history: std::collections::HashMap<String, Vec<std::time::Instant>> =
        std::collections::HashMap::new();
    let mut acp_parked: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut acp_resume_deferred = std::collections::HashMap::new();
    let mut acp_stop_notified = std::collections::HashSet::new();
    let mut last_container_check: Option<std::time::Instant> = None;
    let mut last_credential_refresh = std::time::Instant::now();
    let mut last_purge_recovery = std::time::Instant::now() - std::time::Duration::from_secs(30);
    loop {
        let mut rate_limit_parked = false;
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = interval.tick() => {}
            _ = state.acp_supervisor.rate_limit_parked() => rate_limit_parked = true,
        }
        // A fresh park is registered by this pass's resume step, so the reaper acts on it from
        // the next one; both run now instead of waiting out the reaper cadence.
        if rate_limit_parked {
            acp_reap_cadence.rate_limit = None;
        }
        {
            let rows = state.instances.read().await;
            let live_ids = rows.iter().map(|row| row.id.as_str()).collect();
            gc_reconciler_session_maps(
                &live_ids,
                &mut attempted_acp_spawns,
                &mut acp_respawn_history,
                &mut acp_parked,
                &mut acp_resume_deferred,
            );
        }
        if last_container_check
            .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(5))
        {
            health.send_replace(sample_sandbox_health(&state).await);
            last_container_check = Some(std::time::Instant::now());
        }
        if last_purge_recovery.elapsed() >= std::time::Duration::from_secs(30) {
            super::api::sessions::recover_pending_purges(&state).await;
            super::attach_project::recover_pending_moves(&state).await;
            last_purge_recovery = std::time::Instant::now();
        }
        if last_credential_refresh.elapsed() >= std::time::Duration::from_secs(1800) {
            refresh_sandbox_stores(&state).await;
            last_credential_refresh = std::time::Instant::now();
        }
        drain_session_id_updates_in_state(&state).await;
        acp_reconciler::reconcile_acp_workers(
            &state,
            &mut attempted_acp_spawns,
            &mut acp_reap_cadence,
            &mut acp_respawn_history,
            &mut acp_parked,
            &mut acp_resume_deferred,
            &mut acp_stop_notified,
        )
        .await;
        if rate_limit_parked {
            acp_reap_cadence.rate_limit = None;
        }
        reap_idle_sessions(&state, &mut last_session_idle_reap).await;
        update_sleep_inhibit(
            &state,
            &mut sleep_inhibitor,
            &mut last_sleep_inhibit_reconcile,
        )
        .await;
    }
}

pub(super) async fn status_poll_loop(
    state: Arc<AppState>,
    health: tokio::sync::watch::Receiver<
        Arc<std::collections::HashMap<String, super::reload::SandboxHealth>>,
    >,
) {
    status_poll_loop_observed(
        state,
        health,
        #[cfg(test)]
        None,
    )
    .await;
}

const STATUS_POLL_BASE_SUBSCRIBED_MS: u64 = 500;
const STATUS_POLL_SLOW_TICK_MS: u64 = 200;
const STATUS_POLL_FAST_TICK_MS: u64 = 120;
const STATUS_POLL_STEP_UP_MS: u64 = 500;
const STATUS_POLL_STEP_DOWN_MS: u64 = 250;
const STATUS_POLL_MAX_BACKOFF_MS: u64 = 1_500;
const STATUS_POLL_SLOW_STREAK_TRIGGER: u8 = 2;

/// Require consecutive slow ticks before each step-up of the subscribed poll
/// period, then decay smoothly once sampling ticks are fast again.
fn next_poll_period(base_ms: u64, current_ms: u64, sample_ms: u64, slow_streak: u8) -> (u64, u8) {
    let max_ms = STATUS_POLL_MAX_BACKOFF_MS.max(base_ms);
    let current = current_ms.clamp(base_ms, max_ms);
    if sample_ms > STATUS_POLL_SLOW_TICK_MS {
        let next_streak = slow_streak.saturating_add(1);
        if next_streak >= STATUS_POLL_SLOW_STREAK_TRIGGER {
            ((current + STATUS_POLL_STEP_UP_MS).min(max_ms), 0)
        } else {
            (current, next_streak)
        }
    } else if sample_ms <= STATUS_POLL_FAST_TICK_MS {
        (
            current
                .saturating_sub(STATUS_POLL_STEP_DOWN_MS)
                .max(base_ms),
            0,
        )
    } else {
        (current, 0)
    }
}

pub(super) async fn status_poll_loop_observed(
    state: Arc<AppState>,
    health: tokio::sync::watch::Receiver<
        Arc<std::collections::HashMap<String, super::reload::SandboxHealth>>,
    >,
    #[cfg(test)] completed: Option<tokio::sync::mpsc::UnboundedSender<()>>,
) {
    #[cfg(test)]
    struct TickCompleted(Option<tokio::sync::mpsc::UnboundedSender<()>>);
    #[cfg(test)]
    impl Drop for TickCompleted {
        fn drop(&mut self) {
            if let Some(sender) = &self.0 {
                _ = sender.send(());
            }
        }
    }
    let mut first = true;
    let mut sessions_cache = super::reload::ProfileSessionsCache::default();
    let mut current_subscribed_ms = STATUS_POLL_BASE_SUBSCRIBED_MS;
    let mut slow_streak: u8 = 0;
    loop {
        if !first {
            let period = if state.runtime.has_subscribers() {
                std::time::Duration::from_millis(current_subscribed_ms)
            } else {
                current_subscribed_ms = STATUS_POLL_BASE_SUBSCRIBED_MS;
                slow_streak = 0;
                std::time::Duration::from_secs(2)
            };
            tokio::select! {
                _ = state.shutdown.cancelled() => return,
                _ = state.runtime.wait_for_terminal_subscriber() => {},
                _ = tokio::time::sleep(period) => {},
            }
        }
        first = false;
        #[cfg(test)]
        let _completed = TickCompleted(completed.clone());
        let namespace = state.profile_namespace.read().await;
        let reload_lane = state.reload_lane.lock().await;
        let snapshot_guard = state.session_service.disk_reload_guard().await;
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let (mut prev, prev_tracking, supplementary_prev) = {
            let instances = state.instances.read().await;
            let cache = state
                .runtime_read_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prev: std::collections::HashMap<String, Status> = instances
                .iter()
                .map(|row| (row.id.clone(), row.status))
                .collect();
            let tracking: std::collections::HashMap<String, PriorTickTracking> = instances
                .iter()
                .map(|row| (row.id.clone(), PriorTickTracking::of(row)))
                .collect();
            let supplementary = super::reload::supplementary_tick_tracking(&cache);
            (prev, tracking, supplementary)
        };

        // Snapshot suppression BEFORE `batch_pane_metadata()` so a worker that unmarks
        // between the scrape and the per-instance decision cannot combine "pane missing"
        // metadata with a cleared mark and re-emit the phantom Error transition the
        // suppression exists to prevent.
        let suppressed_ids =
            crate::session::recovery::snapshot_recently_restarted(&state.recently_restarted);
        let file_watch_for_poll = state.file_watch.clone();
        let sandbox_health = health.borrow().clone();
        let updated = tokio::task::spawn_blocking(move || {
            let (mut loaded, mut metadata) = sessions_cache.load(&file_watch_for_poll);
            drop(snapshot_guard);
            let sample_started = std::time::Instant::now();
            seed_tick_tracking(&mut loaded.instances, &prev_tracking);
            crate::tmux::refresh_session_cache();
            let pane_metadata = crate::tmux::batch_pane_metadata();
            let pending = match crate::tmux::ToolSession::pending_retirement_targets() {
                Ok(pending) => pending,
                Err(source) => {
                    tracing::warn!(target: "server.status", %source, "tool retirement inventory is unavailable");
                    if metadata.is_ok() {
                        metadata = Err(super::reload::ReloadFailure {
                            health: crate::daemon::RuntimeHealth::Degraded {
                                code: crate::daemon::ReloadFailureCode::Metadata,
                                profiles: Vec::new(),
                            },
                            source,
                        });
                    }
                    Vec::new()
                }
            };
            if let Err(error) = &pane_metadata {
                tracing::warn!(
                    target: "server.status",
                    %error,
                    "holding tmux-backed statuses because pane metadata is unavailable",
                );
            }
            apply_tick_status_decisions(
                &mut loaded.instances,
                &mut prev,
                &prev_tracking,
                &suppressed_ids,
                pane_metadata.as_ref().ok(),
                &sandbox_health,
            );
            if let Ok(metadata) = &metadata {
                super::pane::seed_pending_tool_targets(&mut loaded.instances, &pending);
                let legacy_scope = super::pane::legacy_tool_scope_for_panes(
                    &loaded.instances,
                    &metadata.raw_tool_names,
                    pane_metadata.as_ref().ok(),
                );
                for row in &mut loaded.instances {
                    let tools = metadata
                        .auxiliary_tools
                        .get(&row.source_profile)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    super::pane::sample_panes(
                        row,
                        tools,
                        pane_metadata.as_ref().ok(),
                        legacy_scope.as_ref(),
                        Some(&pending),
                    );
                }
            }
            super::reload::apply_supplementary_tick(
                &mut loaded.cache,
                &supplementary_prev,
                pane_metadata.as_ref().ok(),
            );
            let sample_ms = sample_started.elapsed().as_millis() as u64;
            (
                loaded,
                metadata,
                live_structured_worker_records(),
                prev,
                sessions_cache,
                sample_ms,
            )
        })
        .await;

        let updated = match updated {
            Ok(updated) => updated,
            Err(error) => {
                tracing::error!(target: "server.status", %error, "session reload task failed");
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
        {
            let (mut loaded, metadata, live_worker_records, prev, returned_cache, sample_ms) =
                updated;
            if state.runtime.has_subscribers() {
                let (next_ms, next_streak) = next_poll_period(
                    STATUS_POLL_BASE_SUBSCRIBED_MS,
                    current_subscribed_ms,
                    sample_ms,
                    slow_streak,
                );
                current_subscribed_ms = next_ms;
                slow_streak = next_streak;
            } else {
                current_subscribed_ms = STATUS_POLL_BASE_SUBSCRIBED_MS;
                slow_streak = 0;
            }
            sessions_cache = returned_cache;
            let instances = &mut loaded.instances;
            let unread_enabled = crate::session::unread_enabled();
            let mut bundles: std::collections::HashMap<String, PassiveTransitionWrites> =
                std::collections::HashMap::new();
            for (idx, old) in observed_transitions(instances, &prev) {
                let inst = &instances[idx];

                let decision = decide_passive_transition(inst, old, unread_enabled);
                if decision.patch.is_none() && !decision.mark_unread {
                    continue;
                }
                let bundle = bundles.entry(inst.source_profile.clone()).or_default();
                if let Some(patch) = decision.patch {
                    bundle.patches.insert(inst.id.clone(), patch);
                }
                if decision.mark_unread {
                    bundle.unread_ids.push(inst.id.clone());
                }
            }
            let changes = reload_state_instances_from_disk(
                &state,
                loaded,
                live_worker_records,
                StatusSource::TmuxApplied,
                read_epoch,
                metadata,
                bundles,
            )
            .await;
            drop(reload_lane);
            drop(namespace);
            // A status move must be published before the next tick so status hooks see every
            // transition; idle ticks only request a publish.
            if let Some(since) = changes.iter().map(|change| change.publication_fence).max() {
                if let Err(error) = state.runtime.publish_after(&state, since).await {
                    tracing::error!(target: "server.status", %error, "terminal snapshot publication failed");
                }
            }
            for change in changes {
                if change.old == Status::Running && change.new == Status::Idle {
                    let candidate = {
                        let instances = state.instances.read().await;
                        instances
                            .iter()
                            .find(|row| row.id == change.instance_id)
                            .filter(|row| {
                                crate::session::smart_rename::terminal_smart_rename_candidate(row)
                            })
                            .map(|row| (row.source_profile.clone(), row.id.clone()))
                    };
                    if let Some((profile, id)) = candidate {
                        state.runtime.work.spawn(
                            "server.terminal_smart_rename",
                            crate::server::smart_rename::try_terminal_smart_rename(
                                state.clone(),
                                profile,
                                id,
                                false,
                            ),
                        );
                    }
                }
            }
            let ids: Vec<String> = {
                let instances = state.instances.read().await;
                instances.iter().map(|row| row.id.clone()).collect()
            };
            if let Err(error) = tokio::task::spawn_blocking(move || {
                crate::tmux::theme_background::sync(&ids);
            })
            .await
            {
                tracing::error!(target: "task.panic", %error, "tmux theme sync task failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn flush_test_rows(
        instances: &mut Vec<Instance>,
        bundles: std::collections::HashMap<String, PassiveTransitionWrites>,
    ) {
        let file_watch = crate::file_watch::FileWatchService::noop();
        let mut metadata = load_all_profiles(&file_watch).unwrap().metadata;
        let publication = tokio::sync::RwLock::new(());
        let transition = Arc::new(crate::session::StorageTransition::acquire().unwrap());
        let guard = publication.write().await;
        flush_passive_transition_writes(
            file_watch,
            instances,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            None,
        )
        .await
        .unwrap();
    }

    #[test]
    fn next_poll_period_uses_hysteresis_backoff_and_recovery() {
        let base = STATUS_POLL_BASE_SUBSCRIBED_MS;
        assert_eq!(next_poll_period(base, 500, 350, 0), (500, 1));
        assert_eq!(next_poll_period(base, 500, 350, 1), (1_000, 0));
        assert_eq!(next_poll_period(base, 1_000, 350, 0), (1_000, 1));
        assert_eq!(next_poll_period(base, 1_000, 350, 1), (1_500, 0));
        assert_eq!(next_poll_period(base, 1_500, 400, 1), (1_500, 0));
        assert_eq!(next_poll_period(base, 1_500, 150, 1), (1_500, 0));
        assert_eq!(next_poll_period(base, 1_500, 80, 1), (1_250, 0));
        assert_eq!(next_poll_period(base, 500, 50, 0), (500, 0));
    }

    #[test]
    fn decide_passive_transition_skips_patch_for_structured_session() {
        // Locks the CI regression from #2697: structured/ACP sessions
        // have no tmux pane for the poller to probe; their `status` is not
        // poller-authoritative (the ACP overlay is), so a disk/detected
        // mismatch must not be persisted as a passive status patch.
        let mut inst = Instance::new("acp-session", "/tmp/test");
        inst.runtime = crate::session::View::Structured;
        inst.status = Status::Idle;

        let decision = decide_passive_transition(&inst, Status::Starting, false);

        assert!(
            decision.patch.is_none(),
            "structured sessions must never get a passive status patch"
        );
    }

    #[test]
    fn decide_passive_transition_defers_starting_and_reserved_launches() {
        let mut starting = Instance::new("starting-session", "/tmp/starting");
        starting.status = Status::Starting;
        let decision = decide_passive_transition(&starting, Status::Running, true);
        assert!(decision.patch.is_none());
        assert!(!decision.mark_unread);

        starting
            .try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
        // Model the delayed pane-absent observation: the in-memory sample has
        // moved away from Starting, but launch still owns the durable row.
        starting.status = Status::Error;
        let decision = decide_passive_transition(&starting, Status::Starting, true);
        assert!(decision.patch.is_none());
        assert!(!decision.mark_unread);
    }

    #[test]
    fn decide_passive_transition_marks_unread_only_on_running_to_idle() {
        let mut inst = Instance::new("tmux-session", "/tmp/test");
        inst.status = Status::Idle;

        let decision = decide_passive_transition(&inst, Status::Running, true);
        assert!(decision.mark_unread);

        let decision = decide_passive_transition(&inst, Status::Waiting, true);
        assert!(
            !decision.mark_unread,
            "only a Running -> Idle transition marks unread"
        );

        inst.unread = true;
        let decision = decide_passive_transition(&inst, Status::Running, true);
        assert!(
            !decision.mark_unread,
            "already-unread sessions must not re-mark"
        );

        // #3181: a structured row's turn-end mark belongs to the live ACP
        // listener (`should_mark_acp_unread`), so the poll loop must not also
        // produce it. Paired with
        // `tick_reports_no_transition_for_a_structured_phantom` above, which
        // covers the other half: the tick never even reports such a row, so a
        // read structured session cannot be re-marked seconds after the user
        // read it (the #3162 defect).
        let mut structured = Instance::new("acp-session", "/tmp/test");
        structured.runtime = crate::session::View::Structured;
        structured.status = Status::Idle;
        let decision = decide_passive_transition(&structured, Status::Running, true);
        assert!(
            !decision.mark_unread,
            "structured turn-end unread is owned by the acp event listener"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flush_passive_transition_defers_unread_until_persist_ok() {
        let _app_dir = crate::session::test_support::isolate_app_dir();

        let profile = "flush-persist-failure";
        // Force the flock write to fail: making `sessions.json` a directory
        // makes the store's read-modify-write error out during `update`.
        // (`dir` is bound here but blocked below, after the metadata preload:
        // the preload reads this same profile, so it must run first.)
        let dir = crate::session::get_profile_dir(profile).expect("profile dir");

        let mut inst = Instance::new("idle-session", "/tmp/idle");
        inst.source_profile = profile.to_string();
        let id = inst.id.clone();
        let mut instances = vec![inst];

        let mut bundles: std::collections::HashMap<String, PassiveTransitionWrites> =
            std::collections::HashMap::new();
        bundles
            .entry(profile.to_string())
            .or_default()
            .unread_ids
            .push(id.clone());
        let file_watch = crate::file_watch::FileWatchService::noop();
        let mut metadata = load_all_profiles(&file_watch).unwrap().metadata;
        let publication = tokio::sync::RwLock::new(());
        let transition = Arc::new(crate::session::StorageTransition::acquire().unwrap());
        // Block the data file only now: the preload above must read this
        // profile successfully so the failure surfaces at persist time,
        // where the flush defers the unread mark, not at reload.
        std::fs::create_dir_all(dir.join("sessions.json")).expect("sessions.json dir");
        let guard = publication.write().await;
        let persisted = flush_passive_transition_writes(
            file_watch,
            &mut instances,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            None,
        )
        .await;
        assert!(
            persisted.is_err(),
            "blocking sessions.json must fail the passive-status persist"
        );
        assert!(
            !instances[0].unread,
            "a failed persist must not leave a phantom in-memory unread mark (see #2755)"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flush_passive_transition_routes_patches_per_profile() {
        let _app_dir = crate::session::test_support::isolate_app_dir();

        let old = crate::time::Timestamp::now() - crate::time::Duration::minutes(1);
        let new_ts = crate::time::Timestamp::now();

        let mut a1 = Instance::new("session-a", "/tmp/a");
        a1.source_profile = "flush-a".to_string();
        a1.status = Status::Running;
        a1.last_accessed_at = Some(old);
        let a1_id = a1.id.clone();

        let mut b1 = Instance::new("session-b", "/tmp/b");
        b1.source_profile = "flush-b".to_string();
        b1.status = Status::Idle;
        b1.last_accessed_at = Some(old);
        let b1_id = b1.id.clone();

        let seed_a = a1.clone();
        crate::session::Storage::new_unwatched("flush-a")
            .expect("storage")
            .update(move |instances, _groups| {
                *instances = vec![seed_a];
                Ok(())
            })
            .expect("seed write");
        let seed_b = b1.clone();
        crate::session::Storage::new_unwatched("flush-b")
            .expect("storage")
            .update(move |instances, _groups| {
                *instances = vec![seed_b];
                Ok(())
            })
            .expect("seed write");

        let mut bundles: std::collections::HashMap<String, PassiveTransitionWrites> =
            std::collections::HashMap::new();
        bundles
            .entry("flush-a".to_string())
            .or_default()
            .patches
            .insert(
                a1_id.clone(),
                crate::session::PassiveStatusPatch {
                    lifecycle_generation: 0,
                    status: Status::Idle,
                    idle_entered_at: None,
                    last_accessed_at: Some(new_ts),
                },
            );
        bundles
            .entry("flush-a".to_string())
            .or_default()
            .unread_ids
            .push(a1_id.clone());
        bundles
            .entry("flush-b".to_string())
            .or_default()
            .patches
            .insert(
                b1_id.clone(),
                crate::session::PassiveStatusPatch {
                    lifecycle_generation: 0,
                    status: Status::Running,
                    idle_entered_at: None,
                    last_accessed_at: Some(new_ts),
                },
            );

        let mut instances = vec![a1, b1];
        flush_test_rows(&mut instances, bundles).await;

        let disk_a = crate::session::Storage::new_unwatched("flush-a")
            .expect("storage")
            .load()
            .expect("load");
        let row_a = disk_a
            .iter()
            .find(|i| i.id == a1_id)
            .expect("a1 on flush-a disk");
        assert_eq!(
            row_a.status,
            Status::Idle,
            "profile A's patch must merge its status onto profile A's storage"
        );
        assert_eq!(
            row_a.last_accessed_at,
            Some(new_ts),
            "profile A's patch must merge its last_accessed_at onto profile A's storage"
        );
        assert!(row_a.unread, "the unread mark must be durable on disk");
        assert!(
            instances[0].unread,
            "a durable persist must mirror the unread mark into the live vec"
        );
        assert!(!instances[1].unread);

        let disk_b = crate::session::Storage::new_unwatched("flush-b")
            .expect("storage")
            .load()
            .expect("load");
        let row_b = disk_b
            .iter()
            .find(|i| i.id == b1_id)
            .expect("b1 on flush-b disk");
        assert_eq!(
            row_b.status,
            Status::Running,
            "profile B's patch must merge its status onto profile B's storage"
        );
        assert_eq!(
            row_b.last_accessed_at,
            Some(new_ts),
            "profile B's patch must merge its last_accessed_at onto profile B's storage"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flush_passive_records_digest_only_when_lifecycle_unchanged() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut a = Instance::new("eq-gate", "/tmp/eq-gate");
        a.source_profile = "eq-prof".to_string();
        let id = a.id.clone();
        let seed = a.clone();
        crate::session::Storage::new_unwatched("eq-prof")
            .expect("storage")
            .update(move |rows, _| {
                *rows = vec![seed];
                Ok(())
            })
            .expect("seed");
        let self_writes = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let lifecycle = crate::server::lifecycle_feed::LifecycleFeed::new();
        let file_watch = crate::file_watch::FileWatchService::noop();
        let loaded = load_all_profiles(&file_watch).unwrap();
        let mut metadata = loaded.metadata;
        lifecycle.observe_disk(lifecycle.commit_generation(), &loaded.instances.into());
        let publication = tokio::sync::RwLock::new(());
        let transition = Arc::new(crate::session::StorageTransition::acquire().unwrap());
        let guard = publication.write().await;

        let mut instances = vec![a.clone()];
        let baseline = instances.clone();
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "eq-prof".to_string(),
            PassiveTransitionWrites {
                patches: std::collections::HashMap::new(),
                unread_ids: vec![id.clone()],
            },
        );
        flush_passive_transition_writes(
            file_watch.clone(),
            &mut instances,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            Some(PassiveEchoSuppression {
                baseline: &baseline,
                lifecycle: &lifecycle,
                self_writes: &self_writes,
            }),
        )
        .await
        .unwrap();
        assert!(self_writes.lock().unwrap().contains_key("eq-prof"));

        // External delete absorbed by flush (baseline and lifecycle have [a, b], loaded/disk has [a])
        // must fail open and must not register a self-write digest.
        let mut b = Instance::new("deleted-ext", "/tmp/deleted-ext");
        b.source_profile = "eq-prof".to_string();
        let baseline_with_b = vec![a.clone(), b.clone()];
        let lifecycle_with_b = crate::server::lifecycle_feed::LifecycleFeed::new();
        lifecycle_with_b.observe_disk(
            lifecycle_with_b.commit_generation(),
            &baseline_with_b.clone().into(),
        );
        let mut loaded_without_b = vec![a.clone()];
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "eq-prof".to_string(),
            PassiveTransitionWrites {
                patches: std::collections::HashMap::new(),
                unread_ids: vec![id.clone()],
            },
        );
        flush_passive_transition_writes(
            file_watch.clone(),
            &mut loaded_without_b,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            Some(PassiveEchoSuppression {
                baseline: &baseline_with_b,
                lifecycle: &lifecycle_with_b,
                self_writes: &self_writes,
            }),
        )
        .await
        .unwrap();
        assert!(!self_writes.lock().unwrap().contains_key("eq-prof"));
        assert!(loaded_without_b[0].unread);

        // Even when the in-memory baseline already omits b, a lagging lifecycle tracker
        // that still tracks b must block echo suppression.
        let baseline_without_b = vec![a.clone()];
        let mut loaded_still_without_b = vec![a];
        let mut bundles = std::collections::HashMap::new();
        bundles.insert(
            "eq-prof".to_string(),
            PassiveTransitionWrites {
                patches: std::collections::HashMap::new(),
                unread_ids: vec![id],
            },
        );
        flush_passive_transition_writes(
            file_watch,
            &mut loaded_still_without_b,
            &mut metadata,
            bundles,
            &transition,
            &guard,
            Some(PassiveEchoSuppression {
                baseline: &baseline_without_b,
                lifecycle: &lifecycle_with_b,
                self_writes: &self_writes,
            }),
        )
        .await
        .unwrap();
        assert!(!self_writes.lock().unwrap().contains_key("eq-prof"));
    }
}
