//! Structured view worker reconciler: each 2s tick brings on-disk session state and the supervisor's worker pool into agreement.

mod idle;
pub(crate) use idle::holds_worker;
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
use crate::acp::event_store::ControlKnowledge::{Indeterminate, Known};
use crate::acp::event_store::{ControlKnowledge, EventStore};
use crate::acp::state::StartupCause;
use crate::daemon::AcpWorkerState;
use crate::session::Instance;

#[cfg(test)]
pub(crate) use rate_limit::install_rate_limit_continuation;
pub(crate) use rate_limit::{
    discard_restart_continuation, prepare_restart_continuation, release_legacy_quota,
};
#[cfg(test)]
pub(crate) use rate_limit::{failover_in_flight, reap_rate_limit_resumes};
pub(crate) use rate_limit::{
    failover_target, first_free_account_blocking, launch_account, note_failed_swap, pool_exhausted,
    preferred_account, FailoverSettings,
};
pub(crate) use rate_limit::{
    install_prepared_continuation, resolve_continuation, ContinuationOutcome, PreparedContinuation,
};
pub(crate) use rate_limit::{
    resume_rate_limited, QuotaDelivery, QuotaResume, MAX_SCHEDULED_WAKE_FAILURES,
};
pub(crate) use resume::ensure_rate_limit_worker;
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

/// Publishes the park notice, unless the newest startup error names a folder to fix or a missing
/// sign-in: the notice would replace the only banner that says how. The seq check covers the
/// auto-spawn after a create, whose error is published without the instance lock.
async fn publish_park_notice(state: &Arc<AppState>, id: &str, message: String) {
    let supervisor = &state.acp_supervisor;
    let notice = crate::acp::Event::AgentStartupError {
        message,
        cause: None,
        scheduled_wake: false,
        native_subject: None,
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
pub struct ResumeDeferral {
    entry: DeferredResume,
}

/// Total interrupted attachments allowed for the same retained runner and session route.
const RETAINED_ATTACH_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone)]
enum DeferredResume {
    Capacity,
    InterruptedAttach {
        scope: crate::acp::state::NativeObservationScope,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
        attempts: u8,
    },
    Unavailable {
        scope: crate::acp::state::NativeObservationScope,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
        originating_epoch: Option<u64>,
        slot_epoch: u64,
        registry_observed: bool,
        reported: bool,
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
    NeedsConversationChoice,
    /// The borrowed attach was interrupted without evidence of a protocol or identity mismatch.
    AttachInterrupted {
        scope: Option<crate::acp::state::NativeObservationScope>,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
    },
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
        registry_observed: bool,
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
async fn defer_control_refusal(
    state: &Arc<AppState>,
    id: &str,
    scope: crate::acp::state::NativeObservationScope,
    refusal: crate::process::worker_registry::ControlAdmissionRefusal,
    originating_epoch: Option<u64>,
    registry_observed: bool,
    deferred: &mut HashMap<String, ResumeDeferral>,
) {
    let (reported, slot_epoch) = match deferred.get(id).map(|entry| &entry.entry) {
        Some(DeferredResume::Unavailable {
            scope: previous,
            refusal: previous_refusal,
            originating_epoch: previous_epoch,
            slot_epoch,
            registry_observed: previous_registry_observed,
            reported,
        }) if previous.context == scope.context
            && *previous_refusal == refusal
            && *previous_epoch == originating_epoch
            && *previous_registry_observed == registry_observed =>
        {
            (Some(*reported), *slot_epoch)
        }
        _ => (None, state.acp_supervisor.refusal_slot_epoch(id)),
    };
    if reported == Some(true) {
        return;
    }
    #[cfg(test)]
    crate::acp::startup_claim::retry_test_gate::RevertGate::wait(&format!("{id}#control-refusal"))
        .await;
    let persisted = state
        .acp_supervisor
        .try_publish_control_refusal(
            id,
            &scope,
            refusal,
            originating_epoch,
            slot_epoch,
            registry_observed,
        )
        .await;
    if matches!(persisted, Ok(false)) {
        if reported == Some(false) {
            deferred.remove(id);
        }
        return;
    }
    deferred.insert(
        id.to_owned(),
        ResumeDeferral {
            entry: DeferredResume::Unavailable {
                scope,
                refusal,
                originating_epoch,
                slot_epoch,
                registry_observed,
                reported: matches!(persisted, Ok(true)),
            },
        },
    );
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
pub(super) fn is_resumable(i: &Instance) -> bool {
    is_untriaged_structured(i) && !i.is_idle_dormant() && i.launch_is_finalized()
}

/// Scoped `(user-prompt turn, agent-initiated turn)` knowledge in the log.
/// Only the first goes to attach: cached prompt completion cannot close an agent turn.
fn open_turn_kinds(store: &EventStore, id: &str) -> anyhow::Result<ControlKnowledge<(bool, bool)>> {
    match (
        store.has_in_flight_turn(id)?,
        store.has_open_agent_turn(id)?,
    ) {
        (Known(prompt), Known(agent)) => Ok(Known((prompt, agent))),
        _ => Ok(Indeterminate),
    }
}

/// A control probe follows the writer barrier and this session's pending SDK
/// item, including an item waiting for native publication authority.
pub(crate) async fn query_flushed<T: Send + 'static>(
    supervisor: &Arc<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
    store: &Arc<EventStore>,
    id: &str,
    what: &str,
    f: impl FnOnce(&EventStore, &str) -> T + Send + 'static,
) -> Option<T> {
    if let Err(error) = supervisor.flush_session_events(id).await {
        tracing::warn!(target: "acp.supervisor", session = %id, %what, %error, "event writer barrier failed");
        return None;
    }
    query_store(store, id, what, f).await
}

/// A pending SDK item may be between writer attempts. Keep the writer barrier,
/// but leave that Session to the next tick rather than waiting on its authority.
pub(super) async fn try_query_flushed<T: Send + 'static>(
    state: &AppState,
    id: &str,
    what: &str,
    f: impl FnOnce(&EventStore, &str) -> T + Send + 'static,
) -> Option<T> {
    let supervisor = &state.acp_supervisor;
    #[cfg(test)]
    crate::acp::startup_claim::retry_test_gate::RevertGate::wait(&format!("{id}#{what}")).await;
    if supervisor.session_publication_pending(id) {
        return None;
    }
    let writer = Arc::clone(supervisor);
    let value = query_store(&state.acp_event_store, id, what, move |store, id| {
        writer.flush_events();
        if writer.session_publication_pending(id) {
            return None;
        }
        Some(f(store, id))
    })
    .await
    .flatten();
    if supervisor.session_publication_pending(id) {
        return None;
    }
    value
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

async fn query_control<T: Send + 'static>(
    store: &Arc<EventStore>,
    id: &str,
    what: &str,
    query: impl FnOnce(&EventStore, &str) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, crate::acp::supervisor::SupervisorError> {
    use crate::acp::supervisor::SupervisorError;
    match query_store(store, id, what, query).await {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => {
            tracing::warn!(target: "acp.supervisor", session = %id, %error, "{what} query refused");
            Err(SupervisorError::NativeStoreUnavailable)
        }
        None => Err(SupervisorError::NativeStoreUnavailable),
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

pub(super) async fn recover_unissued_switches(state: &Arc<AppState>) {
    use crate::server::acp_sandbox::LaunchExclusion;
    use crate::server::session_store::NativeSessionStore;
    use crate::session::SessionStore;

    let candidates: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter_map(|row| row.unissued_acp_switch().map(|_| row.clone()))
        .collect();
    for row in candidates {
        let Some(_switch) = state.acp_supervisor.try_begin_switch_recovery(&row.id) else {
            // The request may still be running after its HTTP client disconnects.
            continue;
        };
        let Some(exclusion) = LaunchExclusion::try_acquire(state.clone(), &row.id).await else {
            continue;
        };
        let Ok((store, _exclusion)) =
            NativeSessionStore::open_for_launch(state.clone(), &row, exclusion).await
        else {
            continue;
        };
        let id = row.id.clone();
        let recovered = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let Some(_lifecycle) = store
                .storage()
                .try_acquire_instance_lifecycle_lock(&row.id)?
            else {
                return Ok(false);
            };
            let expected = row.unissued_acp_switch().expect("selected switch");
            let mut restored = false;
            store.commit_unissued_selection(&mut |rows, _| {
                if let Some(current) = rows.iter_mut().find(|current| current.id == row.id) {
                    restored = current.restore_unissued_acp_switch(store.storage(), expected)?;
                }
                Ok(())
            })?;
            Ok(restored)
        })
        .await;
        match recovered {
            Ok(Ok(true)) => state.acp_supervisor.request_respawn(&id),
            Ok(Ok(false)) => {}
            Ok(Err(error)) => {
                tracing::warn!(session = %id, %error, "ACP switch rollback failed")
            }
            Err(error) => {
                tracing::warn!(session = %id, %error, "ACP switch rollback task failed")
            }
        }
    }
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
        forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
        restart_requested.insert(id);
    }
    crate::server::acp_events::commit_background_bindings(state).await;
    recover_unissued_switches(state).await;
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
        restart_requested.insert(id);
    }
    for id in supervisor.take_explicit_retries() {
        if supervisor.worker_state(&id).await == AcpWorkerState::Stopping {
            supervisor.note_explicit_retry(&id);
            continue;
        }
        attempted.remove(&id);
        restart_requested.insert(id);
    }
    for id in supervisor.take_restart_budget_resets() {
        parked.remove(&id);
        respawn_history.remove(&id);
        resume_deferred.remove(&id);
    }
    for id in supervisor.take_startup_requeues() {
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
    let released_from_park = if due(
        &mut cadence.rate_limit,
        rate_limit::RATE_LIMIT_RESUME_INTERVAL,
    ) {
        rate_limit::clear_served_accounts(state).await;
        rate_limit::reap_rate_limit_resumes(state, attempted, parked).await
    } else {
        HashMap::new()
    };

    // Triaged sessions are excluded so an archive/snooze teardown is not undone (#1581).
    let now = crate::time::Timestamp::now();
    let (targets, with_queued_prompts, pending_not_stopped): (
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
                    i.status != crate::session::Status::Stopped
                        && (!i.queued_prompts.is_empty()
                            || crate::server::session_service::has_due_prompt(i, now))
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
    state.session_service.retry_prompt_outcomes().await;
    drain_pending_initial_turns(state).await;
    drain_queued_prompts(state).await;
    drain_scheduled_prompts(state).await;

    let login = &state.session_service.sandbox_login;
    for id in release_logged_in(state, login.held_ids()).await {
        if with_queued_prompts.contains(&id)
            && !crate::process::worker_registry::stop_requested(&id)
        {
            match query_control(
                &state.acp_event_store,
                &id,
                "login queue release",
                |store, id| store.rate_limit_park(id),
            )
            .await
            {
                Ok(Known(Some(park))) => {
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
                Ok(Known(None)) => {}
                Ok(Indeterminate) | Err(_) => continue,
            }
        }
        release_sandbox_login(state, &id);
        forget_session_budget(&id, attempted, parked, respawn_history, resume_deferred);
    }

    // Asked together: each answer can take as long as the runtime is given.
    let mut missing_container: HashMap<String, bool> = HashMap::new();
    let mut asking = futures_util::stream::iter(
        targets
            .iter()
            .map(|target| target.id.clone())
            .filter(|id| {
                released_from_park.get(id) != Some(&rate_limit::ParkRelease::QuotaTask)
                    && (!attempted.contains(id) || pending_not_stopped.contains(id))
                    && !stop_notified.contains(id)
                    && !parked.contains(id)
                    && !login.is_held(id)
            })
            .collect::<Vec<_>>(),
    )
    .map(|id| async move {
        let waits = match supervisor.worker_state(&id).await {
            AcpWorkerState::Absent => {
                state
                    .session_service
                    .try_waits_on_missing_container(&id)
                    .await
            }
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
        // The quota task owns this attempt. A concurrent registry probe can
        // make its nonblocking native admission check refuse the release.
        if released_from_park.get(&id) == Some(&rate_limit::ParkRelease::QuotaTask) {
            continue;
        }
        if let Some(DeferredResume::Unavailable {
            scope,
            refusal,
            originating_epoch,
            registry_observed,
            reported: false,
            ..
        }) = resume_deferred.get(&id).map(|entry| &entry.entry)
        {
            defer_control_refusal(
                state,
                &id,
                scope.clone(),
                *refusal,
                *originating_epoch,
                *registry_observed,
                resume_deferred,
            )
            .await;
            continue;
        }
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
            && pending_not_stopped.contains(&id)
            && supervisor.worker_state(&id).await == AcpWorkerState::Absent;
        let worker_state = supervisor.worker_state(&id).await;
        let previous = resume_deferred
            .get(&id)
            .and_then(|entry| match &entry.entry {
                DeferredResume::Unavailable {
                    scope,
                    refusal,
                    originating_epoch,
                    registry_observed,
                    ..
                } => Some((
                    scope.clone(),
                    *refusal,
                    *originating_epoch,
                    *registry_observed,
                )),
                DeferredResume::InterruptedAttach {
                    scope,
                    refusal,
                    attempts,
                } if *attempts >= RETAINED_ATTACH_ATTEMPTS => {
                    Some((scope.clone(), *refusal, None, false))
                }
                DeferredResume::Capacity | DeferredResume::InterruptedAttach { .. } => None,
            });
        if worker_state == AcpWorkerState::Absent
            || (worker_state == AcpWorkerState::Resuming && previous.is_some())
        {
            match target
                .try_freeze_native_scope(previous.as_ref().map(|(scope, _, _, _)| scope.clone()))
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    // Neither replace a retained deferral nor consume an explicit retry.
                    if restart_requested.contains(&id) {
                        supervisor.note_explicit_retry(&id);
                    }
                    continue;
                }
                Err(error) => {
                    tracing::debug!(target: "acp.supervisor", session = %id, %error,
                        "native scope changed before resume admission");
                    continue;
                }
            }
            let scope = target
                .native_scope
                .as_ref()
                .expect("frozen native scope")
                .clone();
            let previous = previous.filter(|(old, _, _, _)| old.context == scope.context);
            let probe_id = id.clone();
            let refusal = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let registry = crate::process::worker_registry::try_registry_lock(&probe_id)?
                    .ok_or(crate::process::worker_registry::RegistryBusy)?;
                if let Some((_, refusal, epoch, false)) = previous {
                    if registry.refusal_still_applies(&refusal) {
                        return Ok(Some((refusal, epoch, false)));
                    }
                }
                Ok(registry
                    .control_admission()
                    .err()
                    .map(|refusal| (refusal, None, true)))
            })
            .await;
            match refusal {
                Ok(Ok(Some(_))) if crate::process::worker_registry::stop_requested(&id) => {}
                Ok(Ok(Some((refusal, _, _))))
                    if worker_state == AcpWorkerState::Absent
                        && target.stored_acp_session_id.is_some()
                        && resume::may_replace_v5(&refusal) =>
                {
                    // Let the normal resume path attest and try replacement before publishing refusal.
                }
                Ok(Ok(Some((refusal, epoch, registry_observed)))) => {
                    defer_control_refusal(
                        state,
                        &id,
                        scope,
                        refusal,
                        epoch,
                        registry_observed,
                        resume_deferred,
                    )
                    .await;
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
        match query_control(
            &state.acp_event_store,
            &id,
            "rate-limit hold",
            |store, id| store.rate_limit_park(id),
        )
        .await
        {
            Ok(Known(Some(park))) => {
                if released_from_park.get(&id)
                    == Some(&rate_limit::ParkRelease::Scheduled(park.seq))
                {
                    target.scheduled_wake = true;
                } else {
                    if park.cap_reached
                        && with_queued_prompts.contains(&id)
                        && !login.is_held(&id)
                        && !parked.contains(&id)
                        && missing_container.get(&id) == Some(&false)
                    {
                        if !state
                            .session_service
                            .native_unblocked_for_maintenance(&id)
                            .await
                        {
                            continue;
                        }
                        rate_limit::schedule_capped_queue(state, &id, park.seq).await;
                    }
                    attempted.insert(id.clone());
                    continue;
                }
            }
            Ok(Known(None)) => {}
            Ok(Indeterminate) => target.historical_control_known = false,
            Err(_) => continue,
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
                restart_requested.insert(id.clone());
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
        // Only absent workers have a container probe. A late restart explicitly permits creation.
        if !restart_requested.contains(&id) {
            let Some(&waiting) = missing_container.get(&id) else {
                continue;
            };
            if waiting {
                attempted.insert(id);
                continue;
            }
        }
        match try_query_flushed(state, &id, "open turn", open_turn_kinds).await {
            Some(Ok(Known((prompt, _)))) => target.in_flight_turn = prompt,
            Some(Ok(Indeterminate)) => target.historical_control_known = false,
            Some(Err(error)) => {
                tracing::warn!(target: "acp.supervisor", session = %id, %error, "open turn query refused");
                continue;
            }
            None => {
                if restart_requested.contains(&id) {
                    supervisor.note_explicit_retry(&id);
                }
                continue;
            }
        }
        match try_query_flushed(state, &id, "live work", |store, id| {
            store.holds_live_work(id)
        })
        .await
        {
            Some(Ok(Known(_))) => {}
            Some(Ok(Indeterminate)) => target.historical_control_known = false,
            Some(Err(error)) => {
                tracing::warn!(target: "acp.supervisor", session = %id, %error, "live work query refused");
                continue;
            }
            None => {
                if restart_requested.contains(&id) {
                    supervisor.note_explicit_retry(&id);
                }
                continue;
            }
        }
        let charge_budget = target.historical_control_known;
        if charge_budget && record_and_check_respawn_budget(respawn_history, &id, Instant::now()) {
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
        tasks.push((target, charge_budget));
    }
    if tasks.is_empty() {
        return;
    }

    let resume_limit = MAX_CONCURRENT_RESUMES
        .min(state.acp_supervisor.max_concurrent_workers())
        .max(1);
    let semaphore = Arc::new(Semaphore::new(resume_limit as usize));
    let mut set = JoinSet::new();
    #[cfg(test)]
    let gate = { RESUME_DISPATCH_GATE.lock().unwrap().take() };
    #[cfg(test)]
    if let Some((entered, release)) = gate {
        _ = entered.send(());
        _ = release.await;
    }
    for (target, charged) in tasks {
        let state = Arc::clone(state);
        let sem = Arc::clone(&semaphore);
        set.spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return (target.id, charged, ResumeOutcome::SpawnFinished);
            };
            let id = target.id.clone();
            (id, charged, resume_one(state, target).await)
        });
    }

    while let Some(result) = set.join_next().await {
        let (id, charged, outcome) = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(target: "acp.supervisor", "resume task panicked: {error}");
                continue;
            }
        };
        if charged
            && matches!(
                &outcome,
                ResumeOutcome::RegistryBusy
                    | ResumeOutcome::AdmissionDeferred
                    | ResumeOutcome::NeedsConversationChoice
                    | ResumeOutcome::AttachInterrupted { .. }
                    | ResumeOutcome::CapacityDeferred { .. }
                    | ResumeOutcome::Unavailable { .. }
            )
        {
            refund_respawn_attempt(respawn_history, &id);
        }
        match outcome {
            ResumeOutcome::RegistryBusy | ResumeOutcome::NeedsConversationChoice => {
                attempted.remove(&id);
            }
            ResumeOutcome::Retry => {
                if !parked.contains(&id) {
                    attempted.remove(&id);
                    if restart_requested.contains(&id) {
                        supervisor.note_explicit_retry(&id);
                    }
                }
            }
            ResumeOutcome::AdmissionDeferred => {
                attempted.remove(&id);
                if restart_requested.contains(&id) {
                    supervisor.note_explicit_retry(&id);
                }
            }
            ResumeOutcome::CapacityDeferred {
                message,
                source_profile,
                lifecycle_generation,
            } => {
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
            ResumeOutcome::AttachInterrupted { scope, refusal } => {
                attempted.remove(&id);
                if let Some(scope) = scope {
                    let attempts = match resume_deferred.get(&id).map(|previous| &previous.entry) {
                        Some(DeferredResume::InterruptedAttach {
                            scope: previous_scope,
                            refusal: previous_refusal,
                            attempts,
                        }) if previous_scope.context == scope.context
                            && *previous_refusal == refusal =>
                        {
                            attempts.saturating_add(1)
                        }
                        _ => 1,
                    };
                    let report = attempts >= RETAINED_ATTACH_ATTEMPTS;
                    resume_deferred.insert(
                        id.clone(),
                        ResumeDeferral {
                            entry: DeferredResume::InterruptedAttach {
                                scope: scope.clone(),
                                refusal,
                                attempts,
                            },
                        },
                    );
                    if report {
                        defer_control_refusal(
                            state,
                            &id,
                            scope,
                            refusal,
                            None,
                            false,
                            resume_deferred,
                        )
                        .await;
                    }
                }
            }
            ResumeOutcome::Unavailable {
                scope,
                refusal,
                originating_epoch,
                registry_observed,
            } => {
                attempted.remove(&id);
                if let Some(scope) = scope {
                    defer_control_refusal(
                        state,
                        &id,
                        scope,
                        refusal,
                        originating_epoch,
                        registry_observed,
                        resume_deferred,
                    )
                    .await;
                }
            }
            ResumeOutcome::Attached | ResumeOutcome::SpawnFinished => {
                resume_deferred.remove(&id);
            }
        }
    }
}

fn release_sandbox_login(state: &Arc<AppState>, id: &str) {
    state.session_service.sandbox_login.release(id);
    let seq = crate::time::Timestamp::now().as_millis();
    let (push_state, held_id) = (Arc::clone(state), id.to_owned());
    state
        .runtime
        .work
        .spawn("server.push_clear_login", async move {
            crate::server::push::clear_sandbox_login_push(&push_state, &held_id, seq).await;
        });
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
        if !service
            .try_fold_maintenance_control_state(&id)
            .await
            .is_some_and(|control| control.accepts_queue_drain())
        {
            continue;
        }
        if has_live_worker(state, &id).await {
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
        let Some(control) = service.try_fold_maintenance_control_state(&id).await else {
            continue;
        };
        match state.acp_supervisor.worker_state(&id).await {
            AcpWorkerState::Running if control.accepts_queue_drain() => {}
            AcpWorkerState::Absent if dormant && control.accepts_dormant_queue_wake() => {}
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
    use crate::acp::Event;

    #[derive(Clone, Copy)]
    enum ConstructorOutcome {
        Resume,
        Refused,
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
        let stop_deferred = !matches!(
            outcome,
            ConstructorOutcome::Resume | ConstructorOutcome::Refused
        );
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| state.has_acknowledged_agent_hooks = true)
            .expect("acknowledge fixture hooks");
        let project = tempfile::tempdir().unwrap();
        let spec = crate::server::session_spawn::StructuredSessionSpec {
            session_id: None,
            suggestion: None,
            title: Some("owned-constructor-registry-deferral".into()),
            account_pinned: false,
            fork_workspace: None,
            mcp_access: None,
            mcp_toggles: Default::default(),
            requested: None,
            requested_mode_id: Some("plan".into()),
            title_typed: false,
            size: None,
            path: project.path().to_string_lossy().into_owned(),
            group: String::new(),
            parent_session_id: None,
            tool: "claude".into(),
            worktree_enabled: false,
            worktree_branch: None,
            create_new_branch: false,
            base_branch: None,
            sandbox: false,
            sandbox_image: None,
            pull_latest_image: false,
            yolo_mode: false,
            extra_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: Vec::new(),
            workspace: false,
            repo_base_branches: Vec::new(),
            scratch: false,
            trust_hooks: None,
            trust_review: None,
            skip_on_create: false,
            custom_instruction: None,
            callback_url: None,
            idempotency_key: None,
            profile: "default".into(),
            created_by_plugin: None,
            created_from: Default::default(),
            plugin_create_idempotency: None,
            pending_initial_turn: None,
            acp_mode_id: Some("plan".into()),
            view: crate::session::View::Structured,
            agent_name: Some("claude-code".into()),
            agent_model: None,
            agent_effort: None,
            import_acp_session_id: None,
            import_binding: None,
            fork_seed: None,
            cli: None,
            progress: None,
        };
        crate::server::test_support::seed_instances_on_disk_for_test("default", Vec::new());
        let agent = ScriptedAcpAgent::new();
        let state = crate::server::test_support::build_test_app_state_impl(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            false,
            |_| {},
            |supervisor| {
                let mut supervisor = supervisor.with_launcher(agent.launcher(true));
                supervisor.test_set_max_concurrent_workers(2);
                supervisor
            },
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        struct Listener(tokio::task::JoinHandle<()>);
        impl Drop for Listener {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        // The real listener subscribes synchronously and applies the original receipt
        // once the installation can drain its buffered assignment.
        let _listener = Listener(tokio::spawn(crate::server::acp_events::acp_event_listener(
            state.clone(),
        )));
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
        let task = tokio::spawn({
            let state = state.clone();
            async move {
                state
                    .session_service
                    .create_structured_session(spec, None, None)
                    .await
                    .expect("real absent-row creation carries its original New permission")
            }
        });
        let (owner, original_client) = if let Some(waiting) = registration {
            let owner = tokio::time::timeout(Duration::from_secs(45), waiting)
                .await
                .expect("real owned child reached registration-observation boundary")
                .unwrap();
            (owner, None)
        } else {
            let client = tokio::time::timeout(Duration::from_secs(45), installation.unwrap())
                .await
                .expect("real SDK client reached installation boundary")
                .unwrap();
            let owner = agent.owned_runner();
            assert_eq!(client.runner_pid(), Some(owner.pid));
            (owner, Some(client))
        };
        let created_id = state.instances.read().await[0].id.clone();
        let id = created_id.as_str();
        let prior = vec![Instant::now() - Duration::from_secs(1)];
        let mut tick = Tick::default();
        tick.respawn_history.insert(id.into(), prior.clone());
        let native = agent.started().await;
        if installation_ready {
            agent.wait_for_call("session/new", 1).await;
        }
        if stop_deferred && installation_ready {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let (registry, record) = agent.registered_runner(id).await;
                    let established = record.stored_acp_session_id.as_deref().is_some_and(|sid| {
                        original_client
                            .as_ref()
                            .and_then(|client| client.establishment_projection())
                            .and_then(|projection| projection.receipt_snapshot())
                            .is_some_and(|receipt| {
                                receipt.owner == owner
                                    && receipt.session_id() == Some(sid)
                                    && receipt.replay.closed
                                    && !receipt.replay.lost
                            })
                    });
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
            assert!(
                !state
                    .acp_event_store
                    .replay_from(id, 0)
                    .expect("read retained events")
                    .iter()
                    .any(|stored| matches!(
                        stored.event.as_ref(),
                        Event::AcpSessionAssigned { .. }
                    )),
                "the genuine SDK assignment must still be only in the original inbound receiver"
            );
        }
        let (registry, registered) = agent.registered_runner(id).await;
        assert!(owner.owns_record(&registered));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the original creation request returned")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), state.session_service.work.drain())
            .await
            .expect("the original bounded construction attempt returned");
        let after_attempt = tick.respawn_history.get(id).cloned();
        assert!(SystemProcessControl::default().is_alive(owner));
        let calls_while_refused = agent.calls();
        tokio::time::timeout(Duration::from_secs(20), tick.run(&state))
            .await
            .unwrap();
        let after_uncharged_tick = tick.respawn_history.get(id).cloned();
        drop(registry);
        if matches!(outcome, ConstructorOutcome::Refused) {
            agent.refuse_initialize();
            tokio::time::timeout(Duration::from_secs(20), tick.run(&state))
                .await
                .unwrap();
            state.acp_supervisor.flush_events();
            let reported = startup_errors(&state, id);
            agent.wait_for_call("initialize", 1).await;
            agent.settle(&state.acp_supervisor, id).await;
            assert_eq!(reported, 1, "the creation already reported this launch");
            return;
        }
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
                    ConstructorOutcome::Resume | ConstructorOutcome::Refused => {
                        unreachable!("stop branch")
                    }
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
            if matches!(outcome, ConstructorOutcome::SupervisorStop) {
                // Physical Stop leaves the canonical binding commit to maintenance.
                let retirement_pending =
                    || {
                        state.acp_supervisor.retired_binding_targets().iter().any(
                            |(session, target)| session == id && target.identity == Some(owner),
                        )
                    };
                assert!(retirement_pending(), "the original actor owes a checkpoint");
                let deadline = Duration::from_secs(5);

                let namespace = state.profile_namespace.write().await;
                let pass = tokio::time::timeout(
                    deadline,
                    crate::server::acp_events::commit_background_bindings(&state),
                )
                .await;
                drop(namespace);
                pass.expect("binding maintenance cannot wait for the namespace");
                assert!(retirement_pending());

                // The checkpoint is independent of whether the row needs a new worker.
                tick.attempted.insert(id.into());
                let instance = state.instance_lock(id).await;
                let guard = instance.lock().await;
                let pass = tokio::time::timeout(deadline, tick.run(&state)).await;
                drop(guard);
                pass.expect("reconcile cannot wait for a retired session's operation");
                assert!(retirement_pending());

                let storage = crate::session::Storage::open_reference("default").unwrap();
                let lifecycle = storage.acquire_instance_lifecycle_lock(id).unwrap();
                let pass = tokio::time::timeout(deadline, tick.run(&state)).await;
                drop(lifecycle);
                pass.expect("reconcile cannot wait for a retired session's native row");
                assert!(retirement_pending());

                crate::server::acp_events::commit_background_bindings(&state).await;
                assert!(
                    !retirement_pending(),
                    "maintenance must acknowledge that exact actor"
                );
            }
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
            let stopped_events = state
                .acp_event_store
                .replay_from(id, 0)
                .expect("read retained events");
            let retired_identity_checkpointed = original_client
                .as_ref()
                .and_then(|client| client.establishment_projection())
                .and_then(|projection| projection.receipt_snapshot())
                .is_some_and(|receipt| {
                    receipt.owner == owner
                        && receipt.session_id() == expected_sid
                        && state.acp_event_store.establishment_seal(&receipt).is_ok()
                        && crate::session::Storage::open_reference("default")
                            .and_then(|storage| storage.load())
                            .unwrap()
                            .iter()
                            .find(|row| row.id == id)
                            .is_some_and(|row| {
                                row.acp_session_id.as_deref() == expected_sid
                                    && row.acp_establishment
                                        == Some(
                                            crate::acp::establishment::AcpEstablishment::Applied {
                                                attempt_id: receipt.attempt.id,
                                            },
                                        )
                            })
                });
            assert!(!stopped_events.iter().any(|stored| matches!(
                stored.event.as_ref(),
                Event::AcpSessionAssigned {
                    connection_ready: true,
                    ..
                }
            )));
            let any_assignment_before_cleanup = stopped_events
                .iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::AcpSessionAssigned { .. }));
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
            let diagnostics = format!(
                "expected_sid={expected_sid:?}; memory_sid={memory_sid:?}; disk_sid={disk_sid:?}; health={health:?}"
            );
            agent.settle(&state.acp_supervisor, id).await;
            drop(agent);
            assert!(
                matches!(stopped, Ok(Ok(()))),
                "Stop must claim a deferred owned constructor without a vanished producer: {stopped:?}; {diagnostics}"
            );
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
                assert!(
                    settled,
                    "the real daemon tick must settle a CLI-killed deferred constructor without an installed handle"
                );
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
                assert!(
                    retired_identity_checkpointed,
                    "the real retirement consumer must checkpoint the exact original Native receipt and SID without readiness"
                );
            } else {
                assert!(
                    !any_assignment_before_cleanup,
                    "a never-established constructor must not fabricate a conversation receipt"
                );
            }
            if let Some(preserved) = selected_identity_preserved {
                assert!(
                    preserved,
                    "the native controller must preserve the original queued SID in memory and on disk before fixture cleanup; {diagnostics}"
                );
            }
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "session/new")
                    .count(),
                if installation_ready { 1 } else { 0 }
            );
        } else {
            use crate::acp::startup_claim::retry_test_gate::RevertGate;

            let lease = state.acp_supervisor.current_lease(id).unwrap();
            let namespace = state.profile_namespace.write().await;
            tokio::time::timeout(
                Duration::from_secs(5),
                tick.run_with_rate_limit_pass_due(&state),
            )
            .await
            .expect("a deferred constructor cannot wait on the namespace");
            assert_eq!(agent.calls(), calls_while_refused);
            drop(namespace);

            let free = "constructor-independent";
            let mut other =
                test_fixtures::structured_instance(free, project.path().to_str().unwrap());
            crate::server::test_support::seed_applied_acp_selection_for_test(&mut other);
            let storage = crate::session::Storage::open_reference("default").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(other.clone());
                    Ok(())
                })
                .unwrap();
            state.instances.write().await.push(other);
            let lifecycle = storage.acquire_instance_lifecycle_lock(id).unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                tick.run_with_rate_limit_pass_due(&state),
            )
            .await
            .expect("a deferred constructor cannot wait on the lifecycle lock");
            let unknown = crate::acp::supervisor::SupervisorError::UnknownAgent(
                "aoe-no-such-agent-1027".into(),
            )
            .to_string();
            assert_eq!(
                test_fixtures::startup_errors_matching(&state, free, &unknown),
                1
            );
            assert_eq!(state.acp_supervisor.current_lease(id), Some(lease.clone()));
            assert_eq!(agent.calls(), calls_while_refused);
            drop(lifecycle);

            let profile_dir = storage
                .sessions_path()
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap();
            let profile = crate::session::acquire_storage_flock(
                &profile_dir,
                crate::session::STORAGE_LOCK_FILENAME,
            )
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                tick.run_with_rate_limit_pass_due(&state),
            )
            .await
            .expect("a deferred constructor cannot wait on the profile writer");
            assert_eq!(agent.calls(), calls_while_refused);
            drop(profile);

            let (gate, installing) = RevertGate::arm(&format!("{id}#deferred-install"));
            let mut pass = Box::pin(tick.run_with_rate_limit_pass_due(&state));
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(10), installing) => {
                    result.expect("the same constructor reached the second admission").unwrap();
                }
                () = &mut pass => panic!("the tick did not reach the installation admission"),
            }
            let namespace = if installation_ready {
                Some(state.profile_namespace.write().await)
            } else {
                None
            };
            let lifecycle =
                (!installation_ready).then(|| storage.acquire_instance_lifecycle_lock(id).unwrap());
            gate.release();
            tokio::time::timeout(Duration::from_secs(5), pass)
                .await
                .expect("installation admission must defer on contention");
            let supervisor = &state.acp_supervisor;
            assert_eq!(supervisor.current_lease(id).as_ref(), Some(&lease));
            assert!(lease.retirement().has_deferred());
            assert_eq!(tick.respawn_history.get(id), after_attempt.as_ref());
            drop((namespace, lifecycle));

            // Only a maintenance tick drives deferred installation. A readiness
            // wait cannot advance an installation that deferred again.
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    tick.run_with_rate_limit_pass_due(&state).await;
                    assert_eq!(
                        supervisor.current_lease(id).as_ref(),
                        Some(&lease),
                        "the original constructor must retain its lease"
                    );
                    assert_eq!(tick.respawn_history.get(id), after_attempt.as_ref());
                    if supervisor
                        .is_current_worker_generation(id, lease.epoch())
                        .await
                        && !lease.retirement().has_deferred()
                    {
                        break;
                    }
                    assert!(
                        lease.retirement().has_deferred(),
                        "an uninstalled constructor must retain its payload"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect(
                "real reconciliation installs the original constructor once custody is available",
            );
            let sent = tokio::time::timeout(Duration::from_secs(10), async {
                state.acp_supervisor.wait_until_ready(id).await?;
                state
                    .acp_supervisor
                    .send_prompt(
                        id,
                        "same owned conversation after registry refusal",
                        "same owned conversation after registry refusal",
                        &[],
                    )
                    .await
            })
            .await;
            let delivered = matches!(&sent, Ok(Ok(())));
            if delivered {
                agent.wait_for_call("session/prompt", 1).await;
                tokio::time::timeout(Duration::from_secs(5), async {
                        while !state.acp_event_store.replay_from(id, 0).expect("read retained events").iter().any(|stored| matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "prompt_complete")) {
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
                "the reconciled original worker must accept a prompt: {sent:?}"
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
            "creation does not spend the reconciler's prior retry budget"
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
            .expect("read retained events")
            .iter()
            .any(|stored| matches!(stored.event.as_ref(), Event::SessionContextReset { .. })));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn owned_registration_contention_reconciles_original_authorized_new_once() {
        owned_constructor_registry_deferral_recovers(false, ConstructorOutcome::Resume).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_kept_launch_that_later_fails_reports_one_startup_error() {
        owned_constructor_registry_deferral_recovers(false, ConstructorOutcome::Refused).await;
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
                state
                    .acp_event_store
                    .replay_from(id, 0)
                    .expect("read retained events")
                    .is_empty(),
                "registry contention does not fabricate a native-loss event"
            );
            drop(entry);
        }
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

    /// The supervisor's startup diagnostic keeps the typed cause on automatic resume.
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

        Box::pin(Tick::default().run(&state)).await;

        state.acp_supervisor.flush_events();
        let replay = state.acp_event_store.replay_from(&id, 0).unwrap();
        let latest = replay
            .iter()
            .rev()
            .find_map(|stored| match stored.event.as_ref() {
                Event::AgentStartupError { message, cause, .. } => Some((message, cause)),
                _ => None,
            });
        let (message, cause) = latest.expect("the supervisor reports the refusal");
        assert!(message.contains("Authentication required"), "{message}");
        assert_eq!(*cause, Some(StartupCause::AuthRequired));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn acp_restart_drains_the_queue_after_the_respawn_budget_parks_it() {
        use crate::acp::dispatch::PromptReceipt;
        use crate::server::{
            managed::with_managed, session_service::PromptAdmission, test_support as fixtures,
        };

        let name = std::thread::current().name().unwrap().to_owned();
        let result = std::thread::Builder::new()
            .name(name)
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(with_managed(|scope| {
            Box::pin(async move {
                let project = scope.tempdir();
                let mut row = Instance::new("budget restart", &project.path().to_string_lossy());
                row.source_profile = "test".into();
                row.runtime = crate::session::View::Structured;
                row.agent_name = Some("claude".into());
                row.status = crate::session::Status::Error;
                let sid = uuid::Uuid::new_v4().to_string();
                row.resume_intent = crate::session::ResumeIntent::Use(sid.clone());
                let id = row.id.clone();
                let queued = test_fixtures::queued_prompt();
                let prompt_id = queued.id.clone();
                let text = queued.text.clone();
                row.queued_prompts.push(queued);
                let state = scope.state.clone();
                state.instances.write().await.push(row);
                fixtures::seed_native_rows_for_test(&state).await;
                let mut tick = Tick::default();
                tick.respawn_history.insert(
                    id.clone(),
                    vec![Instant::now(); RECONCILER_MAX_RESPAWNS_IN_WINDOW],
                );
                Box::pin(tick.run(&state)).await;
                assert!(tick.parked.contains(&id));
                assert_eq!(startup_errors(&state, &id), 1, "park notice");
                assert_eq!(
                    state.acp_supervisor.worker_state(&id).await,
                    AcpWorkerState::Absent
                );

                let _listener =
                    scope.spawn_helper(crate::server::acp_events::acp_event_listener(state.clone()));
                tokio::time::timeout(Duration::from_secs(5), async {
                    while state.acp_events_tx.receiver_count() == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("status listener is subscribed before the replacement");
                let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(
                    project.path().to_owned(),
                    "claude",
                    "claude",
                    move |request| match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc":"2.0","id":request["id"],
                            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}
                        })),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], sid);
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}}))
                        }
                        "session/prompt" => {
                            assert_eq!(request["params"]["sessionId"], sid);
                            sent.send(request.clone()).unwrap();
                            Some(serde_json::json!({
                                "jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}
                            }))
                        }
                        "session/cancel" => None,
                        other => panic!("restart must load the retained conversation: {other}"),
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                Box::pin(restart_fixture(state.clone(), &id)).await;
                let replacement = Box::pin(scope.observe_external_resume(id.clone(), events)).await;
                replacement.ready().await;
                assert_eq!(
                    state.acp_supervisor.worker_state(&id).await,
                    AcpWorkerState::Running
                );
                tokio::time::timeout(Duration::from_secs(5), async {
                    while state.instances.read().await[0].status != crate::session::Status::Idle {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("qualified assignment settles the retry status");
                tick.run(&state).await;
                assert!(!tick.parked.contains(&id));
                let request = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
                    .await
                    .expect("the next tick drains the parked queue")
                    .unwrap();
                assert_eq!(request["params"]["prompt"][0]["text"], text);
                fixtures::drain_runtime_work_for_test(&state).await;
                assert!(matches!(
                    state
                        .session_service
                        .prompt_admission(&id, &prompt_id)
                        .await,
                    Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
                ));
                assert!(state.session_service.queued_prompts_snapshot(&id).await.is_empty());
                assert_eq!(
                    native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/prompt")
                        .count(),
                    1
                );
            })
                }));
            })
            .unwrap()
            .join();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    const INTERRUPTED: &str = "finish the interrupted turn";

    fn workerless_restart_row(
        project: &std::path::Path,
        status: crate::session::Status,
    ) -> Instance {
        let mut row = Instance::new("workerless restart", &project.to_string_lossy());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.agent_name = Some("claude".into());
        row.status = status;
        crate::server::test_support::select_retained_for_test(&mut row);
        row
    }

    async fn seed_restart_park(state: &AppState, id: &str) {
        use crate::acp::event_sender::EventMetadata;
        use crate::acp::protocol::{
            AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };
        use crate::acp::state::{NativeEventContext, RateLimitInfo};
        use crate::acp::Event;
        use crate::session::Storage;

        let mut operation = crate::server::test_support::sql_projection_metadata();
        {
            let rows = state.instances.read().await;
            let row = rows.iter().find(|row| row.id == id).unwrap();
            let storage = Storage::new_unwatched(&row.source_profile).unwrap();
            let origin = operation.native_origin.as_mut().unwrap();
            origin.context = NativeEventContext::capture(row, &storage).unwrap();
            origin.generation = row.lifecycle_generation;
        }
        let window_id = AcpPromptWindowId::new();
        operation.prompt_observation = Some(AcpPromptObservation::Written { window_id });
        let mut limit = operation.clone();
        limit.operation.as_mut().unwrap().outcome = Some(AcpOriginalRequestResult::Failed);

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
            Event::ThinkingStarted,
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
        let base = state.acp_event_store.highest_seq(id).unwrap();
        let store = &state.acp_event_store;
        for (index, event) in events.iter().enumerate() {
            let host = EventMetadata::host(event);
            let metadata = match event {
                Event::ThinkingStarted => &operation,
                Event::RateLimit { .. } => &limit,
                _ => &host,
            };
            store
                .record(id, base + index as u64 + 1, event, metadata)
                .unwrap();
        }
        store
            .test_conn()
            .execute(
                "UPDATE acp_events SET created_at = ?1 WHERE session_id = ?2 AND seq > ?3",
                rusqlite::params![now.as_millis(), id, i64::try_from(base).unwrap()],
            )
            .unwrap();
        store.control_cache().forget(id);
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
        seed_restart_park(&state, id).await;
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
                    seed_restart_park(&state, &id).await;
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
        seed_restart_park(&state, &id).await;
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
        assert!(matches!(
            store.rate_limit_park(&id).unwrap(),
            crate::acp::event_store::ControlKnowledge::Known(Some(_))
        ));
        assert!(!store
            .replay_from(&id, 0)
            .unwrap()
            .iter()
            .any(|stored| matches!(
                stored.event.as_ref(),
                crate::acp::Event::RateLimitAutoResumed { .. }
            )));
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
        seed_restart_park(&state, &id).await;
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
        let store = Arc::new(
            crate::acp::event_store::EventStore::open(&db_path, 100, Default::default()).unwrap(),
        );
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
        seed_restart_park(&state, &id).await;
        let (frontier, park) = store.rate_limit_park_snapshot(&id).unwrap();
        assert_eq!(park, Known(Some(false)));
        assert!(state
            .session_service
            .prompt_native_unavailability(&id)
            .await
            .unwrap()
            .is_none());
        store
            .test_conn()
            .execute(
                "UPDATE acp_events SET event_json = ?2
                 WHERE session_id = ?1 AND discriminant = 'UserPromptSent'",
                rusqlite::params![id, r#"{"UserPromptSent":{"text":0}}"#],
            )
            .unwrap();

        let mut attempted = HashSet::from([id.clone()]);
        reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(
            !attempted.contains(&id),
            "the due park reached quota delivery"
        );
        let _submission = tokio::time::timeout(
            Duration::from_secs(5),
            state.session_service.prompt_submission(&id),
        )
        .await
        .expect("quota delivery releases submission custody");
        assert_eq!(
            store.rate_limit_park_snapshot(&id).unwrap(),
            (frontier, park)
        );
        assert!(!state.acp_supervisor.is_running(&id).await);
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
            seed_restart_park(&state, &id).await;
            let (gate, installed) = RevertGate::arm(&format!("{id}#restart-cancellation"));
            let mut restart = start_cli_restart(&state, &id);
            tokio::select! {
                reached = tokio::time::timeout(Duration::from_secs(5), installed) => {
                    reached.expect("Restart installs the worker before Stop")
                        .expect("cancellation gate signals arrival");
                }
                response = &mut restart => {
                    panic!("Restart returned before the cancellation gate: {}", response.unwrap().status());
                }
            }
            let pending = stored_turn_id(&id).expect("a pending turn exists before Stop");
            if let Some(keep) = &keep {
                assert_eq!(&pending, keep, "Restart did not replace the existing turn");
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), stop_restart_worker(&state, &id))
                    .await
                    .expect("Stop commits while Restart is still parked"),
                StatusCode::NO_CONTENT
            );
            assert_eq!(
                stored_turn_id(&id),
                keep,
                "Stop commits cancellation before Restart can clean up"
            );
            gate.release();
            let response = tokio::time::timeout(Duration::from_secs(10), restart)
                .await
                .expect("Restart returns after Stop commits")
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(stored_turn_id(&id), keep);
            assert!(state.acp_supervisor.take_restart_budget_resets().is_empty());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retained_legacy_refusal_never_dials_or_spends_reconciler_budget() {
        use crate::acp::event_store::ControlKnowledge::{Indeterminate, Known};
        use crate::process::worker_registry;
        use crate::server::managed::with_managed;
        struct RestoreRecord {
            path: std::path::PathBuf,
            bytes: Vec<u8>,
        }
        impl Drop for RestoreRecord {
            fn drop(&mut self) {
                crate::session::atomic_write(&self.path, &self.bytes).unwrap();
            }
        }
        with_managed(|scope| {
            Box::pin(async move {
                for shape in ["missing", "null", "v3"] {
                    let mut live = crate::server::test_support::managed_control_session(
                        scope, shape, "claude", None,
                    )
                    .await;
                    let id = live.id().to_owned();
                    live.park("interrupted explicit intent").await;
                    let park = match live.state.acp_event_store.rate_limit_park(&id).unwrap() {
                        Known(Some(park)) => park,
                        other => panic!("real quota park missing: {other:?}"),
                    };
                    live.state
                        .acp_event_store
                        .test_conn()
                        .execute(
                            "DELETE FROM acp_events WHERE session_id=?1 AND seq<?2",
                            rusqlite::params![id, i64::try_from(park.seq).unwrap()],
                        )
                        .unwrap();
                    live.state.acp_event_store.control_cache().forget(&id);
                    let budget = live
                        .state
                        .acp_event_store
                        .rate_limit_redelivery_streak(&id)
                        .unwrap();
                    assert_eq!(budget, Known(0));
                    let methods = live.native.requests();
                    live.client = scope
                        .reconcile_after(live.client, |state, id| async move {
                            // Closing the SDK socket precedes the Native runner's
                            // final registry write. Install legacy bytes only after
                            // that real detach has completed.
                            tokio::time::timeout(Duration::from_secs(10), async {
                                loop {
                                    let record = worker_registry::load(&id).unwrap().unwrap();
                                    if record.detached_at.is_some() {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                }
                            })
                            .await
                            .expect("original Native runner recorded its detach");
                            let path = worker_registry::record_path(&id).unwrap();
                            let bytes = std::fs::read(&path).unwrap();
                            let restore = RestoreRecord {
                                path: path.clone(),
                                bytes: bytes.clone(),
                            };
                            let mut data: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap();
                            match shape {
                                "missing" => {
                                    data.as_object_mut()
                                        .unwrap()
                                        .remove("control_protocol_version");
                                }
                                "null" => {
                                    data["control_protocol_version"] = serde_json::Value::Null
                                }
                                "v3" => data["control_protocol_version"] = serde_json::json!(3),
                                _ => unreachable!(),
                            }
                            crate::session::atomic_write(
                                &path,
                                &serde_json::to_vec(&data).unwrap(),
                            )
                            .unwrap();
                            let incompatible = std::fs::read(&path).unwrap();
                            let mut tick = Tick::default();
                            let prior = vec![Instant::now()];
                            tick.respawn_history.insert(id.clone(), prior.clone());
                            for _ in 0..2 {
                                tick.run(&state).await;
                                assert_eq!(state.acp_supervisor.running_identity(&id), None);
                                assert!(state
                                    .acp_supervisor
                                    .current_native_availability(&id)
                                    .await
                                    .is_none_or(|availability| availability.owner.is_none()));
                                assert_eq!(tick.respawn_history.get(&id), Some(&prior));
                                assert_eq!(
                                    state
                                        .acp_event_store
                                        .rate_limit_redelivery_streak(&id)
                                        .unwrap(),
                                    budget
                                );
                                assert!(matches!(
                                    state.acp_event_store.rate_limit_park(&id).unwrap(),
                                    Indeterminate
                                ));
                                assert!(state
                                    .session_service
                                    .queued_prompts_snapshot(&id)
                                    .await
                                    .is_empty());
                                assert!(state
                                    .instances
                                    .read()
                                    .await
                                    .iter()
                                    .find(|row| row.id == id)
                                    .unwrap()
                                    .pending_initial_turn
                                    .is_none());
                                let events = state.acp_event_store.replay_from(&id, 0).unwrap();
                                assert!(!events.iter().any(|stored| matches!(
                                    stored.event.as_ref(),
                                    Event::RateLimitAutoResumed { .. }
                                        | Event::UserPromptSent { .. }
                                )));
                                assert_eq!(std::fs::read(&path).unwrap(), incompatible);
                            }
                            drop(restore);
                            tick.run(&state).await;
                        })
                        .await;
                    live.client.ready().await;
                    live.state = live.client.app_state();
                    assert_eq!(live.native.requests(), methods);
                    assert_eq!(
                        live.state
                            .acp_event_store
                            .rate_limit_redelivery_streak(&id)
                            .unwrap(),
                        budget
                    );
                    assert!(matches!(
                        live.state.acp_event_store.rate_limit_park(&id).unwrap(),
                        Indeterminate
                    ));
                    live.client.shutdown().await.expect(
                        "settle this case's retained Native actor before creating the next",
                    );
                }
            })
        })
        .await;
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
                state
                    .acp_event_store
                    .replay_from(id, 0)
                    .expect("read retained events")
                    .len(),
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
                .unwrap()
                .into_iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    crate::acp::Event::AgentStartupError { message, .. } => Some(message.clone()),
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
    async fn an_unconfirmed_attach_preserves_the_runner_without_charging_budget() {
        let id = "s-purge-at-fallback";
        let (_home, state, project) = test_state(id);
        let sockets = tempfile::TempDir::with_prefix_in("aoe-attach-", "/tmp").unwrap();
        let socket = sockets.path().join("runner.sock");
        let listener =
            tokio::net::UnixListener::bind(crate::process::worker::control_socket_sibling(&socket))
                .unwrap();
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut record = crate::process::worker_registry::WorkerRecord::new(
            id.into(),
            child.id().unwrap(),
            socket,
            "test-agent-acp".into(),
            "test-agent".into(),
            project.path().to_path_buf(),
            None,
            vec![],
            vec![],
            Some("native-id".into()),
            Some("default".into()),
        )
        .with_generation(17);
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        crate::process::worker_registry::save(&record).unwrap();
        let clear = crate::acp::Event::SessionCleared;
        let metadata = crate::acp::event_sender::EventMetadata::host(&clear);
        state
            .acp_event_store
            .record(id, 1, &clear, &metadata)
            .unwrap();

        let (entered, arrived) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        *RESUME_DISPATCH_GATE.lock().unwrap() = Some((entered, released));
        let mut tick = Tick::default();
        tokio::time::timeout(Duration::from_secs(5), async {
            let ((), ()) = tokio::join!(tick.run(&state), async {
                arrived
                    .await
                    .expect("reconciliation dispatches the retained runner");
                release.send(()).unwrap();
            });
        })
        .await
        .expect("reconciliation settles without an establishment seal");
        tokio::select! {
            biased;
            accepted = listener.accept() => panic!("uncertified attach reached socket: {accepted:?}"),
            () = std::future::ready(()) => {}
        }
        let retained = crate::process::worker_registry::load(id).unwrap().unwrap();
        assert_eq!(retained.runner_identity, record.runner_identity);
        assert_eq!(retained.generation, record.generation);
        assert!(!tick.attempted.contains(id));
        assert!(!tick.respawn_history.contains_key(id));
        assert_eq!(startup_errors(&state, id), 0);

        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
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
        let (entered, dispatched) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        *RESUME_DISPATCH_GATE.lock().unwrap() = Some((entered, released));
        let mut tick = tokio::spawn({
            let state = Arc::clone(&state);
            async move { Tick::default().run(&state).await }
        });
        let timeout = Duration::from_secs(5);
        // The preflight probes check the lifecycle table without waiting. Polling
        // worker state before dispatch can itself cause this one tick to defer.
        let dispatched = tokio::select! {
            result = tokio::time::timeout(timeout, dispatched) => matches!(result, Ok(Ok(()))),
            _ = &mut tick => false,
        };
        RESUME_DISPATCH_GATE.lock().unwrap().take();
        assert!(dispatched, "the tick never dispatched the resume");
        release.send(()).unwrap();
        tokio::time::timeout(timeout, async {
            tokio::select! {
                result = &mut tick => panic!("the tick settled before the resume was admitted: {result:?}"),
                () = async {
                    while state.acp_supervisor.worker_state(id).await != AcpWorkerState::Resuming {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("the resume was never admitted");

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
            !tick.respawn_history.contains_key(id),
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
            .insert(id.to_string(), vec![Instant::now()]);
        state.acp_supervisor.note_startup_requeue(id);

        tick.run(&state).await;

        assert_eq!(
            state
                .acp_event_store
                .replay_from(id, 0)
                .expect("read retained events")
                .len(),
            1
        );
        assert_eq!(tick.respawn_history[id].len(), 2, "counted, not wiped");
        assert!(state.acp_supervisor.take_startup_requeues().is_empty());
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

    #[tokio::test]
    #[serial_test::serial]
    async fn reconcile_resumes_other_rows_while_native_observation_is_busy() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let busy = "native-observation-busy";
        let ready = "native-observation-ready";
        let rows = [busy, ready]
            .into_iter()
            .map(|id| test_fixtures::structured_instance(id, &project.path().to_string_lossy()))
            .collect::<Vec<_>>();
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state(rows);
        let mut tick = Tick::default();

        let storage = crate::session::Storage::open_reference("default").unwrap();
        let lifecycle = storage.acquire_instance_lifecycle_lock(busy).unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            tick.run_with_rate_limit_pass_due(&state),
        )
        .await
        .expect("reconcile must finish before the busy row is released");
        assert_eq!(startup_errors(&state, ready), 1, "the other launch ran");
        assert_eq!(startup_errors(&state, busy), 0);
        assert!(!tick.attempted.contains(busy));
        assert!(!tick.respawn_history.contains_key(busy));
        drop(lifecycle);

        for _ in 0..2 {
            tick.run_with_rate_limit_pass_due(&state).await;
        }
        assert_eq!(
            startup_errors(&state, busy),
            1,
            "the deferred launch ran once"
        );
        assert_eq!(
            startup_errors(&state, ready),
            1,
            "the first launch was not repeated"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_contended_control_refusal_is_retried_only_for_its_original_runner() {
        use crate::acp::startup_claim::retry_test_gate::RevertGate;
        use crate::process::worker_registry as registry;

        for case in [
            "lifecycle",
            "registry",
            "replacement",
            "epoch",
            "stop",
            "socket",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let busy = "refusal-busy";
            let free = "refusal-free";
            let rows = [busy, free].map(|id| {
                test_fixtures::structured_instance(id, &project.path().to_string_lossy())
            });
            let state =
                crate::server::test_support::build_native_test_app_state(Vec::from(rows)).await;
            let socket = registry::socket_path_for(busy).unwrap();
            let mut record = crate::acp::supervisor::test_support::worker_record(
                busy,
                std::process::id(),
                socket,
            )
            .with_generation(1);
            record.control_protocol_version = Some(
                crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION
                    + u32::from(case != "socket"),
            );
            registry::save(&record).unwrap();
            let expected = registry::control_admission(busy).unwrap_err();
            let storage = crate::session::Storage::open_reference("default").unwrap();
            let (gate, reached) = RevertGate::arm(&format!("{busy}#control-refusal"));
            let mut tick = Tick::default();
            let mut pass = Box::pin(tick.run_with_rate_limit_pass_due(&state));
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(5), reached) => {
                    result.expect("the first probe captures the incompatible runner").unwrap();
                }
                () = &mut pass => panic!("the tick did not try to publish the refusal"),
            }
            let native = (case == "lifecycle")
                .then(|| storage.acquire_instance_lifecycle_lock(busy).unwrap());
            let registry_guard =
                (case != "lifecycle").then(|| registry::acquire_registry_lock(busy).unwrap());
            gate.release();
            tokio::time::timeout(Duration::from_secs(5), pass)
                .await
                .unwrap();
            let refusals = || {
                state
                    .acp_event_store
                    .replay_from(busy, 0)
                    .unwrap()
                    .into_iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::AcpConnectionUnavailable {
                            native_subject: Some(subject),
                            ..
                        } => match subject.kind {
                            crate::acp::state::NativeSubjectEvent::AdmissionRefusal(refusal) => {
                                Some(refusal)
                            }
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert!(refusals().is_empty());
            assert_eq!(startup_errors(&state, free), 1);
            assert!(!tick.respawn_history.contains_key(busy));
            drop((native, registry_guard));
            let mut socket = None;
            if case == "replacement" {
                registry::save(&record.with_generation(2)).unwrap();
            } else if case == "epoch" {
                state.acp_supervisor.test_abandon_attach(busy);
                assert!(state.acp_supervisor.current_lease(busy).is_none());
            } else if case == "stop" {
                registry::request_stop(&record).unwrap();
            } else if case == "socket" {
                socket = Some(
                    std::os::unix::net::UnixListener::bind(
                        crate::process::worker::control_socket_sibling(&record.socket_path),
                    )
                    .unwrap(),
                );
                assert!(matches!(registry::control_admission(busy), Ok(Some(_))));
            } else if case == "registry" {
                state.acp_event_store.test_conn().execute_batch(
                    "CREATE TEMP TRIGGER fail_refusal_append BEFORE INSERT ON acp_events
                     WHEN NEW.session_id = 'refusal-busy' AND NEW.discriminant = 'AcpConnectionUnavailable'
                     BEGIN SELECT RAISE(ABORT, 'refusal append failed'); END;"
                ).unwrap();
                tick.run_with_rate_limit_pass_due(&state).await;
                assert!(
                    refusals().is_empty(),
                    "a failed append does not count as reported"
                );
                state
                    .acp_event_store
                    .test_conn()
                    .execute_batch("DROP TRIGGER fail_refusal_append")
                    .unwrap();
            }
            tick.run_with_rate_limit_pass_due(&state).await;
            if matches!(case, "replacement" | "epoch" | "stop" | "socket") {
                assert!(
                    refusals().is_empty(),
                    "the pending refusal must be discarded for {case}"
                );
            } else {
                tick.run_with_rate_limit_pass_due(&state).await;
                assert_eq!(refusals(), [expected]);
            }
            drop(socket);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn maintenance_drains_retry_the_contended_prompt_once() {
        for scheduled in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let busy = "drain-busy";
            let free = "drain-free";
            let mut row = Instance::new("queued", project.path().to_str().unwrap());
            row.id = busy.into();
            row.tool = "claude".into();
            row.runtime = crate::session::View::Structured;
            row.status = crate::session::Status::Idle;
            row.acp_session_id = Some(format!("acp-{busy}"));
            crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
            let queued = test_fixtures::queued_prompt();
            if scheduled {
                row.scheduled_prompts.push(crate::session::ScheduledPrompt {
                    id: queued.id,
                    text: queued.text,
                    due_at: Some(crate::time::Timestamp::now()),
                    delivery_started: false,
                    delivery_attempt: None,
                });
            } else {
                row.queued_prompts.push(queued);
            }
            let other = test_fixtures::structured_instance(free, project.path().to_str().unwrap());
            let state =
                crate::server::test_support::build_native_test_app_state(vec![row, other]).await;
            let row = state.instances.read().await[0].clone();
            let commands = state
                .acp_supervisor
                .test_insert_native_worker_cmd_recording(&row)
                .await;
            let _runner = live_queue_runner(busy);
            let storage = crate::session::Storage::open_reference("default").unwrap();
            let lifecycle = storage.acquire_instance_lifecycle_lock(busy).unwrap();
            let mut tick = Tick::default();

            tokio::time::timeout(
                Duration::from_secs(5),
                tick.run_with_rate_limit_pass_due(&state),
            )
            .await
            .expect("contention must not stop the queue scan");
            tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
                .await
                .unwrap();
            assert!(commands.lock().unwrap().is_empty());
            assert_eq!(startup_errors(&state, free), 1);
            assert!(!tick.respawn_history.contains_key(busy));
            drop(lifecycle);

            for _ in 0..2 {
                tick.run_with_rate_limit_pass_due(&state).await;
                tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
                    .await
                    .unwrap();
            }
            state.acp_supervisor.test_flush_worker_commands(busy).await;
            assert_eq!(*commands.lock().unwrap(), ["prompt"]);
            let stored = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == busy)
                .unwrap();
            assert!(stored.queued_prompts.is_empty() && stored.scheduled_prompts.is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_contended_resume_probe_keeps_the_explicit_restart() {
        use crate::acp::startup_claim::retry_test_gate::RevertGate;

        let id = "restart-without-container";
        let timeout = Duration::from_secs(5);
        for probe in ["open turn", "live work"] {
            let (home, state, _project) = test_state(id);
            crate::server::test_support::seed_applied_acp_selection_for_test(
                &mut state.instances.write().await[0],
            );
            let _runtime =
                crate::server::test_support::sandbox_without_its_container(&state, home.path(), id)
                    .await;
            test_fixtures::log_events(&state, id, &[test_fixtures::Logged::ContainerGone]);
            assert_eq!(
                state
                    .session_service
                    .try_waits_on_missing_container(id)
                    .await,
                Some(true)
            );
            let before = startup_errors(&state, id);
            state.acp_supervisor.request_respawn(id);
            let mut tick = Tick::default();
            let (gate, reached) = RevertGate::arm(&format!("{id}#{probe}"));
            let mut pass = Box::pin(tick.run_with_rate_limit_pass_due(&state));
            tokio::select! {
                result = tokio::time::timeout(timeout, reached) => result.unwrap().unwrap(),
                () = &mut pass => panic!("the explicit restart never reached {probe}"),
            }
            tokio::time::timeout(timeout, state.runtime.work.drain())
                .await
                .unwrap();
            let (locked, held) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let supervisor = Arc::clone(&state.acp_supervisor);
            let holder = tokio::task::spawn_blocking(move || {
                supervisor.test_with_lifecycle_lock(|| {
                    locked.send(()).unwrap();
                    assert!(matches!(
                        released.recv_timeout(timeout * 2),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                    ));
                });
            });
            tokio::time::timeout(timeout, held).await.unwrap().unwrap();
            gate.release();
            let finished = tokio::time::timeout(timeout, pass).await;
            drop(release);
            holder.await.unwrap();
            finished.expect("a contended resume probe must not pin the tick");
            assert_eq!(startup_errors(&state, id), before);
            assert!(!tick.respawn_history.contains_key(id));
            let (entered, arrived) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            *RESUME_DISPATCH_GATE.lock().unwrap() = Some((entered, released));
            let mut retry = Box::pin(tick.run_with_rate_limit_pass_due(&state));
            let dispatched = tokio::select! {
                result = tokio::time::timeout(timeout, arrived) => matches!(result, Ok(Ok(()))),
                () = &mut retry => false,
            };
            RESUME_DISPATCH_GATE.lock().unwrap().take();
            assert!(
                dispatched,
                "the explicit restart must dispatch after {probe} settles"
            );
            release.send(()).unwrap();
            tokio::time::timeout(timeout, retry).await.unwrap();
        }
    }

    fn missing_codex(message: &str) -> crate::acp::acp_client::AcpError {
        crate::acp::acp_client::AcpError::AgentCliMissing {
            agent: "codex".into(),
            message: message.into(),
        }
    }

    async fn failing_resume_state(
        id: &str,
        project: &std::path::Path,
        launch_error: impl Fn(usize) -> crate::acp::acp_client::AcpError + Send + Sync + 'static,
    ) -> (Arc<AppState>, Arc<std::sync::atomic::AtomicUsize>) {
        use crate::server::test_support as support;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut row = test_fixtures::structured_instance(id, project.to_str().unwrap());
        row.tool = "codex".into();
        row.agent_name = Some("codex".into());
        support::select_retained_for_test(&mut row);
        let launches = Arc::new(AtomicUsize::new(0));
        let counted = launches.clone();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_, _| {
            let error = launch_error(counted.fetch_add(1, Ordering::SeqCst));
            Box::pin(async move { Err(error) })
        });
        let state = support::build_test_app_state_with_launcher(vec![row], launcher);
        support::seed_native_rows_for_test(&state).await;
        (state, launches)
    }

    /// A respawn request made while the worker is still mid-teardown is kept
    /// until it settles; spent early, the tick would pin the session as attempted
    /// and nothing would bring the worker back.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_respawn_request_waits_out_a_teardown_in_flight() {
        let id = "s-req";
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let message = "Install codex before starting this Session.";
        let (state, launches) =
            failing_resume_state(id, project.path(), move |_| missing_codex(message)).await;
        let mut tick = Tick::default();
        let cause = Some(StartupCause::AgentCliMissing {
            agent: "codex".into(),
        });
        let launches = || launches.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(tick.run(&state)).await;
        state.acp_supervisor.flush_events();
        assert_eq!(launches(), 1);
        assert_eq!(startup_errors(&state, id), 1);
        assert_eq!(test_fixtures::newest_startup_cause(&state, id), cause);
        assert!(tick.attempted.contains(id), "precondition");

        let lease = state.acp_supervisor.test_hold_stopping(id).unwrap();
        state.acp_supervisor.request_respawn(id);
        Box::pin(tick.run(&state)).await;
        state.acp_supervisor.flush_events();
        assert_eq!(launches(), 1, "no new launch during teardown");
        assert_eq!(startup_errors(&state, id), 1, "nothing spawns yet");

        state.acp_supervisor.test_settle_stopping(&lease);
        Box::pin(tick.run(&state)).await;
        state.acp_supervisor.flush_events();
        assert_eq!(launches(), 2);
        assert_eq!(
            startup_errors(&state, id),
            2,
            "the kept request respawns the session once the teardown ends"
        );
        assert_eq!(test_fixtures::newest_startup_cause(&state, id), cause);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_auto_resume_startup_append_keeps_history_contiguous_for_retry() {
        use crate::server::{peer::ConnectionPeer, test_support as support};
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use std::sync::atomic::Ordering;
        use tokio::sync::broadcast::error::TryRecvError;
        use tower::ServiceExt as _;

        let id = "auto-resume-startup-append-failure";
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let automatic = "test launcher: codex missing during automatic resume";
        let retry = "test launcher: codex still missing on explicit Retry";
        let (state, launches) = failing_resume_state(id, project.path(), move |attempt| {
            missing_codex(if attempt == 0 { automatic } else { retry })
        })
        .await;
        let supervisor = &state.acp_supervisor;
        let store = &state.acp_event_store;

        // An empty journal can look known-clear even after a failed allocation.
        assert!(supervisor.publish_notice(
            &supervisor.notice_fence(id),
            id,
            "info",
            "Retained history",
            "A durable event before automatic resume",
        ));
        let before = store.highest_seq(id).unwrap();
        assert_eq!(before, 1);
        assert_eq!(supervisor.latest_seq(id), before);
        assert!(matches!(store.rate_limit_park(id).unwrap(), Known(None)));

        let mut live = state.acp_events_tx.subscribe();
        let assert_diagnostic = |event: &Event, diagnostic: &str| {
            assert!(
                matches!(
                    event,
                    Event::AgentStartupError {
                        message,
                        cause: Some(StartupCause::AgentCliMissing { agent }),
                        scheduled_wake: false,
                        ..
                    } if agent == "codex" && message.ends_with(diagnostic)
                ),
                "expected {diagnostic:?}, got {event:?}"
            );
        };
        let mut assert_history = |diagnostics: &[&str]| {
            supervisor.flush_events();
            let through = before + diagnostics.len() as u64;
            assert_eq!(supervisor.latest_seq(id), through, "allocated frontier");
            assert_eq!(store.highest_seq(id).unwrap(), through, "durable frontier");
            let rows = store.replay_from(id, 0).unwrap();
            assert!(rows.iter().map(|row| row.seq).eq(1..=through), "{rows:?}");
            assert!(matches!(
                rows[0].event.as_ref(),
                Event::SessionNotice { title, .. } if title == "Retained history"
            ));
            for (row, diagnostic) in rows[1..].iter().zip(diagnostics) {
                assert_diagnostic(row.event.as_ref(), diagnostic);
            }
            // Each phase emits only its new primary, never a notice at the failed slot.
            let frame = live.try_recv().expect("live startup diagnostic");
            assert_eq!(frame.session_id, id);
            assert_eq!(frame.seq, through);
            assert_diagnostic(frame.event.as_ref(), diagnostics.last().unwrap());
            let extra = live.try_recv();
            assert!(matches!(extra, Err(TryRecvError::Empty)), "{extra:?}");
            assert!(
                matches!(store.rate_limit_park(id).unwrap(), Known(None)),
                "warm quota"
            );
            store.control_cache().invalidate_fold(id);
            assert!(
                matches!(store.rate_limit_park(id).unwrap(), Known(None)),
                "cold quota"
            );
        };

        // The transactional append probe also covers unclaimed startup diagnostics.
        let attempts = store.test_claimed_startup_append_attempts();
        store.test_fail_next_startup_append();
        let mut tick = Tick::default();
        tokio::time::timeout(Duration::from_secs(10), Box::pin(tick.run(&state)))
            .await
            .expect("automatic resume settles");
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_history(&[automatic]);
        assert_eq!(store.test_claimed_startup_append_attempts(), attempts + 2);
        assert_eq!(
            state.acp_control_cache.start_error(id),
            Some(crate::acp::control_cache::StartError {
                kind: "agent_cli_missing".into(),
                message: format!(
                    "Failed to start structured view agent \"codex\": acp client error: {automatic}"
                ),
                hint: Some("Install codex, then Retry".into()),
            }),
            "the Plugin cache retains the unclaimed automatic resume diagnostic"
        );
        assert!(!supervisor.has_unstopped_worker(id));
        assert!(supervisor.current_lease(id).is_none());

        let mut request = Request::post(format!("/api/sessions/{id}/acp/spawn"))
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"agent":"codex"}"#))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(ConnectionPeer::Tcp(
                ([127, 0, 0, 1], 12345).into(),
            )));
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            support::build_router_for_test(state.clone()).oneshot(request),
        )
        .await
        .expect("ordinary Retry settles")
        .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert_eq!(
            status,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "{body}"
        );
        assert_eq!(body, format!("spawn failed: acp client error: {retry}"));
        support::drain_runtime_work_for_test(&state).await;
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        assert_history(&[automatic, retry]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_auto_resume_startup_append_preserves_incompatibility_in_plugin_cache() {
        use crate::acp::acp_client::{AcpError, IncompatibleAgentError};
        use crate::acp::control_cache::StartError;
        use crate::acp::state::StartupErrorDetail;

        let id = "auto-resume-incompatible-adapter";
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let install = "npm install -g @test/codex-acp@2.0.0";
        let detail = StartupErrorDetail::IncompatibleAgentVersion {
            package_name: "@test/codex-acp".into(),
            installed: "1.0.0".into(),
            required: "2.0.0".into(),
            install_command: install.into(),
            auto_install: false,
        };
        let launcher_detail = detail.clone();
        let (state, launches) = failing_resume_state(id, project.path(), move |_| {
            AcpError::IncompatibleAgent(Box::new(IncompatibleAgentError {
                detail: launcher_detail.clone(),
                message: launcher_detail.user_message(),
            }))
        })
        .await;
        let store = &state.acp_event_store;
        let attempts = store.test_claimed_startup_append_attempts();
        store.test_fail_next_startup_append();
        let mut tick = Tick::default();
        tokio::time::timeout(Duration::from_secs(10), Box::pin(tick.run(&state)))
            .await
            .expect("automatic resume settles");
        state.acp_supervisor.flush_events();
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(store.test_claimed_startup_append_attempts(), attempts + 2);
        let rows = store.replay_from(id, 0).unwrap();
        assert!(
            matches!(rows.as_slice(), [detail_row, primary]
                if matches!(detail_row.event.as_ref(), Event::IncompatibleAgent { detail: stored } if stored == &detail)
                && matches!(primary.event.as_ref(), Event::AgentStartupError { cause: None, .. })
            ),
            "{rows:?}"
        );
        assert_eq!(
            state.acp_control_cache.start_error(id),
            Some(StartError {
                kind: "incompatible_agent_version".into(),
                message: detail.user_message(),
                hint: Some(install.into()),
            }),
            "the retried bare diagnostic must not replace the Plugin's incompatibility detail"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn queue_drain_ignores_background_work_but_preserves_foreground_barriers() {
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        use crate::server::task_transcript_server_tests::resource_test_support::append;
        use crate::server::test_support;

        with_managed(|scope| Box::pin(async move {
            for (name, text, drains) in [
                ("task", "follow up", true),
                ("agent", "follow up", true),
                ("main", "follow up", false),
                ("notification", "follow up", false),
                ("cancel", "follow up", false),
                ("compact", "follow up", false),
                ("clear", "/clear", false),
            ] {
                // Gemini leaves transcript tailing to AoE; Codex advertises ACP subagents.
                let agent = if name == "agent" { "gemini" } else { "claude" };
                let mut live = test_support::managed_control_session(
                    scope, name, agent, None,
                ).await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let row = state.instances.read().await.iter()
                    .find(|row| row.id == id).unwrap().clone();
                let task_transcript = if name != "agent" {
                let binding = live.client.actual().native_store.as_ref()
                    .filter(|binding| binding.agent == "claude" && binding.filesystem == "host")
                    .expect("the actual original owns its Claude resource store").clone();
                let store_root = binding.stores.first().unwrap();
                let task_transcript = store_root.join("projects")
                    .join(crate::session::capture::encode_claude_project_path(&row.project_path))
                    .join(format!("{}.jsonl", live.sid));
                std::fs::create_dir_all(task_transcript.parent().unwrap()).unwrap();
                std::fs::write(&task_transcript, "").unwrap();
                    Some(task_transcript)
                } else {
                    None
                };
                let output = scope.tempdir();
                let agent_transcript = output.path().join("agent.jsonl");
                std::fs::write(&agent_transcript, "").unwrap();
                let request = live.start_prompt("go").await;
                let allocation = live.start_background(name == "agent", &agent_transcript).await;
                assert!(state.acp_event_store.replay_from(&id, 0).unwrap().iter().any(|stored| {
                    stored.metadata.resource_ref == Some(allocation)
                        && stored.metadata.resource_witness.as_ref()
                            .is_some_and(|witness| witness.allocation == allocation)
                }), "{name}: background work is a real first-I/O allocation, not history");
                if !matches!(name, "main" | "cancel") {
                    live.finish_prompt(&request, None).await;
                    let control = live.wait_control(|control| !control.turn_active).await;
                    assert!(control.has_active_background_agent(), "{name}");
                    assert_eq!(control.sidebar_status(), crate::session::Status::Running,
                        "the display remains busy for the actual background allocation");
                }
                if name == "notification" {
                    let run = uuid::Uuid::new_v4();
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                        "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc"}
                    })).await;
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":live.sid,"update":{
                                "sessionUpdate":"agent_message_chunk",
                                "content":{"type":"text","text":"result"}
                            }
                        }
                    })).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !matches!(live.client.next_event().await.expect("actual own output"),
                            Event::AgentMessageChunk { text, .. } if text == "result") {}
                    }).await.unwrap();
                    let control = live.wait_control(|control| control.native_autonomous_active).await;
                    assert_eq!(control.sidebar_status(), crate::session::Status::Running);
                }
                if name == "cancel" {
                    live.client.cancel_prompt(None).await.unwrap();
                    live.wait_control(|control| control.cancelling).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !live.native.requests().iter().any(|method| method == "session/cancel") {
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("the actual original received cancel");
                }
                if name == "compact" {
                    let run = uuid::Uuid::new_v4();
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                        "params":{"version":1,"sessionId":live.sid,"runId":run,
                            "source":"scheduled_continuation"}
                    })).await;
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":live.sid,"update":{
                                "sessionUpdate":"compaction_update",
                                "compactionId":"queue-background-compact", "status":"in_progress"
                            }
                        }
                    })).await;
                    live.wait_control(|control| control.compacting).await;
                }
                // Preserve the original test's busy display input. Native control and
                // readiness continue to come only from this original's real events.
                state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap()
                    .status = crate::session::Status::Running;
                let prompt_count = || live.native.requests().iter()
                    .filter(|method| method.as_str() == "session/prompt").count();
                let before = prompt_count();
                state.session_service.enqueue_prompt(
                    &id, "q".into(), text.into(), Vec::new(), None, crate::server::session_service::QueueSender::default(),
                ).await.unwrap();
                if drains {
                    drain_queued_prompts(&state).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !state.session_service.queued_prompts_snapshot(&id).await.is_empty() {
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("reconciler must deliver while background work runs");
                    let delivered = live.next_prompt().await;
                    assert_eq!(delivered["params"]["prompt"][0]["text"], text, "{name}");
                } else {
                    // Await the real delivery path before asserting non-delivery.
                    state.session_service.drain_queued_prompts_once(&id).await;
                    assert_eq!(state.session_service.queued_prompts_snapshot(&id).await.len(), 1, "{name}");
                }
                let after = live.native.requests().iter()
                    .filter(|method| method.as_str() == "session/prompt").count();
                assert_eq!(after - before, usize::from(drains), "{name}");
                if name == "clear" {
                    // End the same actual task through its original transcript. Its
                    // real tailer publishes the matching resource_ref terminal.
                    let line = serde_json::json!({
                        "type":"queue-operation", "operation":"enqueue",
                        "timestamp":crate::time::Timestamp::now().to_rfc3339(),
                        "content":"<task-notification>\n<task-id>task</task-id>\n<tool-use-id>tool-background</tool-use-id>\n<status>completed</status>\n</task-notification>"
                    });
                    // FSEvents can defer write notifications until the writer closes.
                    append(task_transcript.as_ref().unwrap(), &format!("{line}\n"));
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let event = live.client.next_event().await.expect("original task observer");
                            if let Event::BackgroundTaskFinished { task_id, ended_at, .. } = event {
                                if task_id != "task" {
                                    continue;
                                }
                                assert!(ended_at.is_some(), "the original tailer observed completion");
                                assert!(state.acp_event_store.replay_from(&id, 0).unwrap().iter().any(|stored| {
                                    stored.metadata.resource_ref == Some(allocation)
                                        && matches!(stored.event.as_ref(), Event::BackgroundTaskFinished { task_id, .. }
                                            if task_id == "task")
                                }));
                                break;
                            }
                        }
                    }).await.expect("the original allocation's tailer publishes its actual end");
                    live.wait_control(|control| !control.has_active_background_agent()).await;
                    let resets_before = live.native.requests().iter()
                        .filter(|method| method.as_str() == "session/new").count();
                    state.session_service.drain_queued_prompts_once(&id).await;
                    assert!(state.session_service.queued_prompts_snapshot(&id).await.is_empty());
                    let resets_after = live.native.requests().iter()
                        .filter(|method| method.as_str() == "session/new").count();
                    assert_eq!(resets_after, resets_before + 1,
                        "the queued /clear issues one genuine Native reset");
                }
                live.client.shutdown().await.unwrap();
            }
        })).await;
    }

    /// Wake-on-drain: a dormant session with a queue must be woken, or its
    /// queue sits behind a worker the resume pass never respawns.
    #[tokio::test]
    #[serial_test::serial]
    async fn drain_queued_prompts_wakes_a_dormant_session_with_a_queue() {
        dormant_queue_wakes_and_loads_retained_session(false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn due_schedule_loads_a_dormant_session_after_a_failed_prompt() {
        dormant_queue_wakes_and_loads_retained_session(true).await;
    }

    async fn dormant_queue_wakes_and_loads_retained_session(scheduled: bool) {
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        use crate::server::session_service::ScheduledPromptAction;
        use crate::server::test_support;

        with_managed(|scope| {
            Box::pin(async move {
                crate::session::config::update_config(|config| {
                    config.acp.auto_stop_idle_secs = 60;
                })
                .unwrap();
                test_support::refresh_canonical_metadata_for_test(&scope.state).await;
                let mut original = test_support::managed_control_session(
                    scope,
                    "queue-drain-wake",
                    "claude",
                    None,
                )
                .await;
                let id = original.id().to_owned();
                let state = original.state.clone();
                let sid = original.sid.clone();
                let old_turn = original.start_prompt("old work must not replay").await;
                original
                    .finish_prompt(&old_turn, scheduled.then_some("prompt_failed"))
                    .await;
                original.save_claude_transcript();
                original.make_quota_due();
                original.client.lease.test_backdate_idle_baseline(
                    (crate::time::Timestamp::now() - crate::time::Duration::hours(1)).as_millis(),
                );
                idle::reap_idle_workers(&state).await;
                assert!(!state.acp_supervisor.is_running(&id).await);
                let storage = crate::session::Storage::open_reference("test").unwrap();
                for row in [
                    state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .clone(),
                    storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap(),
                ] {
                    assert!(
                        row.is_idle_dormant(),
                        "real idle retirement precedes queued input"
                    );
                    row.require_resolved_acp_selection().unwrap();
                    assert_eq!(row.acp_session_id.as_deref(), Some(sid.as_str()));
                }
                original.client.shutdown().await.unwrap();
                let text = "new explicit queued input";
                let queued = if scheduled {
                    let control = state.session_service.fold_control_state(&id).await.unwrap();
                    assert_eq!(
                        control.sidebar_phase,
                        crate::acp::state::SidebarPhase::PromptFailed
                    );
                    assert!(!control.connection_ready && control.connection_unavailable.is_none());
                    state
                        .session_service
                        .update_scheduled_prompt(
                            &id,
                            ScheduledPromptAction::Create {
                                id: "schedule-after-failed-prompt".into(),
                                text: text.into(),
                                due_at: Some(crate::time::Timestamp::now()),
                                retry: false,
                            },
                        )
                        .await
                        .unwrap();
                    None
                } else {
                    let _submission = state.session_service.prompt_submission(&id).await;
                    Some(
                        state
                            .session_service
                            .enqueue_prompt(
                                &id,
                                "queue-after-native-idle".into(),
                                text.into(),
                                Vec::new(),
                                None,
                                crate::server::session_service::QueueSender::default(),
                            )
                            .await
                            .unwrap(),
                    )
                };
                let row = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                assert!(
                    row.is_idle_dormant(),
                    "saving intent does not wake the worker"
                );
                if let Some(queued) = queued {
                    assert_eq!(row.queued_prompts, vec![queued]);
                } else {
                    assert_eq!(row.scheduled_prompts.len(), 1);
                    assert!(!row.scheduled_prompts[0].delivery_started);
                }
                let expected_sid = sid.clone();
                let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(
                    std::path::PathBuf::from(&row.project_path),
                    "claude",
                    "claude",
                    move |request| match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc":"2.0","id":request["id"],
                            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}
                        })),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], expected_sid);
                            Some(
                                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                            )
                        }
                        "session/prompt" => {
                            sent.send(request.clone()).unwrap();
                            None
                        }
                        "session/cancel" => None,
                        other => {
                            panic!("queued input must load the original conversation: {other}")
                        }
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                if scheduled {
                    drain_scheduled_prompts(&state).await;
                    test_support::drain_runtime_work_for_test(&state).await;
                } else {
                    drain_queued_prompts(&state).await;
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .is_idle_dormant()
                        {
                            tokio::task::yield_now().await;
                        }
                        // The mirror holds this lock from the memory change through its disk write.
                        drop(
                            state
                                .session_service
                                .persist_lock(&id)
                                .await
                                .lock_owned()
                                .await,
                        );
                    })
                    .await
                    .expect("qualified dormant Native wakes for new queued input");
                }
                let woken = storage
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert!(!woken.is_idle_dormant(), "wake is durable before resume");
                assert_eq!(woken.queued_prompts, row.queued_prompts);
                assert_eq!(woken.scheduled_prompts, row.scheduled_prompts);
                assert_eq!(
                    state.acp_supervisor.worker_state(&id).await,
                    AcpWorkerState::Absent,
                    "wake leaves the exact load to the resume pass"
                );
                let mut tick = test_fixtures::Tick::default();
                tick.run(&state).await;
                let mut resumed = scope.observe_external_resume(id.clone(), events).await;
                resumed.ready().await;
                if scheduled {
                    drain_scheduled_prompts(&state).await;
                } else {
                    drain_queued_prompts(&state).await;
                }
                let request = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
                    .await
                    .expect("queued input reaches the actual resumed Native")
                    .unwrap();
                assert_eq!(request["params"]["sessionId"], sid);
                assert_eq!(request["params"]["prompt"][0]["text"], text);
                native
                    .send(serde_json::json!({
                        "jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}
                    }))
                    .await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if matches!(
                            resumed.next_event().await.unwrap(),
                            Event::Stopped { reason, .. } if reason == "prompt_complete"
                        ) {
                            break;
                        }
                    }
                    loop {
                        let rows = state.instances.read().await;
                        let row = rows.iter().find(|row| row.id == id).unwrap();
                        if row.queued_prompts.is_empty() && row.scheduled_prompts.is_empty() {
                            break;
                        }
                        drop(rows);
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("actual completion and queue retirement settle");
                tick.run(&state).await;
                if scheduled {
                    state.session_service.drain_scheduled_prompt(&id).await;
                } else {
                    state.session_service.drain_queued_prompts_once(&id).await;
                }
                let methods = native.requests();
                for method in ["initialize", "session/load", "session/prompt"] {
                    assert_eq!(
                        methods.iter().filter(|got| got.as_str() == method).count(),
                        1
                    );
                }
                assert!(!methods.iter().any(|method| method == "session/new"));
                assert!(prompts.try_recv().is_err());
                assert_eq!(
                    original
                        .native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/prompt")
                        .count(),
                    1,
                    "the prior original turn is not replayed"
                );
                assert!(!tick.parked.contains(&id));
                let settled = storage
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert!(settled.queued_prompts.is_empty());
                assert!(settled.scheduled_prompts.is_empty());
            })
        })
        .await;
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
            (inside.as_str(), true),
            (store.as_str(), false),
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
            let expected = StartupCause::SandboxConfigUnreadable {
                path: path.into(),
                repair: None,
            };
            let newest = || {
                state.acp_supervisor.flush_events();
                let Some((message, _, cause)) = state.acp_event_store.unassigned_startup_error(id)
                else {
                    return Some("missing startup error".into());
                };
                let named = message.contains(path) && message.contains("Permission denied");
                (!(named && cause.as_ref() == Some(&expected)))
                    .then(|| format!("{message:?} cause {cause:?}"))
            };

            let mut tick = Tick::default();
            tick.run(&state).await;
            failures.extend(newest().map(|error| format!("{folder}: {error}")));
            if parks {
                let store = &state.acp_event_store;
                assert_eq!(store.rate_limit_park_snapshot(id).unwrap().1, Known(None));
                assert_eq!(open_turn_kinds(store, id).unwrap(), Known((false, false)));
                assert_eq!(store.holds_live_work(id).unwrap(), Known(false));
                // Preparation reports the error before there is a worker to requeue.
                // Re-arm through the usual requeue signal without resetting the budget.
                for _ in 0..RECONCILER_MAX_RESPAWNS_IN_WINDOW {
                    state.acp_supervisor.note_startup_requeue(id);
                    tick.run(&state).await;
                }
                assert!(tick.parked.contains(id), "the respawn budget parks it");
                failures.extend(newest().map(|error| format!("{folder} after the park: {error}")));
                assert_eq!(
                    startup_errors(&state, id),
                    RECONCILER_MAX_RESPAWNS_IN_WINDOW,
                    "each allowed attempt reports the preparation failure, and parking adds no error"
                );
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
            tick.respawn_history.insert(id.into(), spent);

            let (gate, read) = RevertGate::arm(&format!("{id}#park"));
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(tick.run(&state), async {
                    read.await
                        .expect("park notice reached the gate after its read");
                    state.acp_supervisor.publish_launch_error(
                        id,
                        "blocked".into(),
                        Some(cause.clone()),
                        false,
                    );
                    gate.release();
                });
            })
            .await
            .expect("park and the racing startup error settle");

            assert!(tick.parked.contains(id));
            state.acp_supervisor.flush_events();
            let replay = state.acp_event_store.replay_from(id, 0).unwrap();
            let mut errors = replay
                .iter()
                .filter_map(|stored| match stored.event.as_ref() {
                    Event::AgentStartupError { message, cause, .. } => {
                        Some((message.as_str(), cause.as_ref()))
                    }
                    _ => None,
                });
            assert_eq!(errors.next(), Some(("blocked", Some(&cause))));
            assert_eq!(
                errors.next(),
                None,
                "no park notice replaced the newer error"
            );
        }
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
    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_shutdown_finishes_a_reserved_queue_handoff() {
        for scheduled in [false, true] {
            shutdown_finishes_handoff(scheduled).await;
        }
    }

    fn live_queue_runner(id: &str) -> std::os::unix::net::UnixListener {
        use crate::process::worker_registry as registry;

        let socket = registry::socket_path_for(id).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(
            crate::process::worker::control_socket_sibling(&socket),
        )
        .unwrap();
        let mut record =
            crate::acp::supervisor::test_support::worker_record(id, std::process::id(), socket);
        record.agent_key = "claude".into();
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        registry::save(&record).unwrap();
        assert!(matches!(registry::control_admission(id), Ok(Some(_))));
        listener
    }

    async fn shutdown_finishes_handoff(scheduled: bool) {
        use crate::acp::dispatch::PromptReceipt;
        use crate::server::session_service::PromptAdmission;
        use crate::session::{Instance, Status, Storage, View};

        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = "queue-handoff-shutdown";
        let queued = test_fixtures::queued_prompt();
        let prompt_id = queued.id.clone();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("queue", project.path().to_str().unwrap());
        row.id = id.into();
        row.tool = "claude".into();
        row.runtime = View::Structured;
        row.status = Status::Idle;
        row.acp_session_id = Some(format!("acp-{id}"));
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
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
        let row = state.instances.read().await[0].clone();
        let commands = state
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&row)
            .await;
        let _live = live_queue_runner(id);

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

    #[cfg(unix)]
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
            let charged = tick.respawn_history.get(id).map_or(0, Vec::len);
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

        let id = "sess-explicit-start";
        let (_home, state, _project) = test_fixtures::test_state(id);
        let stopped = {
            let mut instances = state.instances.write().await;
            instances[0].status = Status::Stopped;
            crate::server::test_support::select_retained_for_test(&mut instances[0]);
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
        {
            let instances = state.instances.read().await;
            assert_eq!(
                instances[0].lifecycle_generation,
                stopped.lifecycle_generation
            );
            assert_eq!(instances[0].resume_intent, stopped.resume_intent);
            assert_eq!(instances[0].acp_establishment, stopped.acp_establishment);
        }
        let persisted = crate::session::Storage::new_unwatched(&stopped.source_profile)
            .unwrap()
            .load_instances_complete()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(persisted.lifecycle_generation, stopped.lifecycle_generation);
        assert_eq!(persisted.resume_intent, stopped.resume_intent);
        assert_eq!(persisted.acp_establishment, stopped.acp_establishment);

        let mut publications = state.acp_events_tx.subscribe();
        let response = crate::server::api::sessions::start_session(
            State(Arc::clone(&state)),
            Path(id.to_string()),
            Default::default(),
            None,
            Ok(None),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        tick.run(&state).await;
        let startup = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame = publications
                    .recv()
                    .await
                    .expect("actual startup publication");
                if frame.session_id == id
                    && matches!(frame.event.as_ref(), Event::AgentStartupError { .. })
                {
                    break frame;
                }
            }
        })
        .await
        .expect("the explicit background attempt reports its real startup failure");
        let Event::AgentStartupError { message, .. } = startup.event.as_ref() else {
            unreachable!("selected the actual startup failure");
        };
        let expected_error = crate::acp::supervisor::SupervisorError::UnknownAgent(
            stopped
                .agent_name
                .clone()
                .expect("the fixture selects an unknown agent"),
        )
        .to_string();
        assert!(
            message.contains(&expected_error),
            "explicit start must reach agent resolution, not a selection refusal: {message}"
        );
        assert_eq!(
            test_fixtures::startup_errors(&state, id),
            1,
            "explicit start must retry the fake agent without a queued prompt"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while state.acp_supervisor.worker_state(id).await != AcpWorkerState::Absent {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the explicit construction settles before checking the no-loop tick");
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
            .unwrap()
            .into_iter()
            .filter(|stored| {
                matches!(stored.event.as_ref(), crate::acp::Event::AgentStartupError { message, .. } if message == text)
            })
            .count()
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

    #[tokio::test]
    #[serial_test::serial]
    async fn a_resume_reservation_is_not_drained_as_a_live_worker() {
        use crate::acp::supervisor::ResumeKind;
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
        assert!(outcome.is_some());
        assert!(state.acp_supervisor.is_running("s-res").await);
        let instances = state.instances.read().await;
        let inst = instances.iter().find(|i| i.id == "s-res").unwrap();
        assert!(is_resumable(inst) && inst.pending_initial_turn.is_some());
        drop(instances);
        assert!(pending_turn_drain_ids(&state).await.is_empty());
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
            .replay_from(id, 0).unwrap()
            .into_iter()
            .filter(|stored| {
                matches!(stored.event.as_ref(), crate::acp::Event::AgentStartupError { message, .. } if *message == login_message)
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
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::AgentStartupError { message, .. } => Some(message.clone()),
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

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn sandboxed_create_retries_its_first_launch_after_login() {
        crate::server::test_support::run_with_large_stack(|| async {
            use crate::acp::establishment::{AcpEstablishment, EstablishmentTarget};
            use crate::server::test_support as support;
            use crate::session::{test_support as session_support, Storage};
            use axum::extract::{Query, State};
            use axum::response::IntoResponse;
            use axum::Json;

            let home = session_support::isolate_app_dir();
            let (_runtime_root, _runtime) =
                crate::server::acp_sandbox::test_support::construction_runtime();
            let _adapter = session_support::stub_claude_adapter_on_agent_path();
            let _unset = session_support::EnvGuard::unset(&[
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
            ]);
            let app = crate::session::get_app_dir().unwrap();
            crate::session::purge_owners::initialize(&app).unwrap();
            crate::tmux::tool_retirement::initialize(&app).unwrap();
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })
            .unwrap();
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.shared_credential =
                    crate::session::config::SharedCredentialMode::SeparateLogin;
            })
            .unwrap();
            let shared = home.path().join(".claude/sandbox-v2/.credentials.json");
            std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
            std::fs::write(&shared, "{}").unwrap();
            std::fs::write(home.path().join(".claude/settings.json"), "{}").unwrap();

            let profile = "test";
            support::seed_instances_on_disk_for_test(profile, Vec::new());
            let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, id| {
                let storage =
                    Storage::open_unwatched(config.source_profile.as_deref().unwrap()).unwrap();
                let row = storage
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id.0)
                    .unwrap();
                let attempt = row
                    .acp_establishment
                    .as_ref()
                    .and_then(AcpEstablishment::attempt)
                    .unwrap();
                started.send(attempt.id).unwrap();
                Box::pin(async {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "fixture ended after constructor admission".into(),
                    ))
                })
            });
            let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let project = tempfile::tempdir().unwrap();
            let body = serde_json::from_value(serde_json::json!({
                "title": "Login hold on create",
                "path": project.path(), "tool": "claude",
                "view": "structured", "profile": profile,
                "sandbox": true, "sandbox_image": "test:latest",
            }))
            .unwrap();
            let response = crate::server::api::sessions::create_session(
                State(state.clone()),
                Query(crate::server::api::sessions::CreateSessionQuery { wait: None }),
                None,
                None,
                None,
                axum::http::HeaderMap::new(),
                Ok(Json(body)),
            )
            .await
            .into_response();
            let status = response.status();
            if !status.is_success() {
                let body = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                panic!(
                    "create failed: {status}: {}",
                    String::from_utf8_lossy(&body)
                );
            }
            support::drain_runtime_work_for_test(&state).await;

            let storage = Storage::open_unwatched(profile).unwrap();
            let row = storage.load().unwrap().pop().unwrap();
            let id = &row.id;
            let login = &state.session_service.sandbox_login;
            assert_eq!(
                login.held_origin(id),
                Some(crate::server::sandbox_login::LaunchOrigin::Interactive)
            );
            assert!(starts.try_recv().is_err(), "constructor ran before login");
            assert!(
                row.ready_acp_creation(),
                "login refusal kept the attempt admitted"
            );
            let attempt = row
                .acp_establishment
                .as_ref()
                .and_then(AcpEstablishment::attempt)
                .unwrap();
            assert_eq!(attempt.target, EstablishmentTarget::New);

            session_support::write_fake_shared_credential(&shared);
            Tick::default().run(&state).await;
            assert!(!login.is_held(id));
            assert_eq!(starts.try_recv().ok(), Some(attempt.id));
            assert!(
                starts.try_recv().is_err(),
                "first launch started more than once"
            );
            state.shutdown.cancel();
        });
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
        assert!(
            matches!(refused, Err(SendTurnError::LoginRequired(_))),
            "{}",
            refused
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default()
        );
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
        inst.acp_session_id = Some(format!("acp-{id}"));
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut inst);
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

        state.instances.write().await[0].status = crate::session::Status::Idle;
        let row = state.instances.read().await[0].clone();
        let commands = state
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&row)
            .await;
        let _live = live_queue_runner(id);
        service.drain_queued_prompts_once(id).await;
        assert!(service.queued_prompts_snapshot(id).await.is_empty());
        service.drain_queued_prompts_once(id).await;
        state.acp_supervisor.test_flush_worker_commands(id).await;
        assert_eq!(*commands.lock().unwrap(), ["prompt"]);
        let delivered: Vec<String> = state
            .acp_event_store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::UserPromptSent { text, .. } => Some(text.clone()),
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
        inst.acp_session_id = Some(format!("acp-{id}"));
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut inst);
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
                    tick.respawn_history.get(id).map_or(0, Vec::len),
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

                let held = match runtime_name {
                    "missing container" => matches!(refused, Err(SendTurnError::ContainerMissing)),
                    _ => matches!(refused, Err(SendTurnError::ControlStateUnavailable)),
                };
                let observed = (
                    held,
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
                        "{runtime_name}, plugin message, login_in_place={login_in_place}: (held, calls beyond inspection, newest cause) = {observed:?}; refusal: {}",
                        refused.as_ref().err().map(ToString::to_string).unwrap_or_default()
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
        // (id, name, queued, pinned, rate limited, removal logged)
        let rows = [
            ("s-queued-pinned", "queued, pinned", true, true, false, true),
            (
                "s-queued-unpinned",
                "queued, after a restart",
                true,
                false,
                false,
                true,
            ),
            (
                "s-quota-returned",
                "rate limited after the removal",
                false,
                true,
                true,
                true,
            ),
            (
                "s-quota-present",
                "rate limited, container never missing",
                false,
                true,
                true,
                false,
            ),
        ];
        let mut failures = Vec::new();
        for (id, name, queued, pinned, rate_limited, removal_logged) in rows {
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

            if rate_limited {
                // The pass acquires the guard before spawning the quota task.
                // Publication is durable before the task releases the guard.
                let _submission = tokio::time::timeout(
                    Duration::from_secs(10),
                    state.session_service.prompt_submission_for_session(id),
                )
                .await
                .expect("quota retry completes")
                .expect("session admits input");
                let resumed = state
                    .acp_event_store
                    .replay_from(id, 0)
                    .unwrap()
                    .iter()
                    .filter(|stored| {
                        matches!(
                            stored.event.as_ref(),
                            crate::acp::Event::RateLimitAutoResumed { .. }
                        )
                    })
                    .count();
                if resumed != 1 {
                    failures.push(format!("{name}: published {resumed} quota retries, want 1"));
                }
            }
            let charged = tick.respawn_history.get(id).map_or(0, Vec::len);
            let expected = usize::from(!rate_limited);
            if charged != expected {
                failures.push(format!(
                    "{name}: charged {charged} start attempts, want {expected}"
                ));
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
        assert!(tick.respawn_history.is_empty(), "and both still wait");
    }
}
