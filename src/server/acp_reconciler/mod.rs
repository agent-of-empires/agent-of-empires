//! Structured view worker reconciler: each 2s tick brings on-disk session state and the supervisor's worker pool into agreement.

mod idle;
mod rate_limit;
mod resume;
#[cfg(test)]
pub(crate) use resume::seed_in_flight_status;
#[cfg(test)]
mod test_fixtures;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::AppState;
use crate::acp::event_store::EventStore;
use crate::daemon::AcpWorkerState;
use crate::session::Instance;

pub(crate) use rate_limit::install_rate_limit_continuation;
#[cfg(test)]
pub(crate) use rate_limit::{failover_in_flight, reap_rate_limit_resumes, ContinuationOutcome};
pub(crate) use rate_limit::{failover_target, FailoverSettings};
pub(crate) use rate_limit::{resume_rate_limited, QuotaDelivery, QuotaResume};
pub(crate) use resume::{trigger_resume_background, trigger_resume_observing, ResumeTrigger};

use resume::{resume_one, ResumeTarget};

/// Crash-loop budget (#1945): temporary admission and capacity refusals refund their entry.
/// Exhaustion parks a session until explicit retry.
const RECONCILER_MAX_RESPAWNS_IN_WINDOW: usize = 5;
const RECONCILER_RESPAWN_WINDOW: Duration = Duration::from_secs(60);

/// Parallel resume cap; each claude-agent-acp boot is memory-heavy (#1088).
const MAX_CONCURRENT_RESUMES: u32 = 4;

/// Records a resume attempt and reports whether the respawn budget is spent.
/// An over-budget attempt is not recorded, so the history stays pinned at the cap.
fn record_and_check_respawn_budget(
    history: &mut HashMap<String, Vec<Instant>>,
    id: &str,
    now: Instant,
) -> bool {
    if !history.contains_key(id) {
        history.insert(id.to_string(), Vec::new());
    }
    let entry = history.get_mut(id).expect("inserted above when missing");
    entry.retain(|t| now.duration_since(*t) < RECONCILER_RESPAWN_WINDOW);
    if entry.len() >= RECONCILER_MAX_RESPAWNS_IN_WINDOW {
        return true;
    }
    entry.push(now);
    false
}

fn refund_respawn_attempt(history: &mut HashMap<String, Vec<Instant>>, id: &str) {
    if let Some(entries) = history.get_mut(id) {
        entries.pop();
        if entries.is_empty() {
            history.remove(id);
        }
    }
}

/// Clean slate for `id`: re-armed, un-parked, budget and capacity marker reset.
fn forget_session_budget(
    id: &str,
    attempted: &mut HashSet<String>,
    parked: &mut HashSet<String>,
    respawn_history: &mut HashMap<String, Vec<Instant>>,
    resume_deferred: &mut HashMap<String, ResumeDeferral>,
) {
    attempted.remove(id);
    parked.remove(id);
    respawn_history.remove(id);
    resume_deferred.remove(id);
}

/// Banner for a parked session. A missing project path embeds the
/// `ProjectPathMissing` Display text so the web routes to the moved-cwd remediation (#2260).
fn park_message(project_path: &str) -> String {
    let base = format!(
        "Structured view worker failed to stay up after {} restart attempts in {}s; auto-respawn paused.",
        RECONCILER_MAX_RESPAWNS_IN_WINDOW,
        RECONCILER_RESPAWN_WINDOW.as_secs(),
    );
    if !std::path::Path::new(project_path).exists() {
        format!("{base} project path no longer exists: {project_path}")
    } else {
        format!("{base} Retry from the dashboard once the underlying issue is fixed.")
    }
}

/// Banner for a session whose queued prompts wait behind a durable stop.
const STOP_FENCE_MESSAGE: &str = "Structured view worker was stopped (aoe acp stop); queued prompts wait until the session is started again.";

#[derive(Debug, Clone)]
pub struct ResumeDeferral {
    entry: DeferredResume,
}

#[derive(Debug, Clone)]
enum DeferredResume {
    Capacity,
    Unavailable {
        scope: crate::acp::state::NativeObservationScope,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
        originating_epoch: Option<u64>,
    },
}

impl ResumeDeferral {
    pub(crate) fn capacity() -> Self {
        Self {
            entry: DeferredResume::Capacity,
        }
    }
}

#[derive(Debug, Clone)]
enum ResumeOutcome {
    Attached,
    /// Attachment, retirement or launch prep lost a race; retry next tick unless parked.
    Retry,
    /// No admission occurred; refund only the attempt charged by this tick.
    RegistryBusy,
    /// A purge fenced admission; re-arm without charging the crash-loop budget.
    AdmissionDeferred,
    /// Spawn finished with or without error; `attempted` stays set so a
    /// permanently failing spawn does not loop.
    SpawnFinished,
    /// `CapacityFull` is transient, not a crash: re-arm and publish the banner
    /// once. `message` is its Display, matched by the front-end regex (#1027).
    CapacityDeferred {
        message: String,
        source_profile: String,
        lifecycle_generation: u64,
    },
    Unavailable {
        scope: Option<crate::acp::state::NativeObservationScope>,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
        originating_epoch: Option<u64>,
    },
}

#[cfg(test)]
type ResumeDispatchGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
#[cfg(test)]
static RESUME_DISPATCH_GATE: std::sync::Mutex<Option<ResumeDispatchGate>> =
    std::sync::Mutex::new(None);
fn refund_tick_budget(respawn_history: &mut HashMap<String, Vec<Instant>>, id: &str) {
    if let Some(entries) = respawn_history.get_mut(id) {
        entries.pop();
        if entries.is_empty() {
            respawn_history.remove(id);
        }
    }
}

async fn defer_control_refusal(
    state: &Arc<AppState>,
    id: &str,
    scope: crate::acp::state::NativeObservationScope,
    refusal: crate::process::worker_registry::ControlAdmissionRefusal,
    originating_epoch: Option<u64>,
    deferred: &mut HashMap<String, ResumeDeferral>,
) {
    let same = deferred.get(id).is_some_and(|entry| match &entry.entry {
        DeferredResume::Unavailable {
            scope: previous,
            refusal: previous_refusal,
            ..
        } => previous.context == scope.context && *previous_refusal == refusal,
        DeferredResume::Capacity => false,
    });
    if !same
        && state
            .acp_supervisor
            .publish_control_refusal(id, &scope, refusal, originating_epoch)
            .await
    {
        deferred.insert(
            id.to_owned(),
            ResumeDeferral {
                entry: DeferredResume::Unavailable {
                    scope,
                    refusal,
                    originating_epoch,
                },
            },
        );
    }
}

/// When each cadence-gated pass last ran.
#[derive(Default)]
pub struct ReapCadence {
    pub idle: Option<Instant>,
    pub rate_limit: Option<Instant>,
    pub terminal_repair: Option<Instant>,
}

fn due(last: &mut Option<Instant>, interval: Duration) -> bool {
    if last.is_some_and(|t| t.elapsed() < interval) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// Structured and not archived, snoozed or trashed.
fn is_untriaged_structured(i: &Instance) -> bool {
    i.is_structured()
        && i.terminal_handoff.is_none()
        && !i.is_archived()
        && !i.is_snoozed()
        && !i.is_trashed()
}

/// Eligible for a reconciler-driven worker.
pub(super) fn is_resumable(i: &Instance) -> bool {
    is_untriaged_structured(i) && !i.is_idle_dormant() && i.launch_is_finalized()
}

/// `(user-prompt turn, agent-initiated turn)` open in the log; `None` when unreadable.
/// Only the first goes to attach: a runner replays the completion of its last user
/// prompt on every attach, which would close an agent-initiated turn mid-flight.
fn open_turn_kinds(store: &EventStore, id: &str) -> Option<(bool, bool)> {
    Some((
        store.try_in_flight_turn(id)?,
        store.has_open_agent_turn(id)?,
    ))
}

/// `query_store` after the writer has stored every queued worker event: a probe that
/// gates a stop or replacement must not miss work still in the write queue.
async fn query_flushed<T: Send + 'static>(
    supervisor: &Arc<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
    store: &Arc<EventStore>,
    id: &str,
    what: &str,
    f: impl FnOnce(&EventStore, &str) -> T + Send + 'static,
) -> Option<T> {
    let supervisor = Arc::clone(supervisor);
    query_store(store, id, what, move |s, id| {
        supervisor.flush_events();
        f(s, id)
    })
    .await
}

/// Runs a blocking event-store query for `id` off the runtime; `None` (logged) if the task panicked.
async fn query_store<T: Send + 'static>(
    store: &Arc<EventStore>,
    id: &str,
    what: &str,
    f: impl FnOnce(&EventStore, &str) -> T + Send + 'static,
) -> Option<T> {
    let store = Arc::clone(store);
    let owned = id.to_string();
    match tokio::task::spawn_blocking(move || f(&store, &owned)).await {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", session = %id, error = %e, "{what} probe failed");
            None
        }
    }
}

/// Resolves a config value once per distinct profile, off the runtime.
async fn resolve_per_profile<T: Send + 'static>(
    profiles: impl Iterator<Item = String>,
    pick: fn(&crate::session::config::Config) -> T,
) -> HashMap<String, T> {
    let distinct: HashSet<String> = profiles.collect();
    tokio::task::spawn_blocking(move || {
        distinct
            .into_iter()
            .map(|p| {
                let value =
                    pick(&crate::session::config::profile_config::resolve_config_or_warn(&p));
                (p, value)
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub async fn reconcile_acp_workers(
    state: &Arc<AppState>,
    attempted: &mut HashSet<String>,
    cadence: &mut ReapCadence,
    respawn_history: &mut HashMap<String, Vec<Instant>>,
    parked: &mut HashSet<String>,
    resume_deferred: &mut HashMap<String, ResumeDeferral>,
    stop_notified: &mut HashSet<String>,
) {
    let supervisor = &state.acp_supervisor;
    supervisor.settle_fork_rejections().await;
    supervisor.retry_pending_teardowns().await;
    crate::server::api::recover_pending_terminal_handoffs(
        state,
        crate::server::api::HandoffRecovery::Maintenance,
    )
    .await;

    // Before the reaper, so this tick's reaper tears down the drained handle.
    resume::respawn_drained_stale_workers(state).await;

    // `aoe acp stop|kill|restart` runs out of process; the reaper surfaces it
    // and returns restart ids, which, like respawn requests (#2109), get a clean slate.
    for id in supervisor.reap_user_stopped().await {
        forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
    }
    crate::server::acp_events::commit_background_bindings(state).await;
    for id in supervisor.take_respawn_requests() {
        // A teardown in flight settles later; the request waits for it, or the
        // loop below would pin the session as attempted.
        if matches!(
            supervisor.worker_state(&id).await,
            AcpWorkerState::Resuming | AcpWorkerState::Stopping
        ) {
            supervisor.request_respawn(&id);
            continue;
        }
        forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
    }
    for (id, failure) in supervisor.take_startup_failures() {
        match failure {
            crate::acp::supervisor::StartupFailure::Retry => {
                attempted.remove(&id);
            }
            crate::acp::supervisor::StartupFailure::ForkRejected(receipt) => {
                let matches = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .is_some_and(|row| receipt.matches_postimage(row));
                if matches && !supervisor.fork_rejection_superseded(&id, &receipt) {
                    let current = state
                        .session_service
                        .native_control_projection(&id, None, 0)
                        .await;
                    if current
                        .context()
                        .is_none_or(|context| context == receipt.context())
                    {
                        attempted.insert(id.clone());
                        parked.insert(id);
                    }
                }
            }
        }
    }
    for id in supervisor.take_respawned_in_place() {
        resume::requeue_interrupted_monitor(state, &id).await;
    }

    // The idle reap runs before the snapshot so a newly dormant session is not
    // respawned, and before terminal repair so it keeps its own terminal.
    if due(&mut cadence.idle, idle::IDLE_REAP_INTERVAL) {
        idle::reap_idle_workers(state).await;
    }
    if due(&mut cadence.terminal_repair, idle::TERMINAL_REPAIR_INTERVAL) {
        idle::repair_missing_terminal(state).await;
    }
    if due(
        &mut cadence.rate_limit,
        rate_limit::RATE_LIMIT_RESUME_INTERVAL,
    ) {
        rate_limit::reap_rate_limit_resumes(state, attempted, parked).await;
    }

    // Triaged sessions are excluded so an archive/snooze teardown is not undone (#1581).
    let (targets, with_queued_prompts, queued_not_stopped): (
        Vec<ResumeTarget>,
        HashSet<String>,
        HashSet<String>,
    ) = {
        let instances = state.instances.read().await;
        // A rolled-back Retry's owner waits for its new worker's next frame, which a deleted row
        // never sends. Every row counts here, not only `targets`: a triaged row can still be one.
        state
            .retry_starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| instances.iter().any(|i| i.id == *id));
        (
            instances
                .iter()
                .filter(|i| is_resumable(i))
                .map(ResumeTarget::from_instance)
                .collect(),
            instances
                .iter()
                .filter(|i| !i.queued_prompts.is_empty())
                .map(|i| i.id.clone())
                .collect(),
            instances
                .iter()
                .filter(|i| {
                    !i.queued_prompts.is_empty() && i.status != crate::session::Status::Stopped
                })
                .map(|i| i.id.clone())
                .collect(),
        )
    };
    let live: HashSet<&String> = targets.iter().map(|t| &t.id).collect();
    attempted.retain(|id| live.contains(id));
    parked.retain(|id| live.contains(id));
    respawn_history.retain(|id, _| live.contains(id));
    resume_deferred.retain(|id, _| live.contains(id));
    stop_notified
        .retain(|id| live.contains(id) && crate::process::worker_registry::stop_requested(id));

    // Must precede scheduling: capacity counts registry entries, so dead
    // entries would block legitimate spawns.
    sweep_orphan_workers(state, &live).await;
    readopt_orphan_runners(state, attempted).await;
    drain_pending_initial_turns(state).await;
    drain_queued_prompts(state).await;

    let login = &state.session_service.sandbox_login;
    for id in release_logged_in(state, login.held_ids()).await {
        if with_queued_prompts.contains(&id) {
            let Some(park) = query_store(
                &state.acp_event_store,
                &id,
                "login queue release",
                |store, id| store.rate_limit_park(id),
            )
            .await
            else {
                continue;
            };
            if let Some(park) = park {
                let Some(submission) = state.session_service.try_prompt_submission(&id).await
                else {
                    continue;
                };
                rate_limit::schedule_quota_release(
                    state.clone(),
                    id.clone(),
                    submission,
                    rate_limit::QuotaResume::LoginQueue { park_seq: park.seq },
                );
                continue;
            }
        }
        login.release(&id);
        forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
    }

    let mut tasks = Vec::new();
    for mut target in targets {
        let id = target.id.clone();
        match supervisor.resume_deferred(&id).await {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                tracing::debug!(target: "acp.supervisor", session = %id, %error,
                    "retained construction remains governed by its existing lease");
                continue;
            }
        }
        // A session with a queue and no worker is retried under the normal
        // budget, whatever its status short of Stopped (a failed spawn leaves
        // Error): an earlier attempt must not strand the queue (#5200).
        let retry_for_queue = attempted.contains(&id)
            && queued_not_stopped.contains(&id)
            && supervisor.worker_state(&id).await == AcpWorkerState::Absent;
        let worker_state = supervisor.worker_state(&id).await;
        let previous = resume_deferred
            .get(&id)
            .and_then(|entry| match &entry.entry {
                DeferredResume::Unavailable {
                    scope,
                    refusal,
                    originating_epoch,
                } => Some((scope.clone(), *refusal, *originating_epoch)),
                DeferredResume::Capacity => None,
            });
        if worker_state == AcpWorkerState::Absent
            || (worker_state == AcpWorkerState::Resuming && previous.is_some())
        {
            if let Err(error) = target
                .freeze_native_scope(previous.as_ref().map(|(scope, _, _)| scope.clone()))
                .await
            {
                tracing::debug!(target: "acp.supervisor", session = %id, %error,
                    "native scope changed before resume admission");
                continue;
            }
            let scope = target
                .native_scope
                .as_ref()
                .expect("frozen native scope")
                .clone();
            let previous = previous.filter(|(old, _, _)| old.context == scope.context);
            let probe_id = id.clone();
            let refusal = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let registry = crate::process::worker_registry::try_registry_lock(&probe_id)?
                    .ok_or(crate::process::worker_registry::RegistryBusy)?;
                if let Some((_, refusal, epoch)) = previous {
                    if registry.refusal_still_applies(&refusal) {
                        return Ok(Some((refusal, epoch)));
                    }
                }
                Ok(registry
                    .control_admission()
                    .err()
                    .map(|refusal| (refusal, None)))
            })
            .await;
            match refusal {
                Ok(Ok(Some((refusal, epoch)))) => {
                    defer_control_refusal(state, &id, scope, refusal, epoch, resume_deferred).await;
                    attempted.remove(&id);
                    continue;
                }
                Ok(Ok(None)) => {
                    if resume_deferred.get(&id).is_some_and(|entry| {
                        matches!(&entry.entry, DeferredResume::Unavailable { .. })
                    }) {
                        resume_deferred.remove(&id);
                        attempted.remove(&id);
                    }
                }
                Ok(Err(error)) => {
                    tracing::debug!(target: "acp.supervisor", session = %id, %error,
                        "control admission deferred without charging resume budget");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(target: "acp.supervisor", session = %id, %error,
                        "control admission observation failed");
                    continue;
                }
            }
        }
        // A stop fences automatic resumes, but is not a crash-loop park.
        if crate::process::worker_registry::stop_requested(&id) {
            if with_queued_prompts.contains(&id)
                && !stop_notified.contains(&id)
                && crate::server::api::publish_startup_error_if_current(
                    state,
                    &id,
                    &target.source_profile,
                    target.lifecycle_generation,
                    STOP_FENCE_MESSAGE.to_string(),
                )
                .await
            {
                // Logged once per notice; a refused publication retries next tick.
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    "holding queued prompts: the worker was stopped and waits for an explicit start"
                );
                stop_notified.insert(id.clone());
            }
            attempted.insert(id);
            continue;
        }
        if let Some(park) = query_store(
            &state.acp_event_store,
            &id,
            "rate-limit hold",
            |store, id| store.rate_limit_park(id),
        )
        .await
        .flatten()
        {
            if park.cap_reached
                && with_queued_prompts.contains(&id)
                && !login.is_held(&id)
                && !parked.contains(&id)
            {
                rate_limit::schedule_capped_queue(state, &id, park.seq).await;
            }
            attempted.insert(id.clone());
            continue;
        }
        if attempted.contains(&id) {
            // A restart marker can land after the reaper ran: add-project (#3103)
            // writes it only once the moved workspace is durable.
            let restart_marker = supervisor.worker_state(&id).await != AcpWorkerState::Stopping
                && supervisor.take_late_restart_marker(&id);
            if !retry_for_queue && !restart_marker {
                continue;
            }
            if restart_marker {
                forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
            }
        }
        match supervisor.worker_state(&id).await {
            AcpWorkerState::Running | AcpWorkerState::Resuming => {
                // Current ownership clears crash bookkeeping only after quota hold ends.
                forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
                attempted.insert(id);
                continue;
            }
            AcpWorkerState::Stopping => {
                attempted.insert(id);
                continue;
            }
            AcpWorkerState::Absent => {}
        }
        if parked.contains(&id) {
            attempted.insert(id);
            continue;
        }
        // Waiting on the sandbox login spends no respawn budget.
        if login.is_held(&id) {
            attempted.insert(id);
            continue;
        }
        // Probed before the respawn budget is charged: a failure retries on the next pass,
        // unpinned and uncharged. Replacing a dead runner
        // without closing its orphaned turn would leave the session Running.
        let Some((in_flight, agent_turn)) = query_flushed(
            &state.acp_supervisor,
            &state.acp_event_store,
            &id,
            "open turn",
            open_turn_kinds,
        )
        .await
        .flatten() else {
            continue;
        };
        target.in_flight_turn = in_flight;
        target.agent_turn_open = agent_turn;
        // A failed probe counts as busy so a stale runner is not replaced under live work.
        target.holds_live_work = in_flight
            || agent_turn
            || query_flushed(
                &state.acp_supervisor,
                &state.acp_event_store,
                &id,
                "live work",
                |s, id| s.holds_live_work(id),
            )
            .await
            .flatten()
            .unwrap_or(true);
        if record_and_check_respawn_budget(respawn_history, &id, Instant::now()) {
            tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                max_respawns = RECONCILER_MAX_RESPAWNS_IN_WINDOW,
                window_secs = RECONCILER_RESPAWN_WINDOW.as_secs(),
                "structured-view worker respawn budget exhausted; parking session"
            );
            if parked.insert(id.clone()) {
                crate::server::api::publish_startup_error_if_current(
                    state,
                    &id,
                    &target.source_profile,
                    target.lifecycle_generation,
                    park_message(&target.project_path),
                )
                .await;
            }
            attempted.insert(id);
            continue;
        }
        attempted.insert(id);
        tasks.push(target);
    }
    if tasks.is_empty() {
        return;
    }

    let resume_limit = MAX_CONCURRENT_RESUMES
        .min(state.acp_supervisor.max_concurrent_workers())
        .max(1);
    let semaphore = Arc::new(Semaphore::new(resume_limit as usize));
    let mut set: JoinSet<(String, ResumeOutcome)> = JoinSet::new();
    #[cfg(test)]
    let gate = { RESUME_DISPATCH_GATE.lock().unwrap().take() };
    #[cfg(test)]
    if let Some((entered, release)) = gate {
        let _ = entered.send(());
        let _ = release.await;
    }
    for target in tasks {
        let state = Arc::clone(state);
        let sem = Arc::clone(&semaphore);
        set.spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return (target.id, ResumeOutcome::SpawnFinished);
            };
            let id = target.id.clone();
            (id, resume_one(state, target).await)
        });
    }

    while let Some(result) = set.join_next().await {
        match result {
            Ok((id, ResumeOutcome::RegistryBusy)) => {
                refund_tick_budget(respawn_history, &id);
                attempted.remove(&id);
            }
            Ok((id, ResumeOutcome::Retry)) => {
                if !parked.contains(&id) {
                    attempted.remove(&id);
                }
            }
            Ok((id, ResumeOutcome::AdmissionDeferred)) => {
                refund_respawn_attempt(respawn_history, &id);
                attempted.remove(&id);
            }
            Ok((
                id,
                ResumeOutcome::CapacityDeferred {
                    message,
                    source_profile,
                    lifecycle_generation,
                },
            )) => {
                refund_respawn_attempt(respawn_history, &id);
                // Never pin: `attempted` would skip the session forever.
                attempted.remove(&id);
                // `publish_startup_error` does not dedup, so publish once per transition.
                if !resume_deferred
                    .get(&id)
                    .is_some_and(|entry| matches!(&entry.entry, DeferredResume::Capacity))
                {
                    resume_deferred.insert(id.clone(), ResumeDeferral::capacity());
                    crate::server::api::publish_startup_error_if_current(
                        state,
                        &id,
                        &source_profile,
                        lifecycle_generation,
                        message,
                    )
                    .await;
                }
            }
            Ok((
                id,
                ResumeOutcome::Unavailable {
                    scope,
                    refusal,
                    originating_epoch,
                },
            )) => {
                refund_respawn_attempt(respawn_history, &id);
                attempted.remove(&id);
                if let Some(scope) = scope {
                    defer_control_refusal(
                        state,
                        &id,
                        scope,
                        refusal,
                        originating_epoch,
                        resume_deferred,
                    )
                    .await;
                }
            }
            Ok((id, ResumeOutcome::Attached | ResumeOutcome::SpawnFinished)) => {
                resume_deferred.remove(&id);
            }
            Err(e) => {
                tracing::error!(target: "acp.supervisor", "resume task panicked: {e}");
            }
        }
    }
}

/// Held ids whose launch would now pass the login gate, or whose row is gone or
/// triaged (archived, snoozed, trashed) and so no longer waits on a launch.
async fn release_logged_in(state: &Arc<AppState>, held: Vec<String>) -> Vec<String> {
    if held.is_empty() {
        return Vec::new();
    }
    let rows: Vec<(String, Option<Instance>)> = {
        let instances = state.instances.read().await;
        held.into_iter()
            .map(|id| {
                let row = instances
                    .iter()
                    .find(|i| i.id == id && is_untriaged_structured(i))
                    .cloned();
                (id, row)
            })
            .collect()
    };
    // The release check reads only what the session already holds (its fresh hook
    // resolution, never a hook run per tick): a held session whose `before_start` hook starts
    // emitting a key is released by the next send or launch attempt, which re-resolves the
    // hook, not by this tick.
    let release_state = Arc::clone(state);
    tokio::task::spawn_blocking(move || logged_in_ids(&release_state, rows))
        .await
        .unwrap_or_default()
}

/// One launch configuration and repository `session` settings per distinct profile and
/// project within the pass: the next pass reads the files again.
fn logged_in_ids(state: &Arc<AppState>, rows: Vec<(String, Option<Instance>)>) -> Vec<String> {
    type Resolved = anyhow::Result<(
        crate::session::LaunchConfig,
        crate::session::config::SessionConfig,
    )>;
    let mut resolved: HashMap<(String, String), Resolved> = HashMap::new();
    rows.into_iter()
        .filter(|(_, row)| {
            row.as_ref().is_none_or(|i| {
                // A store that cannot be read keeps the session held.
                let config = resolved
                    .entry((i.source_profile.clone(), i.project_path.clone()))
                    .or_insert_with(|| {
                        crate::server::session_store::NativeSessionStore::open(
                            state.clone(),
                            &i.source_profile,
                            None,
                        )
                        .and_then(|native| {
                            use crate::session::SessionStore;
                            let project = std::path::Path::new(&i.project_path);
                            let launch = (&native as &dyn SessionStore).launch_configuration(project)?;
                            let session =
                                crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                                    &i.effective_profile(),
                                    project,
                                )
                                .session;
                            Ok((launch, session))
                        })
                    });
                config.as_ref().is_ok_and(|(config, session)| {
                    i.ensure_sandbox_login_with(config, Some(session)).is_ok()
                })
            })
        })
        .map(|(id, _)| id)
        .collect()
}

/// Spawns the pending-initial-turn drain (#2897) for sessions with a live worker,
/// and the terminal drain for terminal sessions.
async fn drain_pending_initial_turns(state: &Arc<AppState>) {
    let candidates: Vec<String> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                is_resumable(i)
                    && i.pending_initial_turn
                        .as_ref()
                        .is_some_and(|turn| state.session_service.turn_is_deliverable(&i.id, turn))
            })
            .map(|i| i.id.clone())
            .collect()
    };
    for id in candidates {
        if !state.acp_supervisor.is_running(&id).await {
            continue;
        }
        let service = Arc::clone(&state.session_service);
        crate::task_util::spawn_supervised(
            "acp.pending_initial_turn_drain",
            crate::task_util::PanicPolicy::Log,
            async move { service.drain_pending_initial_turn(&id).await },
        );
    }
    // Terminal rows whose create-time delivery was cut short by a restart.
    let terminal: Vec<String> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                !i.is_structured()
                    && i.pending_initial_turn.as_ref().is_some_and(|turn| {
                        turn.is_creation_prompt()
                            && state.session_service.turn_is_deliverable(&i.id, turn)
                    })
            })
            .map(|i| i.id.clone())
            .collect()
    };
    for id in terminal {
        let service = Arc::clone(&state.session_service);
        crate::task_util::spawn_supervised(
            "tmux.pending_initial_turn_drain",
            crate::task_util::PanicPolicy::Log,
            async move { service.drain_terminal_initial_turn(&id).await },
        );
    }
}

/// Delivers idle sessions' server-owned prompt queues with no client tab open.
/// The drain must never hold `instance_lock` while waiting on a resume (#3621).
async fn drain_queued_prompts(state: &Arc<AppState>) {
    let candidates: Vec<(String, bool)> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                !i.queued_prompts.is_empty()
                    && matches!(
                        i.status,
                        crate::session::Status::Idle
                            | crate::session::Status::Running
                            | crate::session::Status::Error
                    )
                    && is_untriaged_structured(i)
            })
            .map(|i| (i.id.clone(), i.is_idle_dormant()))
            .collect()
    };
    for (id, dormant) in candidates {
        let service = Arc::clone(&state.session_service);
        if !service.fold_control_state(&id).await.accepts_queue_drain() {
            continue;
        }
        if state.acp_supervisor.is_running(&id).await {
            crate::task_util::spawn_supervised(
                "acp.queue_drain",
                crate::task_util::PanicPolicy::Log,
                async move { service.drain_queued_prompts_once(&id).await },
            );
        } else if dormant {
            // Clear dormancy so the resume pass respawns it under its budget (#3172).
            crate::task_util::spawn_supervised(
                "acp.queue_drain_wake",
                crate::task_util::PanicPolicy::Log,
                async move { service.wake_dormant_for_queue_drain(&id).await },
            );
        }
    }
}

/// Un-pins sessions whose detached runner is alive on disk with no in-memory
/// worker, so this tick's resume pass reattaches it (#1890).
async fn readopt_orphan_runners(state: &Arc<AppState>, attempted: &mut HashSet<String>) {
    let mut readopt = Vec::new();
    for id in attempted.iter() {
        if state.acp_supervisor.is_owned(id).await {
            continue;
        }
        if matches!(
            crate::process::worker_registry::load(id),
            Ok(Some(record)) if crate::process::worker_registry::is_record_live(&record)
        ) {
            readopt.push(id.clone());
        }
    }
    for id in readopt {
        attempted.remove(&id);
    }
}

struct OrphanCleanupClaim {
    state: Arc<AppState>,
    identity: (String, u32, u64),
}

impl Drop for OrphanCleanupClaim {
    fn drop(&mut self) {
        self.state
            .acp_orphan_cleanups
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.identity);
    }
}

/// Reaps registry entries whose session no longer exists.
async fn sweep_orphan_workers(state: &Arc<AppState>, live: &HashSet<&String>) {
    let Ok(records) = crate::process::worker_registry::list() else {
        return;
    };
    let pending_handoffs: HashSet<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.terminal_handoff.is_some())
        .map(|row| row.id.clone())
        .collect();
    for record in records {
        if pending_handoffs.contains(&record.session_id)
            || live.contains(&record.session_id)
            || state.acp_supervisor.is_owned(&record.session_id).await
        {
            continue;
        }
        let identity = (record.session_id.clone(), record.pid, record.generation);
        if !state
            .acp_orphan_cleanups
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(identity.clone())
        {
            continue;
        }
        let claim = Arc::new(OrphanCleanupClaim {
            state: Arc::clone(state),
            identity,
        });
        tracing::info!(target: "acp.supervisor", session = %record.session_id, pid = record.pid,
            "orphan acp worker; settling owned native runtime");
        tokio::spawn(async move {
            let session_id = record.session_id.clone();
            if let Err(error) =
                crate::process::worker_registry::terminate_record_and_wait(record, claim).await
            {
                tracing::warn!(target: "acp.supervisor", session = %session_id, %error,
                    "orphan native cleanup unproven; retaining registry route");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{capacity_startup_errors, startup_errors, test_state, Tick};
    use super::*;
    use crate::acp::Event;

    #[derive(Clone, Copy)]
    enum ConstructorOutcome {
        Resume,
        SupervisorStop,
        HttpStop,
        CliStop,
    }

    async fn owned_constructor_registry_deferral_recovers(
        installation_ready: bool,
        outcome: ConstructorOutcome,
    ) {
        use crate::acp::runner_lifecycle::{ProcessControl as _, SystemProcessControl};
        use crate::acp::supervisor::test_support::{
            pause_owned_installation, runner_record, ScriptedAcpAgent,
        };
        let stop_deferred = !matches!(outcome, ConstructorOutcome::Resume);
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "owned-constructor-deferral";
        let mut row = test_fixtures::structured_instance(id, project.path().to_str().unwrap());
        row.agent_name = Some("claude-code".into());
        row.acp_mode_id = Some("plan".into());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let agent = ScriptedAcpAgent::new();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row],
            agent.launcher(true),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        struct Listener(tokio::task::JoinHandle<()>);
        impl Drop for Listener {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _listener = if stop_deferred {
            let subscribers = state.acp_events_tx.receiver_count();
            let listener = Listener(tokio::spawn(crate::server::acp_events::acp_event_listener(
                state.clone(),
            )));
            tokio::time::timeout(Duration::from_secs(5), async {
                while state.acp_events_tx.receiver_count() <= subscribers {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the real observation listener subscribed before construction");
            Some(listener)
        } else {
            None
        };
        let (registration, installation, release) = if installation_ready {
            let (waiting, release) = pause_owned_installation();
            (None, Some(waiting), release)
        } else {
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            *crate::acp::acp_client::OWNED_REGISTRATION_GATE
                .lock()
                .unwrap() = Some((entered, released));
            (Some(waiting), None, release)
        };
        let prior = vec![Instant::now() - Duration::from_secs(1)];
        let mut tick = Tick::default();
        tick.respawn_history.insert(id.into(), prior.clone());
        let task = tokio::spawn({
            let state = state.clone();
            async move {
                tick.run(&state).await;
                tick
            }
        });
        let (owner, original_client) = if let Some(waiting) = registration {
            let owner = tokio::time::timeout(Duration::from_secs(15), waiting)
                .await
                .expect("real owned child reached registration-observation boundary")
                .unwrap();
            (owner, None)
        } else {
            let client = tokio::time::timeout(Duration::from_secs(15), installation.unwrap())
                .await
                .expect("real SDK client reached installation boundary")
                .unwrap();
            let owner = agent.owned_runner();
            assert_eq!(client.runner_pid(), Some(owner.pid));
            (owner, Some(client))
        };
        let native = agent.started().await;
        if installation_ready {
            agent.wait_for_call("session/new", 1).await;
        }
        if stop_deferred && installation_ready {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (registry, record) = agent.registered_runner(id).await;
                    let established = record.stored_acp_session_id.is_some()
                        && original_client
                            .as_ref()
                            .is_some_and(|client| client.connection_ready());
                    drop(registry);
                    if established {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the original native session-ready receipt arrived before the refused install");
        }
        if installation_ready
            && matches!(
                outcome,
                ConstructorOutcome::HttpStop | ConstructorOutcome::CliStop
            )
        {
            // The real SDK command loop runs only after commit_session queued its assignment.
            original_client
                .as_ref()
                .unwrap()
                .test_flush_commands()
                .await;
            assert!(
                !state
                    .acp_event_store
                    .replay_from(id, 0)
                    .iter()
                    .any(|(_, event)| matches!(event, Event::AcpSessionAssigned { .. })),
                "the genuine SDK assignment must still be only in the original inbound receiver"
            );
        }
        let (registry, registered) = agent.registered_runner(id).await;
        assert!(owner.owns_record(&registered));
        release.send(()).unwrap();
        let mut tick = tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the original bounded construction attempt returned")
            .unwrap();
        let after_attempt = tick.respawn_history.get(id).cloned();
        assert!(SystemProcessControl::default().is_alive(owner));
        let calls_while_refused = agent.calls();
        tokio::time::timeout(Duration::from_secs(20), tick.run(&state))
            .await
            .unwrap();
        let after_uncharged_tick = tick.respawn_history.get(id).cloned();
        drop(registry);
        if stop_deferred {
            let before_stop_generation = state.instances.read().await[0].lifecycle_generation;
            let mut cli_stop = None;
            let stopped = tokio::time::timeout(Duration::from_secs(8), async {
                match outcome {
                    ConstructorOutcome::SupervisorStop => state
                        .acp_supervisor
                        .shutdown_and_wait(id, Duration::from_secs(5))
                        .await
                        .map_err(|error| error.to_string()),
                    ConstructorOutcome::HttpStop => {
                        let response = crate::server::api::sessions::stop_session(
                            axum::extract::State(state.clone()),
                            axum::extract::Path(id.to_owned()),
                            axum::body::Bytes::new(),
                        )
                        .await;
                        let response = axum::response::IntoResponse::into_response(response);
                        if response.status().is_success() {
                            Ok(())
                        } else {
                            let status = response.status();
                            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                                .await
                                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                                .unwrap_or_else(|error| {
                                    format!("<response body read failed: {error}>")
                                });
                            Err(format!("HTTP Stop returned {status}: {body}"))
                        }
                    }
                    ConstructorOutcome::CliStop => {
                        let count = crate::cli::acp::stop_all_workers(5)
                            .await
                            .map_err(|error| error.to_string())?;
                        assert_eq!(count, 1, "the real CLI stop owns only this isolated runner");
                        cli_stop = Some(
                            crate::process::worker_registry::stop_intent(id)
                                .unwrap()
                                .expect("CLI published the exact original stop intent"),
                        );
                        Ok(())
                    }
                    ConstructorOutcome::Resume => unreachable!("stop branch"),
                }
            })
            .await;
            let cli_custody_settled = if matches!(outcome, ConstructorOutcome::CliStop) {
                Some(
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            tick.run(&state).await;
                            if !state.acp_supervisor.is_owned(id).await {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    })
                    .await
                    .is_ok(),
                )
            } else {
                None
            };
            let still_alive = SystemProcessControl::default().is_alive(owner);
            let native_reaped = if matches!(&stopped, Ok(Ok(()))) {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !agent.native_reaped() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .is_ok()
            } else {
                agent.native_reaped()
            };
            let record_absent = runner_record(id).await.is_none();
            let calls = agent.calls();
            let expected_sid = registered.stored_acp_session_id.as_deref();
            let selected_identity_preserved =
                if matches!(outcome, ConstructorOutcome::SupervisorStop) {
                    None
                } else {
                    Some(
                        tokio::time::timeout(Duration::from_secs(5), async {
                            loop {
                                let cached = state
                                    .instances
                                    .read()
                                    .await
                                    .iter()
                                    .find(|row| row.id == id)
                                    .and_then(|row| row.acp_session_id.clone());
                                let durable = crate::session::Storage::new_unwatched("default")
                                    .unwrap()
                                    .load()
                                    .unwrap()
                                    .into_iter()
                                    .find(|row| row.id == id)
                                    .and_then(|row| row.acp_session_id);
                                if cached.as_deref() == expected_sid
                                    && durable.as_deref() == expected_sid
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        })
                        .await
                        .is_ok(),
                    )
                };
            let stopped_events = state.acp_event_store.replay_from(id, 0);
            let assigned_before_cleanup = stopped_events.iter().any(
                |(_, event)| matches!(event, Event::AcpSessionAssigned { acp_session_id, connection_ready: false, .. }
                    if Some(acp_session_id.as_str()) == expected_sid),
            );
            let any_assignment_before_cleanup = stopped_events
                .iter()
                .any(|(_, event)| matches!(event, Event::AcpSessionAssigned { .. }));
            let stop_generation_advanced = if matches!(outcome, ConstructorOutcome::HttpStop) {
                Some(
                    crate::session::Storage::new_unwatched("default")
                        .unwrap()
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .lifecycle_generation
                        > before_stop_generation,
                )
            } else {
                None
            };
            let cli_stop_preserved = cli_stop.as_ref().map(|original| {
                crate::process::worker_registry::stop_intent(id)
                    .unwrap()
                    .as_ref()
                    == Some(original)
            });
            let memory_sid = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .and_then(|row| row.acp_session_id.clone());
            let disk_sid = crate::session::Storage::open_reference("default")
                .and_then(|storage| storage.load())
                .map(|rows| {
                    rows.into_iter()
                        .find(|row| row.id == id)
                        .and_then(|row| row.acp_session_id)
                })
                .map_err(|error| format!("{error:#}"));
            let health = state.canonical_health.read().await.clone();
            let diagnostics = format!("expected_sid={expected_sid:?}; memory_sid={memory_sid:?}; disk_sid={disk_sid:?}; health={health:?}");
            agent.settle(&state.acp_supervisor, id).await;
            drop(agent);
            assert!(matches!(stopped, Ok(Ok(()))),
                "Stop must claim a deferred owned constructor without a vanished producer: {stopped:?}; {diagnostics}");
            assert!(
                !still_alive,
                "the accepted stop must physically retire the original runner"
            );
            assert!(
                native_reaped,
                "Stop must retire and reap the captured native process before fixture cleanup"
            );
            assert!(
                record_absent,
                "Stop must settle the original runner's registry record"
            );
            if let Some(advanced) = stop_generation_advanced {
                assert!(
                    advanced,
                    "the actual HTTP Stop must commit its newer native generation"
                );
            }
            if let Some(settled) = cli_custody_settled {
                assert!(settled, "the real daemon tick must settle a CLI-killed deferred constructor without an installed handle");
                assert_eq!(
                    cli_stop_preserved,
                    Some(true),
                    "settling the dead original must preserve its exact CLI stop token"
                );
                assert!(
                    calls.iter().all(|call| !matches!(
                        call["method"].as_str(),
                        Some("session/load" | "session/prompt")
                    )),
                    "CLI settlement must not replay native work"
                );
            }
            if expected_sid.is_some() {
                assert!(assigned_before_cleanup,
                    "Stop must drain the original queued native identity without publishing false readiness");
            } else {
                assert!(
                    !any_assignment_before_cleanup,
                    "a never-established constructor must not fabricate a conversation receipt"
                );
            }
            if let Some(preserved) = selected_identity_preserved {
                assert!(preserved,
                    "the native controller must preserve the original queued SID in memory and on disk before fixture cleanup; {diagnostics}");
            }
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "session/new")
                    .count(),
                if installation_ready { 1 } else { 0 }
            );
        } else {
            tokio::time::timeout(Duration::from_secs(20), tick.run(&state))
                .await
                .unwrap();
            let sent = tokio::time::timeout(
                Duration::from_secs(3),
                state.acp_supervisor.send_prompt(
                    id,
                    "same owned conversation after registry refusal",
                    "same owned conversation after registry refusal",
                    &[],
                ),
            )
            .await;
            let delivered = matches!(&sent, Ok(Ok(())));
            if delivered {
                agent.wait_for_call("session/prompt", 1).await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !state.acp_event_store.replay_from(id, 0).iter().any(|(_, event)|
                        matches!(event, Event::Stopped { reason } if reason == "prompt_complete")) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
                agent.wait_for_call("session/set_mode", 1).await;
                if let Some(original) = original_client.as_ref() {
                    state
                        .acp_supervisor
                        .test_assert_installed_client(id, original)
                        .await;
                }
                assert_eq!(agent.started().await, native);
            }
            let retained = runner_record(id).await;
            let calls = agent.calls();
            let active_owner = state.acp_supervisor.running_identity(id);
            if delivered {
                state
                    .acp_supervisor
                    .shutdown_and_wait(id, Duration::from_secs(5))
                    .await
                    .unwrap();
            }
            agent.settle(&state.acp_supervisor, id).await;
            drop(agent);
            assert!(
                delivered,
                "the next real reconcile must install a usable same-actor worker: {sent:?}"
            );
            assert_eq!(active_owner, Some(owner));
            let retained = retained.unwrap();
            assert!(owner.owns_record(&retained));
            let sid = retained
                .stored_acp_session_id
                .as_deref()
                .expect("genuine initial session established");
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "initialize")
                    .count(),
                1
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "session/new")
                    .count(),
                1
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "session/load")
                    .count(),
                0
            );
            let modes: Vec<_> = calls
                .iter()
                .filter(|call| call["method"] == "session/set_mode")
                .collect();
            assert_eq!(modes.len(), 1);
            assert_eq!(modes[0]["params"]["modeId"], "plan");
            let prompts: Vec<_> = calls
                .iter()
                .filter(|call| call["method"] == "session/prompt")
                .collect();
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts[0]["params"]["sessionId"], sid);
            assert!(calls
                .iter()
                .all(|call| call["native_pid"].as_u64() == Some(native.0 as u64)));
        }
        assert_eq!(
            after_attempt,
            Some(prior.clone()),
            "refund only the charged attempt"
        );
        assert_eq!(
            after_uncharged_tick,
            Some(prior),
            "deferred ownership is not a successful retry or a history reset"
        );
        assert_eq!(
            calls_while_refused
                .iter()
                .filter(|call| call["method"] == "session/new")
                .count(),
            if installation_ready { 1 } else { 0 },
            "registration continuation must preserve the not-yet-established original New"
        );
        assert!(!state
            .acp_event_store
            .replay_from(id, 0)
            .iter()
            .any(|(_, event)| matches!(
                event,
                Event::AgentStartupError { .. } | Event::SessionContextReset { .. }
            )));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn owned_registration_contention_reconciles_original_authorized_new_once() {
        owned_constructor_registry_deferral_recovers(false, ConstructorOutcome::Resume).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn owned_installation_contention_reconciles_original_client_and_mode_once() {
        owned_constructor_registry_deferral_recovers(true, ConstructorOutcome::Resume).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stop_physically_retires_a_deferred_owned_constructor_without_reinstallation() {
        owned_constructor_registry_deferral_recovers(true, ConstructorOutcome::SupervisorStop)
            .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn http_stop_preserves_original_inbound_assignment_across_its_native_commit() {
        owned_constructor_registry_deferral_recovers(true, ConstructorOutcome::HttpStop).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cli_stop_settles_handleless_owned_constructor_and_preserves_its_native_binding() {
        owned_constructor_registry_deferral_recovers(true, ConstructorOutcome::CliStop).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cli_stop_settles_handleless_registration_without_establishing_a_conversation() {
        owned_constructor_registry_deferral_recovers(false, ConstructorOutcome::CliStop).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn registry_contention_preserves_prior_budget_and_refunds_only_charged_dispatch() {
        for charged in [false, true] {
            let id = "registry-budget";
            let (_home, state, _project) = test_state(id);
            let mut tick = Tick::default();
            let prior = vec![
                Instant::now() - Duration::from_secs(2),
                Instant::now() - Duration::from_secs(1),
            ];
            tick.respawn_history.insert(id.to_owned(), prior.clone());
            let entry = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(
                    crate::process::worker_registry::record_path(id)
                        .unwrap()
                        .with_extension("lock"),
                )
                .unwrap();
            let (release, entered) = if charged {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                *RESUME_DISPATCH_GATE.lock().unwrap() = Some((entered_tx, release_rx));
                (Some(release_tx), Some(entered_rx))
            } else {
                fs2::FileExt::lock_exclusive(&entry).unwrap();
                (None, None)
            };
            let tick_state = Arc::clone(&state);
            let task = tokio::spawn(async move {
                tick.run(&tick_state).await;
                tick
            });
            if let Some(entered) = entered {
                tokio::time::timeout(Duration::from_secs(5), entered)
                    .await
                    .unwrap()
                    .unwrap();
                fs2::FileExt::lock_exclusive(&entry).unwrap();
                release.unwrap().send(()).unwrap();
            }
            let tick = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                tick.respawn_history.get(id),
                Some(&prior),
                "charged={charged}"
            );
            assert!(
                !tick.attempted.contains(id),
                "the refused observation remains retryable"
            );
            assert!(
                !tick.parked.contains(id),
                "contention is not a crash-loop decision"
            );
            assert_eq!(startup_errors(&state, id), 0);
            assert_eq!(
                state.acp_supervisor.worker_state(id).await,
                AcpWorkerState::Absent
            );
            assert!(
                state.acp_event_store.replay_from(id, 0).is_empty(),
                "registry contention does not fabricate a native-loss event"
            );
            drop(entry);
        }
    }

    /// #5921: a tick drops the Retry owner of a row that's gone, and keeps one whose row is
    /// still there, even archived and so not a resume target.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_tick_drops_the_retry_owner_of_a_deleted_row() {
        let (_home, state, _project) = test_state("s-retry-kept");
        state.instances.write().await[0].archive();
        state.retry_starting.lock().unwrap().extend([
            (
                "s-retry-kept".to_string(),
                crate::server::acp_events::RetryAttempt::rolled_back_for_test(),
            ),
            (
                "s-retry-deleted".to_string(),
                crate::server::acp_events::RetryAttempt::rolled_back_for_test(),
            ),
        ]);
        Tick::default().run(&state).await;
        let mut owners: Vec<String> = state
            .retry_starting
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        owners.sort();
        assert_eq!(owners, ["s-retry-kept"]);
    }

    #[test]
    #[serial_test::serial]
    fn orphan_claim_survives_cancellation_until_blocking_cleanup_finishes() {
        use std::os::unix::fs::PermissionsExt as _;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_app, state, project) = test_state("live-session");
            let log = project.path().join("cleanup-calls");
            let program = project.path().join("unavailable-prime");
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\nprintf 'entered\n' >> {}\nexit 1\n",
                    crate::session::environment::shell_escape(&log.to_string_lossy())
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let native =
                crate::process::prime::PrimeRuntime::new(program, project.path().into(), None)
                    .unwrap();
            native.prepare().unwrap();
            struct RuntimeDirectory(std::path::PathBuf);
            impl Drop for RuntimeDirectory {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let _directory = RuntimeDirectory(native.directory.clone());
            let mut record = crate::process::worker_registry::WorkerRecord::new(
                "orphan-prime".into(),
                i32::MAX as u32,
                crate::process::worker_registry::socket_path_for("orphan-prime").unwrap(),
                "prime-agent".into(),
                "prime-agent".into(),
                project.path().into(),
                None,
                vec![],
                vec![],
                None,
                None,
            );
            record.prime_runtime = Some(native);
            crate::process::worker_registry::save(&record).unwrap();
            let identity = (record.session_id.clone(), record.pid, record.generation);
            state
                .acp_orphan_cleanups
                .lock()
                .unwrap()
                .insert(identity.clone());
            let claim = Arc::new(OrphanCleanupClaim {
                state: state.clone(),
                identity: identity.clone(),
            });
            let weak = Arc::downgrade(&claim);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            ready_rx.recv().unwrap();
            let task = tokio::spawn(crate::process::worker_registry::terminate_record_and_wait(
                record.clone(),
                claim,
            ));
            tokio::time::timeout(Duration::from_secs(2), async {
                while weak.strong_count() != 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(state
                .acp_orphan_cleanups
                .lock()
                .unwrap()
                .contains(&identity));
            for _ in 0..2 {
                sweep_orphan_workers(&state, &HashSet::new()).await;
            }
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while weak.strong_count() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(crate::process::worker_registry::load(&record.session_id)
                .unwrap()
                .is_some());
            let duplicate = tokio::time::timeout(Duration::from_millis(100), async {
                loop {
                    if std::fs::read_to_string(&log)
                        .unwrap_or_default()
                        .lines()
                        .count()
                        > 1
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                duplicate.is_err(),
                "another tick ran native cleanup concurrently"
            );
            assert!(!state
                .acp_orphan_cleanups
                .lock()
                .unwrap()
                .contains(&identity));
        });
    }

    #[test]
    fn park_message_classifies_missing_project_path() {
        let missing = "/tmp/aoe-does-not-exist-2260/worktrees/Burmese";
        let msg = park_message(missing);
        assert!(msg.contains(&format!("project path no longer exists: {missing}")));
        assert!(!msg.contains("Retry from the dashboard"));

        let msg = park_message(&std::env::temp_dir().to_string_lossy());
        assert!(!msg.contains("project path no longer exists"));
        assert!(msg.contains("Retry from the dashboard"));

        use crate::acp::supervisor::SupervisorError;
        use crate::server::api::structured_spawn_error_message;

        let capacity = SupervisorError::CapacityFull {
            current: 1,
            limit: 1,
        };
        let msg = structured_spawn_error_message(&capacity, "claude-code");
        assert!(msg.contains("capacity full") && msg.contains("max_concurrent_workers"));
        assert!(!msg.contains("Failed to start structured view agent"));

        let generic = SupervisorError::UnknownAgent("bogus".to_string());
        assert!(structured_spawn_error_message(&generic, "bogus")
            .contains("Failed to start structured view agent"));
    }

    #[test]
    fn respawn_budget_parks_after_cap_and_recovers_after_window() {
        let mut history = HashMap::new();
        let id = "sess-loop";
        let now = Instant::now();
        for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW {
            assert!(!record_and_check_respawn_budget(&mut history, id, now));
        }
        assert!(record_and_check_respawn_budget(&mut history, id, now));
        // Over-budget calls do not record.
        assert_eq!(history[id].len(), RECONCILER_MAX_RESPAWNS_IN_WINDOW);

        let later = now + Duration::from_secs(120);
        assert!(!record_and_check_respawn_budget(&mut history, id, later));
        assert_eq!(history[id].len(), 1);
        assert!(!record_and_check_respawn_budget(&mut history, "other", now));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_legacy_refusal_never_dials_or_spends_reconciler_budget() {
        use crate::process::worker_registry::{self, WorkerRecord};
        for shape in ["missing", "null", "v3"] {
            let id = "s-retained-legacy";
            let (_home, state, project) = test_state(id);
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            test_fixtures::enable_auto_resume(true);
            let long_ago = crate::time::Timestamp::now() - crate::time::Duration::seconds(259_200);
            for (seq, event) in [
                (
                    1,
                    crate::acp::state::test_support::prompt("interrupted explicit intent"),
                ),
                (
                    2,
                    Event::RateLimit {
                        info: crate::acp::state::RateLimitInfo {
                            status: "limited".into(),
                            resets_at: Some(long_ago),
                            kind: "usage".into(),
                        },
                    },
                ),
                (
                    3,
                    Event::Stopped {
                        reason: "rate_limited".into(),
                    },
                ),
            ] {
                state
                    .acp_event_store
                    .record_at(id, seq, &event, long_ago.as_millis())
                    .unwrap();
            }
            state.acp_supervisor.hydrate_seqs([(id.into(), 3)]);
            let socket = worker_registry::socket_path_for(id).unwrap();
            let mut record = WorkerRecord::new(
                id.into(),
                std::process::id(),
                socket.clone(),
                "retained-agent".into(),
                "claude".into(),
                project.path().into(),
                None,
                vec![],
                vec![],
                Some("retained-native-history".into()),
                Some("default".into()),
            )
            .with_generation(19);
            record.control_protocol_version = (shape == "v3").then_some(3);
            worker_registry::save(&record).unwrap();
            let path = worker_registry::record_path(id).unwrap();
            if shape == "null" {
                let mut legacy = serde_json::to_value(&record).unwrap();
                legacy["control_protocol_version"] = serde_json::Value::Null;
                crate::session::atomic_write(&path, &serde_json::to_vec(&legacy).unwrap()).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let listener = std::os::unix::net::UnixListener::bind(
                crate::process::worker::control_socket_sibling(&socket),
            )
            .unwrap();
            listener.set_nonblocking(true).unwrap();
            let prior = vec![Instant::now()];
            let mut tick = Tick::default();
            tick.respawn_history.insert(id.into(), prior.clone());
            tick.attempted.insert(id.into());
            let park_seq = state.acp_event_store.rate_limit_park(id).unwrap().seq;
            let streak = state.acp_event_store.rate_limit_redelivery_streak(id);
            let queued = state.session_service.queued_prompts_snapshot(id).await;
            rate_limit::reap_rate_limit_resumes(&state, &mut tick.attempted, &tick.parked).await;
            drop(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    state.session_service.prompt_submission(id),
                )
                .await
                .expect("the scheduled quota refusal releases submission ownership"),
            );
            assert_eq!(
                state.acp_event_store.rate_limit_park(id).unwrap().seq,
                park_seq
            );
            assert_eq!(
                state.acp_event_store.rate_limit_redelivery_streak(id),
                streak
            );
            assert_eq!(
                state.session_service.queued_prompts_snapshot(id).await,
                queued
            );
            assert_eq!(state.acp_event_store.replay_from(id, 0).len(), 3);
            assert!(state.instances.read().await[0]
                .pending_initial_turn
                .is_none());
            for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW + 2 {
                tick.run(&state).await;
                drop(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        state.session_service.prompt_submission(id),
                    )
                    .await
                    .expect("the tick's quota task settles before negative assertions"),
                );
                assert_eq!(
                    state.acp_event_store.rate_limit_park(id).unwrap().seq,
                    park_seq,
                    "{shape}"
                );
                assert_eq!(
                    state.acp_event_store.rate_limit_redelivery_streak(id),
                    streak,
                    "{shape}"
                );
                assert_eq!(
                    state.session_service.queued_prompts_snapshot(id).await,
                    queued,
                    "{shape}"
                );
                assert_eq!(tick.respawn_history.get(id), Some(&prior), "{shape}");
                assert!(
                    !tick.attempted.contains(id) && !tick.parked.contains(id),
                    "{shape}"
                );
                assert!(tick.resume_deferred.contains_key(id), "{shape}");
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    before,
                    "legacy metadata is not rewritten"
                );
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock,
                    "metadata refusal must precede any connected-peer or RPC attempt"
                );
            }
            let events = state.acp_event_store.replay_from(id, 0);
            assert_eq!(
                events.len(),
                4,
                "one stable refusal and no automatic redelivery breadcrumb"
            );
            assert!(matches!(
                &events[3].1,
                Event::AcpConnectionUnavailable { .. }
            ));
            assert_eq!(
                state
                    .session_service
                    .fold_control_state(id)
                    .await
                    .connection_unavailable
                    .unwrap()
                    .cause,
                if shape == "v3" {
                    crate::acp::state::AcpConnectionCause::ControlProtocolIncompatible
                } else {
                    crate::acp::state::AcpConnectionCause::ControlProtocolUnknown
                }
            );
        }
    }

    /// A late restart marker (#3103) re-arms and is consumed; without one an
    /// attempted id stays pinned, or the crash-loop budget would be void.
    #[tokio::test]
    #[serial_test::serial]
    async fn attempted_id_rearms_only_on_a_late_restart_marker() {
        for with_marker in [true, false] {
            let id = "s-late-marker";
            let (_home, state, _project) = test_state(id);
            let mut tick = Tick::default();
            tick.attempted.insert(id.to_string());
            if with_marker {
                crate::process::worker_registry::mark_restart_pending(id, 5).unwrap();
            }
            tick.run(&state).await;

            assert!(crate::process::worker_registry::peek_restart_marker(id).is_none());
            // The bogus agent fails fast, so a spawn attempt records one startup error.
            let expected_events = usize::from(with_marker);
            assert_eq!(
                state.acp_event_store.replay_from(id, 0).len(),
                expected_events,
                "with_marker={with_marker}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn temporary_purge_fences_rearm_but_explicit_stops_remain_terminal() {
        for explicit_stop in [false, true] {
            let id = "s-purge-fence";
            let (_home, state, _project) = test_state(id);
            let admission = state.acp_supervisor.fence_spawn_admission(id);
            let stop = if explicit_stop {
                Some(
                    state
                        .acp_supervisor
                        .begin_stop_request(id, "user_stopped", None, false)
                        .await,
                )
            } else {
                None
            };
            let mut tick = Tick::default();
            for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW + 2 {
                tick.run(&state).await;
            }
            assert_eq!(startup_errors(&state, id), 0);
            assert!(!tick.parked.contains(id));
            assert_eq!(
                tick.respawn_history.get(id).map_or(0, Vec::len),
                usize::from(explicit_stop)
            );

            drop(stop);
            drop(admission);
            tick.run(&state).await;
            let errors = state
                .acp_event_store
                .replay_from(id, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    crate::acp::Event::AgentStartupError { message, .. } => Some(message),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if explicit_stop {
                assert!(errors.is_empty());
            } else {
                assert!(matches!(
                    errors.as_slice(),
                    [message] if message.contains("aoe-no-such-agent-1027")
                ));
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_purge_fence_during_attach_defers_and_refunds_the_fallback_spawn() {
        let id = "s-purge-at-fallback";
        let (_home, state, project) = test_state(id);
        let mut runner = crate::acp::supervisor::test_support::HeldAttachRunner::new(
            id,
            project.path(),
            17,
            Some("default"),
        )
        .await;

        let first_tick = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                let mut tick = Tick::default();
                tick.run(&state).await;
                tick
            }
        });
        // Hold the attested runner in initialize. Fence admission before the
        // runner exits, so only the fallback can see the purge fence.
        tokio::time::timeout(Duration::from_secs(5), runner.entered())
            .await
            .expect("reconciliation must try to attach");
        let purge = state.acp_supervisor.fence_spawn_admission(id);
        runner.exit_peer();

        let mut tick = first_tick.await.unwrap();
        assert!(crate::process::worker_registry::load(id).unwrap().is_none());
        assert!(!tick.attempted.contains(id));
        assert!(!tick.respawn_history.contains_key(id));
        assert_eq!(startup_errors(&state, id), 0);

        drop(purge);
        tick.run(&state).await;
        assert!(tick.attempted.contains(id));
        assert_eq!(tick.respawn_history[id].len(), 1);
        assert_eq!(startup_errors(&state, id), 1);
    }

    /// An unreadable event log neither spawns nor pins the session: it stays
    /// eligible, uncharged, and resumes on the first pass after the log recovers.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_open_turn_probe_retries_after_recovery() {
        let id = "s-probe-fails";
        let (_home, state, _project) = test_state(id);
        let mut tick = Tick::default();

        state.acp_event_store.test_set_unavailable(true);
        tick.run(&state).await;
        assert!(
            !tick.attempted.contains(id),
            "a failed probe is not an attempt"
        );
        assert!(
            !tick.respawn_history.contains_key(id),
            "and charges no budget"
        );

        state.acp_event_store.test_set_unavailable(false);
        tick.run(&state).await;
        assert!(tick.attempted.contains(id), "the next pass resumes it");
    }

    /// A runner retains the completion of its last user prompt and replays it on attach. An
    /// agent-initiated turn after that prompt must not be classified as a prompt in flight
    /// (which would let the replay close it), and only its own terminal releases the hold.
    #[test]
    fn an_agent_turn_after_a_completed_prompt_is_not_a_prompt_in_flight() {
        use crate::acp::Event;
        let (_home, state, _project) = test_state("s-reattach");
        let id = "s-reattach";
        let store = &state.acp_event_store;
        let events = [
            Event::UserPromptSent {
                text: "go".into(),
                attachments: Vec::new(),
                prompt_id: None,
                merged_prompt_ids: Vec::new(),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::Stopped {
                reason: "prompt_complete".into(),
            },
            Event::AgentMessageChunk {
                text: "woken".into(),
                message_id: None,
            },
        ];
        for (i, event) in events.iter().enumerate() {
            store.record(id, i as u64 + 1, event).unwrap();
        }
        assert_eq!(open_turn_kinds(store, id), Some((false, true)));
        assert_eq!(store.holds_live_work(id), Some(true));

        let stop = Event::Stopped {
            reason: "agent_idle".into(),
        };
        store.record(id, 4, &stop).unwrap();
        assert_eq!(open_turn_kinds(store, id), Some((false, false)));
        assert_eq!(store.holds_live_work(id), Some(false));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_startup_failure_rearms_the_pinned_session_under_budget() {
        let id = "s-startup-failed";
        let (_home, state, _project) = test_state(id);
        let mut tick = Tick::default();
        tick.attempted.insert(id.to_string());
        tick.respawn_history
            .insert(id.to_string(), vec![Instant::now()]);
        state.acp_supervisor.note_startup_failure(id);

        tick.run(&state).await;

        assert_eq!(state.acp_event_store.replay_from(id, 0).len(), 1);
        assert_eq!(tick.respawn_history[id].len(), 2, "counted, not wiped");
        assert!(state.acp_supervisor.take_startup_failures().is_empty());
    }

    /// CapacityFull re-arms instead of pinning (a restart would hide a stuck
    /// id), never parks, keeps prior crash history, and publishes its banner
    /// once across ticks.
    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_deferred_rearms_and_publishes_once() {
        let (_home, state, _project) = test_state("s-cap");
        state.acp_supervisor.test_insert_worker("occupant").await;
        let mut tick = Tick::default();
        let now = Instant::now();
        tick.respawn_history
            .insert("s-cap".to_string(), vec![now, now]);
        for _ in 0..3 {
            tick.run(&state).await;
            assert!(!tick.attempted.contains("s-cap"));
            assert!(tick.resume_deferred.contains_key("s-cap"));
            assert!(!tick.parked.contains("s-cap"));
        }
        assert_eq!(tick.respawn_history.get("s-cap").map(Vec::len), Some(2));
        assert_eq!(capacity_startup_errors(&state, "s-cap"), 1);
    }

    /// The capacity marker clears both when a slot frees (the SpawnFinished
    /// path) and when an out-of-band worker comes online (the running branch).
    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_marker_clears_when_the_session_gets_a_slot() {
        for slot_freed in [true, false] {
            let id = "s-free";
            let (_home, state, _project) = test_state(id);
            state.acp_supervisor.test_insert_worker("occupant").await;
            let mut tick = Tick::default();
            tick.run(&state).await;
            assert!(tick.resume_deferred.contains_key(id), "precondition");

            if slot_freed {
                state.acp_supervisor.test_remove_worker("occupant").await;
            } else {
                state.acp_supervisor.test_insert_worker(id).await;
            }
            tick.run(&state).await;
            assert!(
                !tick.resume_deferred.contains_key(id),
                "slot_freed={slot_freed}"
            );
            assert_eq!(capacity_startup_errors(&state, id), 1);
        }
    }

    /// A respawn request made while the worker is still mid-teardown is kept
    /// until it settles; spent early, the tick would pin the session as attempted
    /// and nothing would bring the worker back.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_request_waits_out_a_teardown_in_flight() {
        let id = "s-req";
        let (_home, state, _project) = test_state(id);
        let mut tick = Tick::default();
        tick.run(&state).await;
        let attempts = startup_errors(&state, id);
        assert!(tick.attempted.contains(id), "precondition");

        let lease = state.acp_supervisor.test_hold_stopping(id).unwrap();
        state.acp_supervisor.request_respawn(id);
        tick.run(&state).await;
        assert_eq!(startup_errors(&state, id), attempts, "nothing spawns yet");

        state.acp_supervisor.test_settle_stopping(&lease);
        tick.run(&state).await;
        assert_eq!(
            startup_errors(&state, id),
            attempts + 1,
            "the kept request respawns the session once the teardown ends"
        );
    }

    #[tokio::test]
    async fn queue_drain_preserves_a_deliberately_stopped_dormant_session() {
        use crate::session::{Instance, Status, View};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = "stopped-with-queue";
        let mut inst = Instance::new(id, "/tmp/aoe-stopped-with-queue");
        inst.id = id.into();
        inst.view = View::Structured;
        inst.status = Status::Stopped;
        inst.mark_idle_dormant();
        inst.queued_prompts.push(test_fixtures::queued_prompt());
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let mut tick = test_fixtures::Tick::default();
        for _ in 0..3 {
            tick.run(&state).await;
        }
        let instances = state.instances.read().await;
        assert!(
            instances[0].is_idle_dormant(),
            "a deliberate stop must stay dormant"
        );
        assert!(
            !tick.attempted.contains(id),
            "queue drain must not attempt a stopped session"
        );
        assert_eq!(instances[0].queued_prompts.len(), 1);
    }

    #[tokio::test]
    async fn queue_drain_ignores_background_work_but_preserves_foreground_barriers() {
        use crate::acp::state::test_support::{chunk, prompt, stopped};
        use crate::acp::state::Event;
        use crate::acp::supervisor::{BroadcastSink, ChannelSink};
        use crate::session::{Instance, Status, View};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let task = Event::BackgroundTaskStarted {
            task_id: "task".into(),
            tool_call_id: None,
            description: Some("build".into()),
            workflow: None,
            started_at: None,
        };
        let agent = Event::BackgroundAgentLaunched {
            agent_id: "agent".into(),
            tool_call_id: "tool".into(),
            description: "research".into(),
            prompt: "research".into(),
            model: "model".into(),
            output_file: String::new(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        };
        for (name, events, text, drains) in [
            (
                "task",
                vec![prompt("go"), task.clone(), stopped("end_turn")],
                "follow up",
                true,
            ),
            (
                "agent",
                vec![prompt("go"), agent, stopped("end_turn")],
                "follow up",
                true,
            ),
            ("main", vec![prompt("go"), task.clone()], "follow up", false),
            (
                "notification",
                vec![task.clone(), chunk("result")],
                "follow up",
                false,
            ),
            (
                "cancel",
                vec![
                    task.clone(),
                    Event::CancelRequested {
                        escalates_at: crate::time::Timestamp::now(),
                    },
                ],
                "follow up",
                false,
            ),
            (
                "compact",
                vec![task.clone(), Event::ConversationCompactionStarted],
                "follow up",
                false,
            ),
            ("clear", vec![task.clone()], "/clear", false),
        ] {
            let mut inst = Instance::new(name, "/tmp/aoe-queue-background");
            inst.id = name.into();
            inst.view = View::Structured;
            inst.agent_name = Some("claude".into());
            // The display stays busy even after the foreground turn ends.
            inst.status = Status::Running;
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let commands = state
                .acp_supervisor
                .test_insert_worker_cmd_recording(name)
                .await;
            let _live =
                crate::acp::supervisor::test_support::save_agent_record(name, "claude", true);
            let sink = ChannelSink::new(
                state.acp_events_tx.clone(),
                Arc::clone(&state.acp_event_store),
                Arc::clone(&state.acp_control_cache),
            );
            for (seq, event) in events.iter().enumerate() {
                assert!(sink.publish_persisted(name, seq as u64 + 1, event));
            }
            state
                .session_service
                .enqueue_prompt(
                    name,
                    "q".into(),
                    text.into(),
                    Vec::new(),
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .unwrap();
            if drains {
                drain_queued_prompts(&state).await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !state
                        .session_service
                        .queued_prompts_snapshot(name)
                        .await
                        .is_empty()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("reconciler must deliver while background work runs");
            } else {
                // Await the delivery path itself before asserting non-delivery.
                state.session_service.drain_queued_prompts_once(name).await;
                assert_eq!(
                    state
                        .session_service
                        .queued_prompts_snapshot(name)
                        .await
                        .len(),
                    1,
                    "{name}"
                );
            }
            state.acp_supervisor.test_flush_worker_commands(name).await;
            assert_eq!(
                commands
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|cmd| **cmd == "prompt")
                    .count(),
                usize::from(drains),
                "{name}"
            );
            if name == "clear" {
                assert!(sink.publish_persisted(
                    name,
                    2,
                    &Event::BackgroundTaskFinished {
                        task_id: "task".into(),
                        ended_at: None
                    }
                ));
                state.session_service.drain_queued_prompts_once(name).await;
                assert!(state
                    .session_service
                    .queued_prompts_snapshot(name)
                    .await
                    .is_empty());
                state.acp_supervisor.test_flush_worker_commands(name).await;
                assert!(commands.lock().unwrap().contains(&"reset_session"));
            }
        }
    }

    /// A sandboxed row in `separate_login` mode with a `{}` shared credential,
    /// re-armed by a startup failure before every tick, after enough ticks to
    /// spend the respawn budget.
    #[cfg(unix)]
    async fn held_for_login(id: &str, tick: &mut Tick) -> HeldForLogin {
        let home = crate::session::test_support::isolate_app_dir();
        let (runtime, calls) = crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::TempDir::new().unwrap();
        let mut inst = test_fixtures::structured_instance(id, &project.path().to_string_lossy());
        let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
        let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
        let login = &state.session_service.sandbox_login;
        let mut notices = login.subscribe();

        for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW + 2 {
            state.acp_supervisor.note_startup_failure(id);
            tick.run(&state).await;
        }

        let login_message = crate::session::test_support::login_required("claude").to_string();
        let login_errors = state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, e)| {
                matches!(e, crate::acp::Event::AgentStartupError { message, .. } if *message == login_message)
            })
            .count();
        assert_eq!(login_errors, 1, "one launch reached the gate");
        assert_eq!(
            test_fixtures::startup_errors(&state, id),
            1,
            "no park message"
        );
        assert!(!tick.parked.contains(id));
        assert!(login.is_held(id));
        assert_eq!(
            login.held_origin(id),
            Some(crate::server::sandbox_login::LaunchOrigin::Unattended)
        );
        assert!(notices.try_recv().is_ok(), "one notice");
        assert!(notices.try_recv().is_err(), "only one notice");
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap_or_default(),
            "",
            "the gate runs before any runtime call"
        );
        HeldForLogin {
            state,
            calls,
            shared,
            _project: project,
            _runtime: runtime,
            _home: home,
        }
    }

    /// Fields drop in order: the PATH guard before the app dir guard that owns the env lock.
    #[cfg(unix)]
    struct HeldForLogin {
        state: Arc<AppState>,
        calls: std::path::PathBuf,
        shared: std::path::PathBuf,
        _project: tempfile::TempDir,
        _runtime: crate::session::test_support::EnvGuard,
        _home: crate::session::test_support::AppDirGuard,
    }

    /// Rows of `sessions` held sessions spread round robin over `projects` project dirs.
    #[cfg(unix)]
    struct LoginPass {
        rows: Vec<(String, Option<Instance>)>,
        state: Arc<AppState>,
        _runtime: tokio::runtime::Runtime,
        _projects: Vec<tempfile::TempDir>,
        _home: crate::session::test_support::AppDirGuard,
    }

    #[cfg(unix)]
    fn login_pass(sessions: usize, projects: usize) -> LoginPass {
        let home = crate::session::test_support::isolate_app_dir();
        let dirs: Vec<tempfile::TempDir> = (0..projects)
            .map(|_| tempfile::TempDir::new().unwrap())
            .collect();
        let instances: Vec<Instance> = (0..sessions)
            .map(|n| {
                let dir = dirs[n % projects].path().to_string_lossy().into_owned();
                let mut inst = test_fixtures::structured_instance(&format!("s-pass-{n}"), &dir);
                crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
                inst
            })
            .collect();
        let rows = instances
            .iter()
            .map(|i| (i.id.clone(), Some(i.clone())))
            .collect();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let state = runtime.block_on(crate::server::test_support::build_native_test_app_state(
            instances,
        ));
        LoginPass {
            rows,
            state,
            _runtime: runtime,
            _projects: dirs,
            _home: home,
        }
    }

    /// Config resolves and the ids one pass releases, on this thread.
    #[cfg(unix)]
    fn run_login_pass(pass: &LoginPass) -> (usize, Vec<String>) {
        use crate::session::config::profile_config::RESOLVES;
        let _entered = pass._runtime.enter();
        RESOLVES.with(|n| n.set(0));
        let released = logged_in_ids(&pass.state, pass.rows.clone());
        (RESOLVES.with(|n| n.get()), released)
    }

    /// Prints config resolves and wall time of one login pass. Run with
    /// `cargo nextest run --run-ignored only -E 'test(login_pass_cost)' --no-capture`.
    #[cfg(unix)]
    #[test]
    #[ignore = "measurement"]
    #[serial_test::serial]
    fn login_pass_cost() {
        for (sessions, projects) in [(1, 1), (10, 1), (50, 1), (50, 5)] {
            let pass = login_pass(sessions, projects);
            let started = std::time::Instant::now();
            let (resolves, released) = run_login_pass(&pass);
            println!(
                "sessions={sessions} projects={projects} resolves={resolves} released={} elapsed={:?}",
                released.len(),
                started.elapsed()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn login_pass_shares_one_resolution_per_profile_and_project() {
        let resolves = |sessions, projects| run_login_pass(&login_pass(sessions, projects)).0;
        let single = resolves(1, 1);
        assert!(single > 0);
        assert_eq!(
            resolves(5, 1),
            single,
            "sessions of one project share a resolve"
        );
        assert_eq!(
            resolves(6, 2),
            2 * single,
            "each project resolves on its own"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn login_pass_decides_each_session_on_its_own() {
        let mut pass = login_pass(3, 1);
        pass.rows[1].1.as_mut().unwrap().sandbox_info = None;
        pass.rows[2].1 = None;
        let (_, released) = run_login_pass(&pass);
        assert_eq!(
            released,
            ["s-pass-1", "s-pass-2"],
            "only the sandboxed row stays held"
        );

        crate::session::test_support::write_fake_shared_credential(
            &pass
                ._home
                .path()
                .join(".claude/sandbox-v2/.credentials.json"),
        );
        let (_, released) = run_login_pass(&pass);
        assert_eq!(released.len(), 3, "the credential releases every session");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn login_pass_keeps_sessions_held_when_their_store_cannot_open() {
        let mut pass = login_pass(2, 1);
        pass.rows[1].1.as_mut().unwrap().source_profile = "no/such".into();
        crate::session::test_support::write_fake_shared_credential(
            &pass
                ._home
                .path()
                .join(".claude/sandbox-v2/.credentials.json"),
        );
        let (_, released) = run_login_pass(&pass);
        assert_eq!(released, ["s-pass-0"], "the unreadable profile stays held");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_skips_respawn_and_budget() {
        let id = "s-login-hold";
        let mut tick = Tick::default();
        let held = held_for_login(id, &mut tick).await;

        // An archived row no longer waits on a launch, so it leaves the held set.
        held.state.instances.write().await[0].archived_at = Some(crate::time::Timestamp::now());
        tick.run(&held.state).await;
        assert!(!held.state.session_service.sandbox_login.is_held(id));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_releases_after_credential_appears() {
        let id = "s-login-release";
        let mut tick = Tick::default();
        let held = held_for_login(id, &mut tick).await;
        let (state, calls) = (&held.state, &held.calls);

        crate::session::test_support::write_fake_shared_credential(&held.shared);
        tick.run(state).await;

        assert!(!state.session_service.sandbox_login.is_held(id));
        assert_eq!(tick.respawn_history.get(id).map(Vec::len), Some(1));
        let errors: Vec<String> = state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                crate::acp::Event::AgentStartupError { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[1].starts_with("sandbox container ensure failed:"),
            "the launch passed the gate: {errors:?}"
        );
        assert!(
            !std::fs::read_to_string(calls)
                .unwrap_or_default()
                .is_empty(),
            "the launch reached the container runtime"
        );
    }

    /// A turn refused for the login on a session parked on a rate limit (not at its cap,
    /// auto-resume off) is delivered after the login: the release resumes past the park.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_release_resumes_a_parked_session_with_a_kept_turn() {
        use crate::server::session_service::{SendTurnError, SendTurnRequest, SessionCaller};
        let id = "s-login-parked";
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::TempDir::new().unwrap();
        let mut inst = test_fixtures::structured_instance(id, &project.path().to_string_lossy());
        let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
        let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
        let store = &state.acp_event_store;
        store
            .record(
                id,
                1,
                &crate::acp::Event::RateLimit {
                    info: crate::acp::state::RateLimitInfo {
                        status: "limited".into(),
                        resets_at: Some(
                            crate::time::Timestamp::now() + crate::time::Duration::days(3),
                        ),
                        kind: "usage".into(),
                    },
                },
            )
            .unwrap();
        store
            .record(
                id,
                2,
                &crate::acp::Event::Stopped {
                    reason: "rate_limited".into(),
                },
            )
            .unwrap();
        state.acp_supervisor.hydrate_seqs([(id.to_string(), 2)]);
        assert!(store.rate_limit_park(id).is_some_and(|p| !p.cap_reached));

        // What a plugin message does: refused for the login, then kept in the queue.
        let service = &state.session_service;
        let caller = SessionCaller::PluginMessage {
            plugin_id: "cron".to_string(),
        };
        let refused = service
            .send_turn(
                &caller,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    text: "PR #7 was merged",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_session: None,
                    no_revive: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            )
            .await;
        assert!(matches!(refused, Err(SendTurnError::LoginRequired(_))));
        service
            .enqueue_prompt(
                id,
                "kept".into(),
                "PR #7 was merged".into(),
                Vec::new(),
                None,
                crate::server::session_service::QueueSender {
                    plugin: Some("cron".into()),
                    session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            )
            .await
            .unwrap();

        let mut tick = Tick::default();
        tick.run(&state).await;
        assert!(service.sandbox_login.is_held(id));
        crate::session::test_support::write_fake_shared_credential(&shared);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                tick.run(&state).await;
                if !std::fs::read_to_string(&calls)
                    .unwrap_or_default()
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the release resumes the parked session");
        let submission = service.prompt_submission_for_session(id).await.unwrap();
        drop(submission);
        assert!(
            service.sandbox_login.is_held(id),
            "the failed launch keeps the login release retryable"
        );

        // The fake runtime cannot start the worker; a recording fake stands in for it.
        let _cmds = state
            .acp_supervisor
            .test_insert_classified_worker(id, "claude")
            .await;
        let _live = crate::acp::supervisor::test_support::save_agent_record(id, "claude", true);
        let context = {
            let rows = state.instances.read().await;
            let row = &rows[0];
            let store =
                Arc::new(crate::session::Storage::open_reference(&row.source_profile).unwrap());
            let scope = crate::acp::state::NativeObservationScope::capture(row, &store).unwrap();
            let context = scope.context;
            state
                .acp_supervisor
                .current_lease(id)
                .unwrap()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store,
                    generation: row.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                    native_scope: Some(scope),
                }));
            context
        };
        state
            .acp_supervisor
            .test_publish_worker_attached_in(id, Some(context));
        state.acp_supervisor.test_observe_native_ready(id).await;
        state.instances.write().await[0].status = crate::session::Status::Idle;
        tick.run(&state).await;
        let submission = service.prompt_submission_for_session(id).await.unwrap();
        drop(submission);
        assert!(
            service.queued_prompts_snapshot(id).await.is_empty(),
            "{:?}",
            store.replay_from(id, 0)
        );
        let delivered: Vec<String> = store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                crate::acp::Event::UserPromptSent { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(delivered, ["PR #7 was merged"]);
    }

    /// What `aoe acp stop` leaves once the worker is gone: the durable stop token, no record.
    #[cfg(unix)]
    fn settle_a_stop(id: &str) {
        use crate::process::worker_registry as registry;
        let record = registry::WorkerRecord::new(
            id.into(),
            std::process::id(),
            registry::socket_path_for(id).unwrap(),
            "agent".into(),
            "agent".into(),
            "/tmp".into(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
        );
        registry::save(&record).unwrap();
        registry::request_stop(&record).unwrap();
        registry::retire_selected(&record).unwrap();
        assert!(registry::stop_requested(id));
        assert!(registry::load(id).unwrap().is_none());
    }

    /// A plugin message to a stopped, login-less sandbox: refused for the login and
    /// kept in the queue, as the plugin API does.
    #[cfg(unix)]
    async fn plugin_message_kept_for_login(
        service: &Arc<crate::server::session_service::SessionService>,
        id: &str,
    ) {
        use crate::server::session_service::{SendTurnError, SendTurnRequest, SessionCaller};
        let caller = SessionCaller::PluginMessage {
            plugin_id: "cron".to_string(),
        };
        let refused = service
            .send_turn(
                &caller,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    text: "PR #7 was merged",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_session: None,
                    no_revive: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            )
            .await;
        assert!(matches!(refused, Err(SendTurnError::LoginRequired(_))));
        service
            .enqueue_prompt(
                id,
                "kept".into(),
                "PR #7 was merged".into(),
                Vec::new(),
                None,
                crate::server::session_service::QueueSender {
                    plugin: Some("cron".into()),
                    session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            )
            .await
            .unwrap();
    }

    /// The explicit revival a plugin message asks for crosses the stop fence before the hold,
    /// so the automatic resume after the login is admitted and delivers the message once.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_keeps_the_explicit_revival_across_a_settled_stop() {
        let id = "s-login-stopped";
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::TempDir::new().unwrap();
        let mut inst = test_fixtures::structured_instance(id, &project.path().to_string_lossy());
        let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
        let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
        let service = &state.session_service;

        settle_a_stop(id);
        plugin_message_kept_for_login(service, id).await;
        assert!(
            !crate::process::worker_registry::stop_requested(id),
            "the explicit revival consumed the stop token it observed"
        );

        let mut tick = Tick::default();
        tick.run(&state).await;
        assert!(service.sandbox_login.is_held(id));
        crate::session::test_support::write_fake_shared_credential(&shared);
        tick.run(&state).await;
        assert!(!service.sandbox_login.is_held(id));
        assert!(
            !std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .is_empty(),
            "the release resumed the stopped session"
        );

        let _cmds = state
            .acp_supervisor
            .test_insert_classified_worker(id, "claude")
            .await;
        let context = {
            let rows = state.instances.read().await;
            let row = &rows[0];
            let storage = crate::session::Storage::open_reference(&row.source_profile).unwrap();
            crate::acp::state::NativeObservationScope::capture(row, &storage)
                .unwrap()
                .context
        };
        state
            .acp_supervisor
            .test_publish_worker_attached_in(id, Some(context));
        state.acp_supervisor.test_observe_native_ready(id).await;
        state.instances.write().await[0].status = crate::session::Status::Idle;
        service.drain_queued_prompts_once(id).await;
        assert!(service.queued_prompts_snapshot(id).await.is_empty());
        service.drain_queued_prompts_once(id).await;
        let delivered: Vec<String> = state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                crate::acp::Event::UserPromptSent { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(delivered, ["PR #7 was merged"]);
    }

    /// A stop that lands after the explicit revival was admitted still fences the resume.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_hold_respects_a_newer_stop() {
        let id = "s-login-newer-stop";
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::TempDir::new().unwrap();
        let mut inst = test_fixtures::structured_instance(id, &project.path().to_string_lossy());
        let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut inst);
        let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
        let service = &state.session_service;

        settle_a_stop(id);
        plugin_message_kept_for_login(service, id).await;
        settle_a_stop(id);

        let mut tick = Tick::default();
        crate::session::test_support::write_fake_shared_credential(&shared);
        tick.run(&state).await;
        assert!(!service.sandbox_login.is_held(id));
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap_or_default(),
            "",
            "the newer stop fenced the resume"
        );
        assert!(crate::process::worker_registry::stop_requested(id));
        assert_eq!(service.queued_prompts_snapshot(id).await.len(), 1);
    }

    /// Wake-on-drain: a dormant session with a queue must be woken, or its
    /// queue sits behind a worker the resume pass never respawns.
    #[tokio::test]
    async fn drain_queued_prompts_wakes_a_dormant_session_with_a_queue() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        use crate::session::{Instance, Status, View};

        let mut inst = Instance::new("queue", "/tmp/aoe-drain-wake");
        inst.id = "sess-dw".to_string();
        inst.view = View::Structured;
        inst.status = Status::Idle;
        inst.mark_idle_dormant();
        inst.queued_prompts.push(test_fixtures::queued_prompt());
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        drain_queued_prompts(&state).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while state.instances.read().await[0].is_idle_dormant() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session was not woken"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A resume attempt that launch admission cancelled (row still `Stopped`)
    /// pins the id; once the row reads `Idle` with a queue, the pin must lift
    /// so the queue is not stranded behind a worker nothing starts (#5200).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pinned_idle_session_with_a_queue_is_resumed() {
        use crate::session::Status;

        let cases = [
            ("idle with a queue", Status::Idle, 1),
            ("error with a queue", Status::Error, 1),
            ("deliberately stopped with a queue", Status::Stopped, 0),
        ];
        for (name, status, expected_attempts) in cases {
            let id = "sess-pinned";
            let (_home, state, _project) = test_fixtures::test_state(id);
            {
                let mut instances = state.instances.write().await;
                instances[0].status = status;
                instances[0]
                    .queued_prompts
                    .push(test_fixtures::queued_prompt());
            }

            let mut tick = test_fixtures::Tick::default();
            tick.attempted.insert(id.to_string());
            tick.run(&state).await;

            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                expected_attempts,
                "{name}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_start_rearms_a_stopped_session_without_a_queue() {
        use crate::session::Status;
        use axum::{
            extract::{Path, State},
            response::IntoResponse,
        };

        let id = "sess-explicit-start";
        let (_home, state, _project) = test_fixtures::test_state(id);
        let stopped = {
            let mut instances = state.instances.write().await;
            instances[0].status = Status::Stopped;
            instances[0].clone()
        };
        crate::server::test_support::seed_instances_on_disk_for_test(
            &stopped.source_profile,
            vec![stopped.clone()],
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut tick = test_fixtures::Tick::default();
        tick.run(&state).await;
        assert!(
            tick.attempted.contains(id),
            "stopped admission was attempted"
        );
        assert_eq!(test_fixtures::startup_errors(&state, id), 0);

        let response = crate::server::api::sessions::start_session(
            State(Arc::clone(&state)),
            Path(id.to_string()),
            Ok(None),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        tick.run(&state).await;
        assert_eq!(
            test_fixtures::startup_errors(&state, id),
            1,
            "explicit start must retry the fake agent without a queued prompt"
        );
        tick.run(&state).await;
        assert_eq!(
            test_fixtures::startup_errors(&state, id),
            1,
            "one explicit start must not create a retry loop"
        );
    }

    /// A launch-prep race (here: memory and disk disagree on the row) must not
    /// pin the session out of the resume set, or a queued prompt never drains.
    #[tokio::test]
    #[serial_test::serial]
    async fn launch_prep_race_does_not_pin_the_session() {
        let id = "sess-race";
        let (_home, state, _project) = test_fixtures::test_state(id);
        state.instances.write().await[0].title = "renamed in memory only".to_string();

        let mut tick = test_fixtures::Tick::default();
        tick.run(&state).await;

        assert!(!tick.attempted.contains(id));
    }

    /// A durable `aoe acp stop` fence refuses automatic resume; repeated ticks
    /// must not count that as a crash loop, and explicit resume still clears it.
    #[tokio::test]
    #[serial_test::serial]
    async fn durable_user_stop_does_not_crash_loop() {
        use crate::process::worker_registry::{self, ResumeAuthority, WorkerRecord};

        let id = "sess-stopped";
        let (_home, state, project) = test_fixtures::test_state(id);
        let record = WorkerRecord::new(
            id.into(),
            std::process::id(),
            worker_registry::socket_path_for(id).unwrap(),
            "aoe-agent".into(),
            "aoe-agent".into(),
            project.path().to_path_buf(),
            None,
            vec![],
            vec![],
            None,
            None,
        );
        worker_registry::save(&record).unwrap();
        worker_registry::request_stop(&record).unwrap();
        worker_registry::retire_selected(&record).unwrap();

        let mut tick = test_fixtures::Tick::default();
        for _ in 0..=RECONCILER_MAX_RESPAWNS_IN_WINDOW {
            tick.run(&state).await;
        }

        assert_eq!(test_fixtures::startup_errors(&state, id), 0);
        assert!(tick.parked.is_empty());
        let observed = worker_registry::stop_intent(id).unwrap();
        worker_registry::admit_resume(id, ResumeAuthority::Explicit, &observed).unwrap();
    }

    /// A stop holds the queue without spending crash-loop budget or suppressing
    /// retries after an explicit start clears the fence.
    #[tokio::test]
    #[serial_test::serial]
    async fn durable_user_stop_with_a_queue_does_not_crash_loop() {
        use crate::process::worker_registry::{self, WorkerRecord};
        use crate::session::Status;

        for status in [Status::Idle, Status::Error] {
            let id = "sess-stopped-queued";
            let (_home, state, project) = test_fixtures::test_state(id);
            {
                let mut instances = state.instances.write().await;
                instances[0].status = status;
                instances[0]
                    .queued_prompts
                    .push(test_fixtures::queued_prompt());
            }
            let record = WorkerRecord::new(
                id.into(),
                std::process::id(),
                worker_registry::socket_path_for(id).unwrap(),
                "aoe-agent".into(),
                "aoe-agent".into(),
                project.path().to_path_buf(),
                None,
                vec![],
                vec![],
                None,
                None,
            );
            worker_registry::save(&record).unwrap();
            worker_registry::request_stop(&record).unwrap();
            worker_registry::retire_selected(&record).unwrap();

            let mut tick = test_fixtures::Tick::default();
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::Metadata,
                profiles: vec!["default".into()],
            };
            for _ in 0..2 {
                tick.run(&state).await;
            }
            assert_eq!(count_messages(&state, id, STOP_FENCE_MESSAGE), 0);
            assert!(!tick.stop_notified.contains(id));
            assert!(tick.parked.is_empty());
            assert!(tick.respawn_history.get(id).is_none_or(Vec::is_empty));

            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            for _ in 0..=2 * RECONCILER_MAX_RESPAWNS_IN_WINDOW {
                tick.run(&state).await;
            }

            assert!(
                tick.respawn_history.get(id).is_none_or(Vec::is_empty),
                "{status:?}: a fenced session must not charge the budget"
            );
            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                1,
                "{status:?}: one banner for the stop, no crash-loop park"
            );
            assert_eq!(
                count_messages(&state, id, STOP_FENCE_MESSAGE),
                1,
                "{status:?}: the banner names the stop"
            );
            assert!(tick.parked.is_empty());

            // Fresh reconciler state models a daemon restart with the same fence.
            let mut tick = test_fixtures::Tick::default();
            for _ in 0..=2 * RECONCILER_MAX_RESPAWNS_IN_WINDOW {
                tick.run(&state).await;
            }
            assert!(
                worker_registry::stop_requested(id),
                "{status:?}: the fence survives the restart"
            );
            assert!(
                tick.respawn_history.get(id).is_none_or(Vec::is_empty),
                "{status:?}: a restart must not charge the budget either"
            );
            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                2,
                "{status:?}: one more banner after the restart, no crash-loop park"
            );
            assert_eq!(
                count_messages(&state, id, STOP_FENCE_MESSAGE),
                2,
                "{status:?}: each process shows the stop banner once"
            );

            // Admission clears the fence; even a failed launch must not leave
            // the queue held by the old stop notice.
            let observed = worker_registry::stop_intent(id).unwrap();
            worker_registry::admit_resume(
                id,
                worker_registry::ResumeAuthority::Explicit,
                &observed,
            )
            .unwrap();
            tick.run(&state).await;
            assert_eq!(
                tick.respawn_history.get(id).map_or(0, Vec::len),
                1,
                "{status:?}: the explicit start is a real attempt"
            );
            assert_eq!(test_fixtures::startup_errors(&state, id), 3, "{status:?}");
            assert!(!tick.stop_notified.contains(id));
            tick.run(&state).await;
            assert_eq!(tick.respawn_history.get(id).map_or(0, Vec::len), 2);
        }
    }

    fn count_messages(state: &AppState, id: &str, text: &str) -> usize {
        state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, e)| {
                matches!(e, crate::acp::Event::AgentStartupError { message, .. } if message == text)
            })
            .count()
    }
}
