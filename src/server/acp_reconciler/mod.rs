//! Structured view worker reconciler: each 2s tick brings on-disk session state and the supervisor's worker pool into agreement.

mod idle;
mod mcp_reload;
mod rate_limit;
mod resume;
#[cfg(test)]
pub(crate) use resume::seed_in_flight_status;
#[cfg(test)]
mod test_fixtures;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::AppState;
use crate::acp::event_store::EventStore;
use crate::acp::state::StartupCause;
use crate::daemon::AcpWorkerState;
use crate::session::Instance;
use crate::time::Timestamp;

pub(crate) use idle::holds_worker;
pub(crate) use rate_limit::MAX_SCHEDULED_WAKE_FAILURES;
pub(crate) use rate_limit::{
    discard_restart_continuation, install_rate_limit_continuation, prepare_restart_continuation,
};
#[cfg(test)]
pub(crate) use rate_limit::{failover_in_flight, reap_rate_limit_resumes, ContinuationOutcome};
pub(crate) use rate_limit::{
    failover_target, first_free_account_blocking, launch_account, note_failed_swap, pool_exhausted,
    preferred_account, FailoverSettings,
};
pub(crate) use resume::{trigger_resume_background, trigger_resume_observing, ResumeTrigger};

use resume::{resume_one, ResumeTarget};

/// Crash-loop budget (#1945): temporary admission and capacity refusals refund their entry.
/// Exhaustion parks a session until explicit retry.
const RECONCILER_MAX_RESPAWNS_IN_WINDOW: usize = 5;
const PARK_NOTICE_ATTEMPTS: usize = 5;
const RECONCILER_RESPAWN_WINDOW: Duration = Duration::from_secs(60);

/// Parallel resume cap; each claude-agent-acp boot is memory-heavy (#1088).
const MAX_CONCURRENT_RESUMES: u32 = 4;

const MAX_CONCURRENT_CONTAINER_CHECKS: usize = 8;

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
    respawn_history: &mut RespawnHistory,
    capacity_deferred: &mut HashSet<String>,
) {
    attempted.remove(id);
    parked.remove(id);
    respawn_history.recent.remove(id);
    respawn_history.initialize_retries.remove(id);
    capacity_deferred.remove(id);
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

/// Publishes the park notice, unless the newest startup error names a folder to fix or a missing
/// sign-in: the notice would replace the only banner that says how. The seq check covers the
/// auto-spawn after a create, whose error is published without the instance lock.
async fn publish_park_notice(state: &Arc<AppState>, id: &str, message: String) {
    let supervisor = &state.acp_supervisor;
    let notice = crate::acp::Event::AgentStartupError {
        message,
        cause: None,
        scheduled_wake: false,
    };
    for _ in 0..PARK_NOTICE_ATTEMPTS {
        let Some(seq) = supervisor.settled_seq(id) else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let newest = query_flushed(
            supervisor,
            &state.acp_event_store,
            id,
            "startup error",
            EventStore::unassigned_startup_error,
        )
        .await
        .flatten();
        #[cfg(test)]
        crate::server::acp_events::retry_test_gate::RevertGate::wait(&format!("{id}#park")).await;
        if matches!(
            newest,
            Some((
                _,
                _,
                Some(StartupCause::SandboxConfigUnreadable { .. } | StartupCause::AuthRequired)
            ))
        ) || supervisor.publish_if_seq(id, &notice, seq)
        {
            return;
        }
    }
    tracing::warn!(target: "acp.supervisor", session = %id, "park notice not published");
}

/// Banner for a session whose queued prompts wait behind a durable stop.
const STOP_FENCE_MESSAGE: &str = "Structured view worker was stopped (aoe acp stop); queued prompts wait until the session is started again.";

#[derive(Debug, Clone)]
enum ResumeOutcome {
    Attached,
    InitializeRetry {
        lifecycle_generation: u64,
        owed: bool,
    },
    /// Attachment, retirement or launch prep lost a race; retry next tick unless parked.
    Retry,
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
}

enum InitializeRetry {
    Owed,
    Exhausted(PendingPrompts),
}

#[derive(Default)]
struct PendingPrompts {
    latest_queued_seq: Option<u64>,
    due_schedules: HashSet<(String, Timestamp)>,
}

impl PendingPrompts {
    fn for_session(inst: &Instance, now: Timestamp) -> Option<Self> {
        let latest_queued_seq = inst.queued_prompts.iter().map(|prompt| prompt.seq).max();
        let due_schedules: HashSet<_> =
            crate::server::session_service::due_prompts(&inst.scheduled_prompts, now)
                .map(|(due_at, prompt)| (prompt.id.clone(), due_at))
                .collect();
        (latest_queued_seq.is_some() || !due_schedules.is_empty()).then_some(Self {
            latest_queued_seq,
            due_schedules,
        })
    }

    fn has_new_work(&self, exhausted: &Self) -> bool {
        self.latest_queued_seq > exhausted.latest_queued_seq
            || !self.due_schedules.is_subset(&exhausted.due_schedules)
    }
}

#[derive(Default)]
pub struct RespawnHistory {
    recent: HashMap<String, Vec<Instant>>,
    initialize_retries: HashMap<String, (u64, InitializeRetry)>,
}

impl RespawnHistory {
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&String) -> bool) {
        self.recent.retain(|id, _| keep(id));
        self.initialize_retries.retain(|id, _| keep(id));
    }
}

/// When each cadence-gated pass last ran.
#[derive(Default)]
pub struct ReapCadence {
    pub idle: Option<Instant>,
    pub rate_limit: Option<Instant>,
    pub terminal_repair: Option<Instant>,
    pub plugin_revision: Option<u64>,
    pub mcp_pass_running: Arc<std::sync::atomic::AtomicBool>,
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
fn is_resumable(i: &Instance) -> bool {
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
pub(crate) async fn query_flushed<T: Send + 'static>(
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
pub(super) async fn query_store<T: Send + 'static>(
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
    respawn_history: &mut RespawnHistory,
    parked: &mut HashSet<String>,
    capacity_deferred: &mut HashSet<String>,
    stop_notified: &mut HashSet<String>,
) {
    let supervisor = &state.acp_supervisor;
    supervisor
        .retry_pending_teardowns_in(&state.runtime.work)
        .await;
    crate::server::api::recover_pending_terminal_handoffs(
        state,
        crate::server::api::HandoffRecovery::Maintenance,
    )
    .await;

    // Before the reaper, so this tick's reaper tears down the drained handle.
    resume::respawn_drained_stale_workers(state).await;
    mcp_reload::start_pass(
        state,
        &mut cadence.plugin_revision,
        &cadence.mcp_pass_running,
    );

    // Retire stopped workers and re-arm sessions with pending restart markers.
    let mut restart_requested = HashSet::new();
    for id in supervisor.reap_user_stopped().await {
        forget_session_budget(&id, attempted, parked, respawn_history, capacity_deferred);
        restart_requested.insert(id);
    }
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
        forget_session_budget(&id, attempted, parked, respawn_history, capacity_deferred);
        restart_requested.insert(id);
    }
    for id in supervisor.take_explicit_retries() {
        if supervisor.worker_state(&id).await == AcpWorkerState::Stopping {
            supervisor.note_explicit_retry(&id);
            continue;
        }
        attempted.remove(&id);
        respawn_history.initialize_retries.remove(&id);
        restart_requested.insert(id);
    }
    for id in supervisor.take_restart_budget_resets() {
        parked.remove(&id);
        respawn_history.recent.remove(&id);
        respawn_history.initialize_retries.remove(&id);
        capacity_deferred.remove(&id);
    }
    // Pre-session startup failures re-arm under the ordinary budget.
    for id in supervisor.take_startup_failures() {
        attempted.remove(&id);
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
    // Before the snapshot so a released park respawns this same tick.
    let mut released_from_park = if due(
        &mut cadence.rate_limit,
        rate_limit::RATE_LIMIT_RESUME_INTERVAL,
    ) {
        rate_limit::clear_served_accounts(state).await;
        rate_limit::reap_rate_limit_resumes(state, attempted, parked).await
    } else {
        HashMap::new()
    };

    // Triaged sessions are excluded so an archive/snooze teardown is not undone (#1581).
    let now = Timestamp::now();
    let (targets, with_queued_prompts, mut pending_not_stopped): (
        Vec<ResumeTarget>,
        HashSet<String>,
        HashMap<String, PendingPrompts>,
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
                .filter(|i| is_resumable(i) && i.status != crate::session::Status::Stopped)
                .filter_map(|i| {
                    PendingPrompts::for_session(i, now).map(|work| (i.id.clone(), work))
                })
                .collect(),
        )
    };
    let live: HashSet<&String> = targets.iter().map(|t| &t.id).collect();
    attempted.retain(|id| live.contains(id));
    parked.retain(|id| live.contains(id));
    respawn_history.retain(|id| live.contains(id));
    capacity_deferred.retain(|id| live.contains(id));
    stop_notified
        .retain(|id| live.contains(id) && crate::process::worker_registry::stop_requested(id));

    // Must precede scheduling: capacity counts registry entries, so dead
    // entries would block legitimate spawns.
    sweep_orphan_workers(state, &live).await;
    readopt_orphan_runners(state, attempted).await;
    state.session_service.retry_prompt_outcomes().await;
    drain_pending_initial_turns(state).await;
    drain_queued_prompts(state).await;
    drain_scheduled_prompts(state).await;

    let login = &state.session_service.sandbox_login;
    for id in release_logged_in(state, login.held_ids()).await {
        login.release(&id);
        let seq = crate::time::Timestamp::now().as_millis();
        let (push_state, held_id) = (Arc::clone(state), id.clone());
        state
            .runtime
            .work
            .spawn("server.push_clear_login", async move {
                crate::server::push::clear_sandbox_login_push(&push_state, &held_id, seq).await;
            });
        forget_session_budget(&id, attempted, parked, respawn_history, capacity_deferred);
        // A turn kept for the login waits on this resume; a rate-limit park must not strand it.
        if with_queued_prompts.contains(&id) {
            released_from_park.insert(id, rate_limit::ParkRelease::Ordinary);
        }
    }

    // Asked together: each answer can take as long as the runtime is given.
    let mut missing_container: HashMap<String, bool> = HashMap::new();
    let mut asking = futures_util::stream::iter(
        targets
            .iter()
            .map(|target| target.id.clone())
            .filter(|id| {
                (!attempted.contains(id) || pending_not_stopped.contains_key(id))
                    && !stop_notified.contains(id)
                    && !parked.contains(id)
                    && !login.is_held(id)
            })
            .collect::<Vec<_>>(),
    )
    .map(|id| async move {
        let waits = match supervisor.worker_state(&id).await {
            AcpWorkerState::Absent => state.session_service.waits_on_missing_container(&id).await,
            _ => None,
        };
        (id, waits)
    })
    .buffer_unordered(MAX_CONCURRENT_CONTAINER_CHECKS);
    while let Some((id, waits)) = asking.next().await {
        if let Some(waits) = waits {
            missing_container.insert(id, waits);
        }
    }
    drop(asking);

    let mut tasks = Vec::new();
    for mut target in targets {
        let id = target.id.clone();
        // An independent wake clears `attempted` and starts a new recovery.
        if respawn_history
            .initialize_retries
            .get(&id)
            .is_some_and(|(generation, retry)| {
                *generation != target.lifecycle_generation
                    || (matches!(retry, InitializeRetry::Exhausted(_)) && !attempted.contains(&id))
            })
        {
            respawn_history.initialize_retries.remove(&id);
            attempted.remove(&id);
        }
        let initialize_retry = respawn_history
            .initialize_retries
            .get(&id)
            .map(|(_, retry)| retry);
        let mut initialize_retry_owed = matches!(initialize_retry, Some(InitializeRetry::Owed));
        let worker_state = supervisor.worker_state(&id).await;
        if attempted.contains(&id) {
            // A queued or due prompt normally re-arms a failed launch (#5200).
            let pending = pending_not_stopped.get(&id);
            let retry_for_queue = worker_state == AcpWorkerState::Absent
                && pending.is_some_and(|work| match initialize_retry {
                    Some(InitializeRetry::Exhausted(exhausted)) => work.has_new_work(exhausted),
                    _ => true,
                });
            // A restart marker can land after the reaper ran: add-project (#3103)
            // writes it only once the moved workspace is durable.
            let restart_marker = worker_state != AcpWorkerState::Stopping
                && supervisor.take_late_restart_marker(&id);
            if !retry_for_queue && !restart_marker {
                continue;
            }
            if restart_marker {
                forget_session_budget(&id, attempted, parked, respawn_history, capacity_deferred);
                initialize_retry_owed = false;
                restart_requested.insert(id.clone());
            }
        }
        match worker_state {
            AcpWorkerState::Running | AcpWorkerState::Resuming => {
                // Already owned; a live worker is also the user's retry, so un-park.
                forget_session_budget(&id, attempted, parked, respawn_history, capacity_deferred);
                attempted.insert(id);
                continue;
            }
            AcpWorkerState::Stopping => {
                if !initialize_retry_owed {
                    attempted.insert(id);
                }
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
        // A stop fences automatic resumes, but is not a crash-loop park.
        if crate::process::worker_registry::stop_requested(&id) {
            let owes_notice = with_queued_prompts.contains(&id) && !stop_notified.contains(&id);
            let waiting = missing_container.get(&id).copied();
            if owes_notice && waiting.is_none() {
                continue;
            }
            if owes_notice
                && waiting == Some(false)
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
        // A removed container waits for an explicit start, whatever is queued (#6971).
        if !restart_requested.contains(&id) {
            let Some(&waiting) = missing_container.get(&id) else {
                continue;
            };
            if waiting {
                tracing::debug!(
                    target: "acp.supervisor",
                    session = %id,
                    "holding respawn: the sandbox container is gone"
                );
                attempted.insert(id);
                continue;
            }
        }
        // A rate-limit park (#3514) is left to the auto-resume pass; a cap park
        // (#3688) is released by a queued prompt.
        target.scheduled_wake =
            released_from_park.get(&id) == Some(&rate_limit::ParkRelease::Scheduled);
        if !released_from_park.contains_key(&id) {
            let park = query_store(&state.acp_event_store, &id, "rate-limit park", |s, id| {
                s.rate_limit_park(id)
            })
            .await
            .flatten();
            if let Some(park) =
                park.filter(|p| !p.cap_reached || !with_queued_prompts.contains(&id))
            {
                tracing::debug!(
                    target: "acp.supervisor",
                    session = %id,
                    cap_reached = park.cap_reached,
                    "holding respawn: session is parked on a rate limit"
                );
                attempted.insert(id);
                continue;
            }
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
            if restart_requested.contains(&id) {
                supervisor.note_explicit_retry(&id);
            }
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
        if record_and_check_respawn_budget(&mut respawn_history.recent, &id, Instant::now()) {
            tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                max_respawns = RECONCILER_MAX_RESPAWNS_IN_WINDOW,
                window_secs = RECONCILER_RESPAWN_WINDOW.as_secs(),
                "structured-view worker respawn budget exhausted; parking session"
            );
            if parked.insert(id.clone()) {
                let admission = crate::server::api::admit_startup_error(
                    state,
                    &id,
                    &target.source_profile,
                    target.lifecycle_generation,
                )
                .await;
                if admission.is_some() {
                    publish_park_notice(state, &id, park_message(&target.project_path)).await;
                }
            }
            attempted.insert(id);
            continue;
        }
        attempted.insert(id);
        tasks.push((target, initialize_retry_owed));
    }
    if tasks.is_empty() {
        return;
    }

    let resume_limit = MAX_CONCURRENT_RESUMES
        .min(state.acp_supervisor.max_concurrent_workers())
        .max(1);
    let semaphore = Arc::new(Semaphore::new(resume_limit as usize));
    let mut set: JoinSet<(String, ResumeOutcome)> = JoinSet::new();
    for (target, initialize_retry_owed) in tasks {
        let state = Arc::clone(state);
        let sem = Arc::clone(&semaphore);
        set.spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return (target.id, ResumeOutcome::SpawnFinished);
            };
            let id = target.id.clone();
            (id, resume_one(state, target, initialize_retry_owed).await)
        });
    }

    while let Some(result) = set.join_next().await {
        match result {
            Ok((
                id,
                ResumeOutcome::InitializeRetry {
                    lifecycle_generation,
                    owed,
                },
            )) => {
                let retry = if owed {
                    attempted.remove(&id);
                    InitializeRetry::Owed
                } else {
                    InitializeRetry::Exhausted(pending_not_stopped.remove(&id).unwrap_or_default())
                };
                respawn_history
                    .initialize_retries
                    .insert(id, (lifecycle_generation, retry));
            }
            Ok((id, ResumeOutcome::Retry)) => {
                if !parked.contains(&id) {
                    attempted.remove(&id);
                    if restart_requested.contains(&id) {
                        supervisor.note_explicit_retry(&id);
                    }
                }
            }
            Ok((id, ResumeOutcome::AdmissionDeferred)) => {
                refund_respawn_attempt(&mut respawn_history.recent, &id);
                attempted.remove(&id);
                if restart_requested.contains(&id) {
                    supervisor.note_explicit_retry(&id);
                }
            }
            Ok((
                id,
                ResumeOutcome::CapacityDeferred {
                    message,
                    source_profile,
                    lifecycle_generation,
                },
            )) => {
                refund_respawn_attempt(&mut respawn_history.recent, &id);
                // Never pin: `attempted` would skip the session forever.
                attempted.remove(&id);
                // `publish_startup_error` does not dedup, so publish once per transition.
                if capacity_deferred.insert(id.clone()) {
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
            Ok((id, ResumeOutcome::Attached | ResumeOutcome::SpawnFinished)) => {
                respawn_history.initialize_retries.remove(&id);
                capacity_deferred.remove(&id);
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

/// A `Resuming` reservation is not a worker: the drain would wait on it while the
/// spawn that holds it needs the prompt-submission lock.
async fn has_live_worker(state: &AppState, id: &str) -> bool {
    state.acp_supervisor.worker_state(id).await == crate::daemon::AcpWorkerState::Running
}

/// Sessions whose pending initial turn (#2897) is ready to drain: a live worker
/// is attached and the turn is deliverable.
async fn pending_turn_drain_ids(state: &AppState) -> Vec<String> {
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
    let mut ready = Vec::new();
    for id in candidates {
        if has_live_worker(state, &id).await {
            ready.push(id);
        }
    }
    ready
}

/// Spawns the pending-initial-turn drain for sessions with a live worker, and the
/// terminal drain for terminal sessions.
async fn drain_pending_initial_turns(state: &Arc<AppState>) {
    for id in pending_turn_drain_ids(state).await {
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
            state.runtime.work.spawn("acp.queue_drain", async move {
                service.drain_queued_prompts_once(&id).await
            });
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

async fn drain_scheduled_prompts(state: &Arc<AppState>) {
    let now = crate::time::Timestamp::now();
    let candidates: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|inst| {
            is_untriaged_structured(inst)
                && inst.status != crate::session::Status::Stopped
                && crate::server::session_service::has_due_prompt(inst, now)
        })
        .map(|inst| (inst.id.clone(), inst.is_idle_dormant()))
        .collect();
    for (id, dormant) in candidates {
        if crate::process::worker_registry::stop_requested(&id) {
            continue;
        }
        let service = Arc::clone(&state.session_service);
        if !service.fold_control_state(&id).await.accepts_queue_drain() {
            continue;
        }
        match state.acp_supervisor.worker_state(&id).await {
            AcpWorkerState::Running => {}
            AcpWorkerState::Absent if dormant => {}
            _ => continue,
        }
        state
            .runtime
            .work
            .spawn("acp.scheduled_prompt", async move {
                service.drain_scheduled_prompt(&id).await
            });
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

pub(crate) struct WorkerRetirementClaim {
    state: Arc<AppState>,
    identity: (String, crate::acp::runner_lifecycle::RunnerIdentity),
}

impl WorkerRetirementClaim {
    pub(crate) fn try_acquire(
        state: &Arc<AppState>,
        id: &str,
        runner: crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> Option<Self> {
        let identity = (id.to_owned(), runner);
        state
            .acp_worker_retirements
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(identity.clone())
            .then(|| Self {
                state: Arc::clone(state),
                identity,
            })
    }
}

impl Drop for WorkerRetirementClaim {
    fn drop(&mut self) {
        self.state
            .acp_worker_retirements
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
        if pending_handoffs.contains(&record.session_id) || live.contains(&record.session_id) {
            continue;
        }
        let runner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record);
        let Some(claim) = WorkerRetirementClaim::try_acquire(state, &record.session_id, runner)
        else {
            continue;
        };
        if state.acp_supervisor.is_owned(&record.session_id).await {
            continue;
        }
        let claim = Arc::new(claim);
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

    #[tokio::test]
    #[serial_test::serial]
    async fn a_resume_reservation_is_not_drained_as_a_live_worker() {
        use crate::acp::supervisor::{ResumeKind, ResumeReservationOutcome};
        let (_home, state, _project) = test_state("s-res");
        state
            .session_service
            .set_pending_initial_turn(
                "s-res",
                "go".into(),
                Vec::new(),
                crate::daemon::PromptOrigin::Unknown,
            )
            .await;
        let outcome = state
            .acp_supervisor
            .begin_resume(
                "s-res",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, ResumeReservationOutcome::Reserved(_)));
        assert!(state.acp_supervisor.is_running("s-res").await);
        let instances = state.instances.read().await;
        let inst = instances.iter().find(|i| i.id == "s-res").unwrap();
        assert!(is_resumable(inst) && inst.pending_initial_turn.is_some());
        drop(instances);
        assert!(pending_turn_drain_ids(&state).await.is_empty());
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
    async fn initialize_timeout_retries_once_after_teardown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::acp::acp_client::AcpError;
        use crate::acp::supervisor::Launcher;
        use crate::server::test_support as fixtures;

        for failure in [
            None,
            Some(AcpError::InitializeTimedOut("initialize timed out".into())),
            Some(AcpError::Transport("transport closed".into())),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let fails = failure.is_some();
            let mut row = workerless_restart_row(home.path(), crate::session::Status::Idle);
            if fails {
                row.queued_prompts.push(test_fixtures::queued_prompt());
            }
            let id = row.id.clone();
            let launches = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&launches);
            let success = fixtures::succeeding_launcher();
            let failure = std::sync::Mutex::new(failure);
            let launcher: Launcher = Arc::new(move |config, id| {
                let error = if counted.fetch_add(1, Ordering::Relaxed) == 0 {
                    Some(AcpError::InitializeTimedOut("initialize timed out".into()))
                } else {
                    failure.lock().unwrap().take()
                };
                match error {
                    Some(error) => Box::pin(async move { Err(error) }),
                    None => success(config, id),
                }
            });
            let state = fixtures::build_test_app_state_with_launcher(vec![row], launcher);
            fixtures::seed_native_rows_for_test(&state).await;

            let mut tick = Tick::default();
            tick.run(&state).await;
            assert_eq!(launches.load(Ordering::Relaxed), 1);
            assert_eq!(startup_errors(&state, &id), 0);

            let lease = state.acp_supervisor.test_hold_stopping(&id).unwrap();
            tick.run(&state).await;
            assert_eq!(launches.load(Ordering::Relaxed), 1);

            state.acp_supervisor.test_settle_stopping(&lease);
            tick.run(&state).await;
            if fails {
                tick.run(&state).await;
                assert_eq!(startup_errors(&state, &id), 1);
            } else {
                assert_eq!(
                    state.acp_supervisor.worker_state(&id).await,
                    AcpWorkerState::Running
                );
            }
            assert_eq!(launches.load(Ordering::Relaxed), 2);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn later_prompts_wake_an_exhausted_recovery() {
        use std::sync::atomic::Ordering;

        use crate::server::test_support as fixtures;

        for scheduled in [false, true] {
            let home = crate::session::test_support::isolate_app_dir();
            let mut row = workerless_restart_row(home.path(), crate::session::Status::Idle);
            row.queued_prompts.push(test_fixtures::queued_prompt());
            if scheduled {
                row.scheduled_prompts.push(crate::session::ScheduledPrompt {
                    id: "later-schedule".into(),
                    text: "Follow up".into(),
                    due_at: Some(Timestamp::now() + crate::time::Duration::hours(1)),
                    delivery_started: false,
                    delivery_attempt: None,
                });
            }
            let id = row.id.clone();
            let generation = row.lifecycle_generation;
            let (launcher, launches) = fixtures::counting_failing_launcher();
            let state = fixtures::build_test_app_state_with_launcher(vec![row], launcher);
            fixtures::seed_native_rows_for_test(&state).await;
            let mut tick = Tick::default();
            tick.respawn_history
                .initialize_retries
                .insert(id.clone(), (generation, InitializeRetry::Owed));

            tick.run(&state).await;
            tick.run(&state).await;
            assert_eq!(launches.load(Ordering::Relaxed), 1);
            assert_eq!(startup_errors(&state, &id), 1);

            let mut rows = state.instances.write().await;
            if scheduled {
                rows[0].scheduled_prompts[0].due_at = Some(Timestamp::now());
            } else {
                rows[0]
                    .queued_prompts
                    .push(crate::daemon::QueuedPromptEntry {
                        id: "q-2".into(),
                        seq: 2,
                        ..test_fixtures::queued_prompt()
                    });
            }
            drop(rows);
            fixtures::seed_native_rows_for_test(&state).await;

            tick.run(&state).await;
            assert_eq!(launches.load(Ordering::Relaxed), 2, "scheduled={scheduled}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_sandbox_prep_failure_spends_the_owed_retry() {
        let home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::TempDir::new().unwrap();
        let config = project.path().join(".agent-of-empires");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(config.join("config.toml"), "not toml").unwrap();
        let id = "s-retry-prep";
        let mut row = test_fixtures::sandboxed_instance(
            home.path(),
            id,
            &project.path().to_string_lossy(),
            false,
        );
        row.queued_prompts.push(test_fixtures::queued_prompt());
        let generation = row.lifecycle_generation;
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let mut tick = Tick::default();
        tick.respawn_history
            .initialize_retries
            .insert(id.into(), (generation, InitializeRetry::Owed));

        tick.run(&state).await;
        let (message, _, _) = state.acp_event_store.unassigned_startup_error(id).unwrap();
        assert!(
            message.contains("sandbox container ensure failed"),
            "{message}"
        );
        tick.run(&state).await;
        assert_eq!(startup_errors(&state, id), 1);
    }

    async fn restart_response(
        state: Arc<AppState>,
        id: &str,
        content_type: &str,
    ) -> axum::response::Response {
        use axum::{body::Body, http::Request, middleware::from_fn, routing::post, Router};
        use tower::ServiceExt;

        Router::new()
            .route(
                "/api/sessions/{id}/acp/restart",
                post(crate::server::api::restart_acp)
                    .layer(from_fn(crate::server::router::acp_restart_json)),
            )
            .with_state(state)
            .oneshot(
                Request::post(format!("/api/sessions/{id}/acp/restart"))
                    .header("content-type", content_type)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn restart_fixture(state: Arc<AppState>, id: &str) {
        let response = restart_response(state, id, "application/json").await;
        assert_restart_running(response).await;
    }

    async fn assert_restart_running(response: axum::response::Response) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }

    /// The launch's caller publishes the newest error, so it has to repeat the typed cause.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_resume_keeps_the_typed_cause() {
        use crate::server::test_support as fixtures;
        let home = crate::session::test_support::isolate_app_dir();
        let row = workerless_restart_row(home.path(), crate::session::Status::Idle);
        let id = row.id.clone();
        let launcher = fixtures::unauthenticated_launcher();
        let state = fixtures::build_test_app_state_with_launcher(vec![row], launcher);
        fixtures::seed_native_rows_for_test(&state).await;

        Tick::default().run(&state).await;

        assert_eq!(
            test_fixtures::newest_startup_cause(&state, &id),
            Some(StartupCause::AuthRequired)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn acp_restart_drains_the_queue_after_the_respawn_budget_parks_it() {
        use crate::acp::dispatch::PromptReceipt;
        use crate::server::{session_service::PromptAdmission, test_support as fixtures};

        let home = crate::session::test_support::isolate_app_dir();
        let mut row = workerless_restart_row(home.path(), crate::session::Status::Error);
        row.source_profile = "work".into();
        let id = row.id.clone();
        let queued = test_fixtures::queued_prompt();
        let prompt_id = queued.id.clone();
        row.queued_prompts.push(queued);
        let (launcher, events) = fixtures::succeeding_launcher_with_senders();
        let state = fixtures::build_test_app_state_with_launcher(vec![row], launcher);
        fixtures::seed_native_rows_for_test(&state).await;
        let mut tick = Tick::default();
        tick.respawn_history.recent.insert(
            id.clone(),
            vec![Instant::now(); RECONCILER_MAX_RESPAWNS_IN_WINDOW],
        );
        tick.run(&state).await;
        assert!(tick.parked.contains(&id));
        assert_eq!(test_fixtures::startup_errors(&state, &id), 1, "park notice");

        restart_fixture(state.clone(), &id).await;
        assert_eq!(
            state.acp_supervisor.worker_state(&id).await,
            AcpWorkerState::Running
        );
        let _record = crate::acp::supervisor::test_support::save_agent_record(&id, "claude", true);
        let sender = events.lock().unwrap()[0].clone();
        let listener = assign_restart_worker(&state, sender).await;
        tick.run(&state).await;
        assert!(!tick.parked.contains(&id));
        fixtures::drain_runtime_work_for_test(&state).await;
        assert!(matches!(
            state
                .session_service
                .prompt_admission(&id, &prompt_id)
                .await,
            Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
        ));
        state.shutdown.cancel();
        listener.await.unwrap();
    }

    #[cfg(unix)]
    async fn assign_restart_worker(
        state: &Arc<AppState>,
        sender: tokio::sync::mpsc::Sender<crate::acp::Event>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = tokio::spawn(crate::server::acp_events::acp_event_listener(state.clone()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.acp_events_tx.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            sender
                .send(crate::acp::Event::AcpSessionAssigned {
                    acp_session_id: "resumed".into(),
                })
                .await
                .unwrap();
            while state.instances.read().await[0].status != crate::session::Status::Idle {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the replacement assigns its ACP session");
        listener
    }

    const INTERRUPTED: &str = "finish the interrupted turn";

    fn workerless_restart_row(
        project: &std::path::Path,
        status: crate::session::Status,
    ) -> Instance {
        let mut row = Instance::new("workerless restart", &project.to_string_lossy());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        row.status = status;
        row
    }

    fn seed_restart_park(state: &AppState, id: &str) {
        use crate::acp::{state::RateLimitInfo, Event};
        let now = crate::time::Timestamp::now() - crate::time::Duration::hours(1);
        let events = [
            Event::UserPromptSent {
                text: INTERRUPTED.into(),
                attachments: Vec::new(),
                merged_prompt_ids: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::RateLimit {
                info: RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(now),
                    kind: "usage".into(),
                },
            },
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            },
        ];
        state.acp_supervisor.flush_events();
        let base = state.acp_event_store.highest_seq(id);
        for (index, event) in events.iter().enumerate() {
            state
                .acp_event_store
                .record_at(id, base + index as u64 + 1, event, now.as_millis())
                .unwrap();
        }
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_owned(), base + events.len() as u64)]);
    }

    fn launcher_checking_restart_turn(
        expected: Option<&'static str>,
        newer_prompt: bool,
    ) -> crate::acp::supervisor::Launcher {
        use crate::server::test_support as fixtures;

        let launcher = fixtures::succeeding_launcher();
        Arc::new(move |config, id| {
            let rows = fixtures::load_instances_from_disk_for_test("default");
            let stored = rows.iter().find(|row| row.id == id.0).unwrap();
            assert_eq!(
                stored
                    .pending_initial_turn
                    .as_ref()
                    .map(|turn| turn.text.as_str()),
                expected
            );
            assert_eq!(
                stored.queued_prompts.first().map(|row| row.id.as_str()),
                newer_prompt.then_some("q-1")
            );
            launcher(config, id)
        })
    }

    fn start_cli_restart(
        state: &Arc<AppState>,
        id: &str,
    ) -> tokio::task::JoinHandle<axum::response::Response> {
        let (state, id) = (state.clone(), id.to_owned());
        tokio::spawn(async move {
            restart_response(state, &id, crate::acp::protocol::ACP_RESTART_CONTENT_TYPE).await
        })
    }

    async fn restart_with_late_park(state: Arc<AppState>, id: &str) -> axum::response::Response {
        use crate::server::acp_events::retry_test_gate::RevertGate;

        state.acp_supervisor.test_insert_worker(id).await;
        let (gate, preparing) = RevertGate::arm(&format!("{id}#prepare"));
        let task = start_cli_restart(&state, id);
        tokio::time::timeout(Duration::from_secs(5), preparing)
            .await
            .unwrap()
            .unwrap();
        seed_restart_park(&state, id);
        gate.release();
        task.await.unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_restart_resolves_the_durable_turn_before_launch() {
        use crate::server::test_support as fixtures;
        use crate::session::Status;

        let home = crate::session::test_support::isolate_app_dir();
        for (status, newer_prompt, expected) in [
            (Status::Stopped, false, None),
            (Status::Error, false, Some(INTERRUPTED)),
            (Status::Error, true, None),
        ] {
            let mut row = workerless_restart_row(home.path(), status);
            let id = row.id.clone();
            if newer_prompt {
                let mut stale = crate::session::PendingInitialTurn::for_test(INTERRUPTED);
                stale.synthesized = true;
                row.pending_initial_turn = Some(stale);
                row.queued_prompts.push(crate::daemon::QueuedPromptEntry {
                    created_at: (crate::time::Timestamp::now() + crate::time::Duration::hours(1))
                        .to_rfc3339(),
                    ..test_fixtures::queued_prompt()
                });
            }
            let state = fixtures::build_test_app_state_with_launcher(
                vec![row],
                launcher_checking_restart_turn(expected, newer_prompt),
            );
            fixtures::seed_native_rows_for_test(&state).await;
            let response = if expected.is_some() {
                restart_with_late_park(state.clone(), &id).await
            } else {
                if newer_prompt {
                    seed_restart_park(&state, &id);
                }
                restart_response(
                    state.clone(),
                    &id,
                    crate::acp::protocol::ACP_RESTART_CONTENT_TYPE,
                )
                .await
            };
            assert_restart_running(response).await;
            assert_eq!(
                state.acp_supervisor.worker_state(&id).await,
                AcpWorkerState::Running
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_restart_refuses_when_the_interrupted_turn_cannot_be_saved() {
        use crate::server::test_support as fixtures;

        let home = crate::session::test_support::isolate_app_dir();
        let row = workerless_restart_row(home.path(), crate::session::Status::Error);
        let id = row.id.clone();
        let (launcher, workers) = fixtures::succeeding_launcher_with_senders();
        let state = fixtures::build_test_app_state_with_launcher(vec![row], launcher);
        fixtures::seed_native_rows_for_test(&state).await;
        seed_restart_park(&state, &id);
        let mut installs = state.session_service.arm_install_barrier();
        let pending = start_cli_restart(&state, &id);
        let (installing, proceed) = tokio::time::timeout(Duration::from_secs(5), installs.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(installing, id);
        let _failure = fixtures::fail_session_writes_for_test("default");
        proceed.send(()).unwrap();
        assert!(pending.await.unwrap().status().is_server_error());
        assert!(workers.lock().unwrap().is_empty());
        state.acp_supervisor.flush_events();
        let store = &state.acp_event_store;
        assert!(store.rate_limit_park(&id).is_some());
        assert!(!store
            .replay_from(&id, 0)
            .iter()
            .any(|(_, event)| matches!(event, crate::acp::Event::RateLimitAutoResumed { .. })));
    }

    async fn queue_during_restart(state: Arc<AppState>, id: &str) -> axum::http::StatusCode {
        use axum::{body::Body, http::Request, routing::post, Router};
        use tower::ServiceExt;

        Router::new()
            .route(
                "/api/sessions/{id}/queue",
                post(crate::server::api::queue_enqueue),
            )
            .with_state(state)
            .oneshot(
                Request::post(format!("/api/sessions/{id}/queue"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"id":"newer","text":"new instruction"}"#))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_restart_keeps_a_new_prompt_queued_during_launch() {
        use crate::server::{acp_events::retry_test_gate::RevertGate, test_support as fixtures};

        let home = crate::session::test_support::isolate_app_dir();
        let row = workerless_restart_row(home.path(), crate::session::Status::Error);
        let id = row.id.clone();
        let launcher = fixtures::succeeding_launcher();
        let state = fixtures::build_test_app_state_with_launcher(
            vec![row],
            Arc::new(move |config, id| {
                let ready = launcher(config, id.clone());
                Box::pin(async move {
                    RevertGate::wait(&format!("{}#new-queue", id.0)).await;
                    ready.await
                })
            }),
        );
        fixtures::seed_native_rows_for_test(&state).await;
        seed_restart_park(&state, &id);
        let (gate, launching) = RevertGate::arm(&format!("{id}#new-queue"));
        let restart = start_cli_restart(&state, &id);
        tokio::time::timeout(Duration::from_secs(5), launching)
            .await
            .unwrap()
            .unwrap();
        assert!(stored_turn_id(&id).is_some());
        assert_eq!(
            queue_during_restart(state, &id).await,
            axum::http::StatusCode::OK
        );
        let rows = fixtures::load_instances_from_disk_for_test("default");
        assert!(rows[0].pending_initial_turn.is_none());
        assert_eq!(rows[0].queued_prompts[0].id, "newer");
        gate.release();
        assert_restart_running(restart.await.unwrap()).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn rate_limit_auto_resume_holds_the_park_when_the_prompt_is_unreadable() {
        use crate::server::test_support as fixtures;

        let home = crate::session::test_support::isolate_app_dir();
        let row = workerless_restart_row(home.path(), crate::session::Status::Error);
        let id = row.id.clone();
        let db_path = home.path().join("unreadable-prompt.db");
        let store = Arc::new(crate::acp::event_store::EventStore::open(&db_path, 100).unwrap());
        let state = fixtures::build_test_app_state_impl_with_event_store(
            vec![row],
            Vec::new(),
            Vec::new(),
            None,
            Some(store.clone()),
            |_| {},
            std::convert::identity,
        );
        fixtures::seed_native_rows_for_test(&state).await;
        test_fixtures::enable_auto_resume(true);
        seed_restart_park(&state, &id);
        rusqlite::Connection::open(&db_path).unwrap().execute(
            "UPDATE acp_events SET event_json = '{}' WHERE session_id = ?1 AND discriminant = 'UserPromptSent'",
            [&id],
        ).unwrap();
        assert!(store.rate_limit_park(&id).is_some());
        let mut attempted = HashSet::from([id.clone()]);
        assert!(
            reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new())
                .await
                .is_empty()
        );
        assert!(attempted.contains(&id));
        assert!(!store
            .replay_from(&id, 0)
            .iter()
            .any(|(_, event)| matches!(event, crate::acp::Event::RateLimitAutoResumed { .. })));
    }

    async fn stop_restart_worker(state: &Arc<AppState>, id: &str) -> axum::http::StatusCode {
        use axum::{
            extract::{Path, Query, State},
            response::IntoResponse,
        };

        crate::server::api::shutdown_acp(
            State(state.clone()),
            Path(id.to_owned()),
            Query(Default::default()),
        )
        .await
        .into_response()
        .status()
    }

    fn stored_turn_id(id: &str) -> Option<String> {
        crate::server::test_support::load_instances_from_disk_for_test("default")
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
            .pending_initial_turn
            .map(|turn| turn.id)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_restart_cancelled_by_stop_discards_only_its_own_turn() {
        use crate::server::{acp_events::retry_test_gate::RevertGate, test_support as fixtures};
        use axum::http::StatusCode;

        let home = crate::session::test_support::isolate_app_dir();
        for existing in [false, true] {
            let mut row = workerless_restart_row(home.path(), crate::session::Status::Error);
            row.acp_mode_id = Some("plan".into());
            let id = row.id.clone();
            let keep = existing.then(|| {
                let mut turn = crate::session::PendingInitialTurn::for_test(INTERRUPTED);
                turn.synthesized = true;
                row.pending_initial_turn = Some(turn.clone());
                turn.id
            });
            let state = fixtures::build_test_app_state_with_launcher(
                vec![row],
                fixtures::succeeding_launcher(),
            );
            fixtures::seed_native_rows_for_test(&state).await;
            seed_restart_park(&state, &id);
            let (gate, installed) = RevertGate::arm(&format!("{id}#mode"));
            let restart = start_cli_restart(&state, &id);
            tokio::time::timeout(Duration::from_secs(5), installed)
                .await
                .unwrap()
                .unwrap();
            assert!(stored_turn_id(&id).is_some());
            assert_eq!(
                stop_restart_worker(&state, &id).await,
                StatusCode::NO_CONTENT
            );
            assert_eq!(
                stored_turn_id(&id),
                keep,
                "Stop commits cancellation before Restart can clean up"
            );
            gate.release();
            assert_eq!(restart.await.unwrap().status(), StatusCode::CONFLICT);
            assert_eq!(stored_turn_id(&id), keep);
            assert!(state.acp_supervisor.take_restart_budget_resets().is_empty());
        }
    }

    /// A late restart marker (#3103) re-arms and is consumed; without one an
    /// attempted id stays pinned, or the crash-loop budget would be void.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn attempted_id_rearms_only_on_a_late_restart_marker() {
        for (with_marker, held) in [(true, false), (false, false), (true, true), (false, true)] {
            let id = "s-late-marker";
            let (home, state, _project) = test_state(id);
            let mut _runtime = None;
            if held {
                _runtime = Some(
                    crate::server::test_support::sandbox_without_its_container(
                        &state,
                        home.path(),
                        id,
                    )
                    .await,
                );
                test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
            }
            let mut tick = Tick::default();
            tick.attempted.insert(id.to_string());
            if with_marker {
                crate::process::worker_registry::mark_restart_pending(id, 5);
            }
            tick.run(&state).await;

            assert!(crate::process::worker_registry::peek_restart_marker(id).is_none());
            // The bogus agent fails fast, so a spawn attempt records one startup error.
            let expected_events = usize::from(held) + usize::from(with_marker);
            assert_eq!(
                state.acp_event_store.replay_from(id, 0).len(),
                expected_events,
                "with_marker={with_marker} held={held}"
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
                tick.respawn_history.recent.get(id).map_or(0, Vec::len),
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

    /// A purge keeps the session's guards until the resume it cancels drops its lease.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_purge_cancels_a_resume_that_waits_for_its_guards() {
        use crate::daemon::{DeleteSessionBody, PurgeOutcome};
        use crate::server::api::sessions::purge_session_artifacts;

        let id = "s-purge-guards";
        let (_home, state, _project) = test_state(id);
        let app_dir = crate::session::get_app_dir().unwrap();
        crate::session::purge_owners::initialize(&app_dir).unwrap();
        crate::tmux::tool_retirement::initialize(&app_dir).unwrap();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let row = state.instances.read().await[0].clone();
        let _diag = crate::test_diag::on_panic("a purge that meets a waiting resume", || {
            format!("events: {:?}", state.acp_event_store.replay_from(id, 0))
        });
        let _guard = state.instance_lock(id).await.lock_owned().await;
        let tick = tokio::spawn({
            let state = Arc::clone(&state);
            async move { Tick::default().run(&state).await }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.acp_supervisor.worker_state(id).await != AcpWorkerState::Resuming {
            assert!(Instant::now() < deadline, "the resume was never admitted");
            tokio::task::yield_now().await;
        }

        let body = DeleteSessionBody::default();
        let outcome = purge_session_artifacts(&state, id, row, &body, None, None, None)
            .await
            .unwrap();

        let PurgeOutcome::Deleted { cleanup_errors, .. } = outcome else {
            panic!("the purge kept the session");
        };
        assert!(cleanup_errors.is_empty(), "{cleanup_errors:?}");
        tick.await.unwrap();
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
            !tick.respawn_history.recent.contains_key(id),
            "and charges no budget"
        );

        state.acp_event_store.test_set_unavailable(false);
        tick.run(&state).await;
        assert!(tick.attempted.contains(id), "the next pass resumes it");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_startup_failure_rearms_the_pinned_session_under_budget() {
        let id = "s-startup-failed";
        let (_home, state, _project) = test_state(id);
        let mut tick = Tick::default();
        tick.attempted.insert(id.to_string());
        tick.respawn_history
            .recent
            .insert(id.to_string(), vec![Instant::now()]);
        state.acp_supervisor.note_startup_failure(id);

        tick.run(&state).await;

        assert_eq!(state.acp_event_store.replay_from(id, 0).len(), 1);
        assert_eq!(
            tick.respawn_history.recent[id].len(),
            2,
            "counted, not wiped"
        );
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
            .recent
            .insert("s-cap".to_string(), vec![now, now]);
        for _ in 0..3 {
            tick.run(&state).await;
            assert!(!tick.attempted.contains("s-cap"));
            assert!(tick.capacity_deferred.contains("s-cap"));
            assert!(!tick.parked.contains("s-cap"));
        }
        assert_eq!(
            tick.respawn_history.recent.get("s-cap").map(Vec::len),
            Some(2)
        );
        assert_eq!(capacity_startup_errors(&state, "s-cap"), 1);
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
    async fn queue_drain_ignores_background_work_but_preserves_foreground_barriers() {
        use crate::acp::dispatch::PromptReceipt;
        use crate::acp::state::test_support::{chunk, prompt, stopped};
        use crate::acp::state::Event;
        use crate::acp::supervisor::{BroadcastSink, ChannelSink};
        use crate::server::session_service::PromptAdmission;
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
            ("late-status", vec![prompt("go")], "follow up", false),
        ] {
            let mut inst = Instance::new(name, "/tmp/aoe-queue-background");
            inst.id = name.into();
            inst.view = View::Structured;
            inst.agent_name = Some("claude".into());
            // The display stays busy after the foreground turn ends, or lags behind its start (#3618).
            inst.status = if name == "late-status" {
                Status::Idle
            } else {
                Status::Running
            };
            let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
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
                    while !matches!(
                        state.session_service.prompt_admission(name, "q").await,
                        Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
                    ) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("reconciler must deliver while background work runs");
                let _submission = state.session_service.prompt_submission(name).await;
                assert!(state
                    .session_service
                    .queued_prompts_snapshot(name)
                    .await
                    .is_empty());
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
                        status: None,
                        exit_code: None,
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

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_folder_the_daemon_cannot_open_is_named_in_the_startup_error() {
        use crate::server::acp_sandbox::test_support as docker;
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let id = "s-unreadable-config";
        let store = format!(".claude/sandbox-v2/{id}");
        let inside = format!("{store}/sessions");
        let mut failures = Vec::new();
        for (folder, parks) in [
            (&*inside, true),
            (&*store, false),
            (".claude/projects/blocked", false),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let (_runtime, _path) = docker::construction_runtime();
            let _hooks = docker::ConstructionHookCleanup(id.into());
            let project = tempfile::TempDir::new().unwrap();
            let project_path = project.path().to_string_lossy();
            let inst = test_fixtures::sandboxed_instance(home.path(), id, &project_path, true);
            let blocked =
                crate::session::test_support::block_config_folder(home.path(), &inst, folder);
            let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
            let path = blocked.0.to_str().unwrap();
            let cause = serde_json::json!({"kind": "sandbox_config_unreadable", "path": path});
            let newest = || {
                let (message, _, got) =
                    (state.acp_event_store.unassigned_startup_error(id)).unwrap_or_default();
                let got = serde_json::to_value(got).unwrap();
                let named = message.contains(path) && message.contains("Permission denied");
                (!(named && got == cause)).then(|| format!("{message:?} cause {got}"))
            };

            let mut tick = Tick::default();
            tick.run(&state).await;
            failures.extend(newest().map(|e| format!("{folder}: {e}")));
            if parks {
                for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW + 1 {
                    state.acp_supervisor.note_startup_failure(id);
                    tick.run(&state).await;
                }
                assert!(tick.parked.contains(id), "the respawn budget parks it");
                failures.extend(newest().map(|e| format!("after the park: {e}")));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_park_keeps_the_fix_of_a_retry_that_fails_meanwhile() {
        use crate::server::acp_events::retry_test_gate::RevertGate;
        let _home = crate::session::test_support::isolate_app_dir();
        let folder = StartupCause::SandboxConfigUnreadable {
            path: "/blocked".into(),
            repair: None,
        };
        for (id, cause) in [
            ("s-park-race", folder),
            ("s-park-auth", StartupCause::AuthRequired),
        ] {
            let project = tempfile::TempDir::new().unwrap();
            let inst = test_fixtures::structured_instance(id, &project.path().to_string_lossy());
            let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
            let mut tick = Tick::default();
            let spent = vec![Instant::now(); RECONCILER_MAX_RESPAWNS_IN_WINDOW];
            tick.respawn_history.recent.insert(id.into(), spent);

            let (gate, read) = RevertGate::arm(&format!("{id}#park"));
            tokio::join!(tick.run(&state), async {
                read.await.unwrap();
                (state.acp_supervisor).publish_launch_error(
                    id,
                    "blocked".into(),
                    Some(cause.clone()),
                    false,
                );
                gate.release();
            });

            assert!(tick.parked.contains(id));
            let newest = state.acp_event_store.unassigned_startup_error(id).unwrap();
            assert_eq!((newest.0.as_str(), newest.2), ("blocked", Some(cause)));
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
        assert_eq!(tick.respawn_history.recent.get(id).map(Vec::len), Some(1));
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

    /// The turn a plugin's scheduled message asks for, with an explicit revival.
    #[cfg(unix)]
    async fn plugin_message_turn(
        service: &Arc<crate::server::session_service::SessionService>,
        id: &str,
    ) -> Result<Option<u64>, crate::server::session_service::SendTurnError> {
        use crate::server::session_service::{SendTurnRequest, SessionCaller};
        let caller = SessionCaller::PluginMessage {
            plugin_id: "cron".to_string(),
        };
        service
            .send_turn(
                &caller,
                id,
                SendTurnRequest {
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
            .await
    }

    /// A plugin message to a stopped, login-less sandbox: refused for the login and
    /// kept in the queue, as the plugin API does.
    #[cfg(unix)]
    async fn plugin_message_kept_for_login(
        service: &Arc<crate::server::session_service::SessionService>,
        id: &str,
    ) {
        use crate::server::session_service::SendTurnError;
        let refused = plugin_message_turn(service, id).await;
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
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = crate::acp::supervisor::test_support::save_agent_record(id, "claude", true);
        state.acp_supervisor.test_publish_worker_attached(id);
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

    #[tokio::test]
    async fn graceful_shutdown_finishes_a_reserved_queue_handoff() {
        for scheduled in [false, true] {
            shutdown_finishes_handoff(scheduled).await;
        }
    }

    async fn shutdown_finishes_handoff(scheduled: bool) {
        use crate::acp::dispatch::PromptReceipt;
        use crate::server::session_service::PromptAdmission;
        use crate::session::{Instance, Status, Storage, View};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = "queue-handoff-shutdown";
        let queued = test_fixtures::queued_prompt();
        let prompt_id = queued.id.clone();
        let mut row = Instance::new("queue", "/tmp/aoe-queue-handoff-shutdown");
        row.id = id.into();
        row.view = View::Structured;
        row.status = Status::Idle;
        if scheduled {
            row.scheduled_prompts.push(crate::session::ScheduledPrompt {
                id: prompt_id.clone(),
                text: queued.text,
                due_at: Some(crate::time::Timestamp::now()),
                delivery_started: false,
                delivery_attempt: None,
            });
        } else {
            row.queued_prompts.push(queued);
        }
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let commands = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let _live = crate::acp::supervisor::test_support::save_agent_record(id, "claude", true);
        state.acp_supervisor.test_publish_worker_attached(id);

        let published = Arc::new(tokio::sync::Barrier::new(2));
        state
            .acp_supervisor
            .test_gate_prompt_publish(published.clone());
        if scheduled {
            drain_scheduled_prompts(&state).await;
        } else {
            drain_queued_prompts(&state).await;
        }
        tokio::time::timeout(Duration::from_secs(5), published.wait())
            .await
            .unwrap();
        if scheduled {
            assert!(state.session_service.scheduled_prompts(id).await.unwrap()[0].delivery_started);
        } else {
            assert!(matches!(
                state.session_service.prompt_admission(id, &prompt_id).await,
                Some(PromptAdmission::Recorded(PromptReceipt::DeliveryUnknown))
            ));
        }

        state.shutdown.cancel();
        let mut shutdown = Box::pin(state.runtime.work.drain());
        assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
        tokio::time::timeout(Duration::from_secs(5), published.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .unwrap();

        state.acp_supervisor.test_flush_worker_commands(id).await;
        assert_eq!(*commands.lock().unwrap(), ["prompt"]);
        if !scheduled {
            assert!(matches!(
                state.session_service.prompt_admission(id, &prompt_id).await,
                Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
            ));
        }
        let stored = Storage::new_unwatched("default").unwrap().load().unwrap();
        assert!(stored[0].queued_prompts.is_empty());
        assert!(stored[0].scheduled_prompts.is_empty());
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
    /// A session whose newest startup error is `ContainerMissing` keeps waiting
    /// instead, with its queue intact and no respawn budget charged (#6971).
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pinned_idle_session_with_a_queue_is_resumed() {
        use crate::session::Status;
        use test_fixtures::Logged::{Assigned, ContainerGone, OtherStartupError};

        let cases = [
            ("idle with a queue", Status::Idle, &[][..], false, 1),
            ("error with a queue", Status::Error, &[][..], false, 1),
            (
                "deliberately stopped with a queue",
                Status::Stopped,
                &[][..],
                false,
                0,
            ),
            (
                "idle with a queue, container gone",
                Status::Idle,
                &[ContainerGone][..],
                false,
                0,
            ),
            (
                "error with a queue, container gone",
                Status::Error,
                &[ContainerGone][..],
                false,
                0,
            ),
            (
                "container gone, startup failure noted",
                Status::Idle,
                &[ContainerGone][..],
                true,
                0,
            ),
            (
                "container gone, then the session was assigned",
                Status::Idle,
                &[ContainerGone, Assigned][..],
                false,
                1,
            ),
            (
                "container gone, then another startup error",
                Status::Idle,
                &[ContainerGone, OtherStartupError][..],
                false,
                1,
            ),
        ];
        let mut failures = Vec::new();
        for (name, status, logged, noted_failure, expected_attempts) in cases {
            let id = "sess-pinned";
            let (home, state, _project) = test_fixtures::test_state(id);
            {
                let mut instances = state.instances.write().await;
                instances[0].status = status;
                instances[0]
                    .queued_prompts
                    .push(test_fixtures::queued_prompt());
            }
            let mut _runtime = None;
            if !logged.is_empty() {
                _runtime = Some(
                    crate::server::test_support::sandbox_without_its_container(
                        &state,
                        home.path(),
                        id,
                    )
                    .await,
                );
            }
            test_fixtures::log_events(&state, id, logged);
            let before = test_fixtures::startup_errors(&state, id);

            let mut tick = test_fixtures::Tick::default();
            tick.attempted.insert(id.to_string());
            if noted_failure {
                state.acp_supervisor.note_startup_failure(id);
            }
            tick.run(&state).await;

            let attempts = test_fixtures::startup_errors(&state, id) - before;
            let charged = tick.respawn_history.recent.get(id).map_or(0, Vec::len);
            let queued = state.instances.read().await[0].queued_prompts.len();
            if (attempts, charged, queued, tick.parked.contains(id))
                != (expected_attempts, expected_attempts, 1, false)
            {
                failures.push(format!(
                    "{name}: attempts={attempts} charged={charged} queued={queued} parked={}",
                    tick.parked.contains(id)
                ));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pinned_session_with_a_due_schedule_retries_only_when_not_stopped() {
        use crate::session::{ScheduledPrompt, Status};
        for (status, expected_attempts) in [(Status::Idle, 1), (Status::Stopped, 0)] {
            let id = "sess-pinned-scheduled";
            let (_home, state, _project) = test_fixtures::test_state(id);
            {
                let mut rows = state.instances.write().await;
                rows[0].status = status;
                rows[0].scheduled_prompts.push(ScheduledPrompt {
                    id: "follow-up".into(),
                    text: "Follow up".into(),
                    due_at: Some(crate::time::Timestamp::now()),
                    delivery_started: false,
                    delivery_attempt: None,
                });
            }
            assert!(!crate::process::worker_registry::stop_requested(id));
            let mut tick = test_fixtures::Tick::default();
            tick.attempted.insert(id.to_string());
            tick.run(&state).await;
            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                expected_attempts,
                "{status:?}"
            );
            assert_eq!(state.instances.read().await[0].scheduled_prompts.len(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_start_rearms_a_stopped_session_without_a_queue() {
        use crate::session::Status;
        use axum::{
            extract::{Path, State},
            response::IntoResponse,
        };

        for held in [false, true] {
            let id = "sess-explicit-start";
            let (home, state, _project) = test_fixtures::test_state(id);
            let mut _runtime = None;
            if held {
                _runtime = Some(
                    crate::server::test_support::sandbox_without_its_container(
                        &state,
                        home.path(),
                        id,
                    )
                    .await,
                );
                test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
            }
            let before = test_fixtures::startup_errors(&state, id);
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
            assert_eq!(test_fixtures::startup_errors(&state, id), before, "{held}");

            let response = crate::server::api::sessions::start_session(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                None,
                Ok(None),
            )
            .await
            .into_response();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            tick.run(&state).await;
            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                before + 1,
                "explicit start must retry the fake agent without a queued prompt, held={held}"
            );
            tick.run(&state).await;
            assert_eq!(
                test_fixtures::startup_errors(&state, id),
                before + 1,
                "one explicit start must not create a retry loop, held={held}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_sandboxed_session_waiting_on_a_missing_container_is_left_alone() {
        use crate::server::session_service::SendTurnError;
        use crate::session::test_support::EnvGuard;

        let home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::TempDir::new().unwrap();
        let mut failures = Vec::new();

        type Install = fn(&std::path::Path) -> (EnvGuard, std::path::PathBuf);
        let runtimes: [(&str, Install); 3] = [
            (
                "hanging runtime",
                crate::session::test_support::hanging_inspect_container_runtime,
            ),
            (
                "failing runtime",
                crate::session::test_support::failing_container_runtime,
            ),
            (
                "missing container",
                crate::session::test_support::missing_container_runtime,
            ),
        ];
        for (runtime_name, install_runtime) in runtimes {
            let (_runtime, calls) = install_runtime(home.path());
            let logged = || std::fs::read_to_string(&calls).unwrap_or_default();

            let reconciler_rows = [
                ("queued, pinned", true, true, false),
                ("queued, pinned, startup failure noted", true, true, true),
                ("queued, after a restart", true, false, false),
                ("nothing queued, after a restart", false, false, false),
            ];
            for (name, queued, pinned, noted_failure) in reconciler_rows {
                let id = "s-gone-reconciler";
                let mut inst = test_fixtures::sandboxed_instance(
                    home.path(),
                    id,
                    &project.path().to_string_lossy(),
                    true,
                );
                inst.status = crate::session::Status::Idle;
                if queued {
                    inst.queued_prompts.push(test_fixtures::queued_prompt());
                }
                let state =
                    crate::server::test_support::build_native_test_app_state(vec![inst]).await;
                test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
                let calls_before = logged();

                let mut tick = Tick::default();
                if pinned {
                    tick.attempted.insert(id.to_string());
                }
                for _ in 0..3 {
                    if noted_failure {
                        state.acp_supervisor.note_startup_failure(id);
                    }
                    tick.run(&state).await;
                }

                let observed = (
                    test_fixtures::calls_beyond_inspection(&calls, &calls_before),
                    startup_errors(&state, id),
                    state.instances.read().await[0].queued_prompts.len(),
                    tick.respawn_history.recent.get(id).map_or(0, Vec::len),
                    tick.parked.contains(id),
                );
                if observed != (Vec::new(), 1, usize::from(queued), 0, false) {
                    failures.push(format!(
                        "{runtime_name}, {name}: (calls beyond inspection, startup errors, queued, charged, parked) = {observed:?}"
                    ));
                }
            }

            for login_in_place in [false, true] {
                let id = "s-gone-plugin";
                let inst = test_fixtures::sandboxed_instance(
                    home.path(),
                    id,
                    &project.path().to_string_lossy(),
                    login_in_place,
                );
                let state =
                    crate::server::test_support::build_native_test_app_state(vec![inst]).await;
                test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
                let calls_before = logged();

                let refused = plugin_message_turn(&state.session_service, id).await;

                let observed = (
                    matches!(refused, Err(SendTurnError::ContainerMissing)),
                    test_fixtures::calls_beyond_inspection(&calls, &calls_before),
                    test_fixtures::newest_startup_cause(&state, id),
                );
                if observed
                    != (
                        true,
                        Vec::new(),
                        Some(crate::acp::state::StartupCause::ContainerMissing),
                    )
                {
                    failures.push(format!(
                        "{runtime_name}, plugin message, login_in_place={login_in_place}: (refused, calls beyond inspection, newest cause) = {observed:?}"
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_session_whose_container_exists_again_is_started() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::existing_container_runtime(home.path(), "claude", true);
        crate::session::config::update_config(|config| config.acp.rate_limit_auto_resume = true)
            .unwrap();
        let project = tempfile::TempDir::new().unwrap();
        // (name, queued, pinned, rate limited after the removal, removal logged)
        let rows = [
            ("queued, pinned", true, true, false, true),
            ("queued, after a restart", true, false, false, true),
            ("rate limited after the removal", false, true, true, true),
            (
                "rate limited, container never missing",
                false,
                true,
                true,
                false,
            ),
        ];
        let mut failures = Vec::new();
        for (name, queued, pinned, rate_limited, removal_logged) in rows {
            let id = "s-gone-then-back";
            let mut inst = test_fixtures::sandboxed_instance(
                home.path(),
                id,
                &project.path().to_string_lossy(),
                true,
            );
            inst.status = crate::session::Status::Idle;
            if queued {
                inst.queued_prompts.push(test_fixtures::queued_prompt());
            }
            let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
            if rate_limited {
                test_fixtures::log_rate_limit_park(&state, id, removal_logged);
            } else {
                test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
            }

            let mut tick = Tick::default();
            if pinned {
                tick.attempted.insert(id.to_string());
            }
            tick.run_with_rate_limit_pass_due(&state).await;

            let charged = tick.respawn_history.recent.get(id).map_or(0, Vec::len);
            if charged != 1 {
                failures.push(format!("{name}: charged {charged} start attempts, want 1"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn waiting_sessions_are_checked_at_the_same_time() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::meeting_inspect_container_runtime(home.path());
        let project = tempfile::TempDir::new().unwrap();
        let ids = ["s-gone-first", "s-gone-second"];
        let instances = ids
            .map(|id| {
                let mut inst = test_fixtures::sandboxed_instance(
                    home.path(),
                    id,
                    &project.path().to_string_lossy(),
                    true,
                );
                inst.status = crate::session::Status::Idle;
                inst.queued_prompts.push(test_fixtures::queued_prompt());
                inst
            })
            .to_vec();
        let state = crate::server::test_support::build_native_test_app_state(instances).await;
        let mut tick = Tick::default();
        for id in ids {
            test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
            tick.attempted.insert(id.to_string());
        }

        let files = |prefix: &str| {
            std::fs::read_dir(home.path())
                .unwrap()
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            tick.run(&state).await;
            if files("met.").len() == 2 {
                break;
            }
            assert!(Instant::now() < deadline, "each check ran alone");
            for file in files("met.").into_iter().chain(files("probe.")) {
                std::fs::remove_file(file).unwrap();
            }
        }
        assert!(
            tick.respawn_history.recent.is_empty(),
            "and both still wait"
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
            assert!(tick
                .respawn_history
                .recent
                .get(id)
                .is_none_or(Vec::is_empty));

            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
            for _ in 0..=2 * RECONCILER_MAX_RESPAWNS_IN_WINDOW {
                tick.run(&state).await;
            }

            assert!(
                tick.respawn_history
                    .recent
                    .get(id)
                    .is_none_or(Vec::is_empty),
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
                tick.respawn_history
                    .recent
                    .get(id)
                    .is_none_or(Vec::is_empty),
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
                tick.respawn_history.recent.get(id).map_or(0, Vec::len),
                1,
                "{status:?}: the explicit start is a real attempt"
            );
            assert_eq!(test_fixtures::startup_errors(&state, id), 3, "{status:?}");
            assert!(!tick.stop_notified.contains(id));
            tick.run(&state).await;
            assert_eq!(tick.respawn_history.recent.get(id).map_or(0, Vec::len), 2);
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
