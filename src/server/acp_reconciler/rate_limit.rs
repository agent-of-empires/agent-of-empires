//! Opt-in rate-limit auto-resume (#1722) with a bounded redelivery budget (#3688).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::time::Timestamp;
use anyhow::Context as _;

use super::{is_resumable, query_store, resolve_per_profile, AppState};
use crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;

mod failover;
#[cfg(test)]
pub(crate) use failover::in_flight as failover_in_flight;
pub(crate) use failover::{
    account_key as launch_account, clear_served_accounts, first_free_account_blocking,
    note_failed_swap, pool_exhausted, preferred_account,
};
pub(crate) use failover::{pending_target as failover_target, Settings as FailoverSettings};

pub(super) const RATE_LIMIT_RESUME_INTERVAL: Duration = Duration::from_secs(15);

/// Added to the reported `resets_at` to absorb clock skew and adapter jitter.
const RATE_LIMIT_AUTO_RESUME_GRACE_SECS: u32 = 15;

/// Floor on the park window from when the limit was recorded, so a past
/// `resets_at` cannot drive a tight respawn loop.
const RATE_LIMIT_MIN_PARK_SECS: i64 = 30;

/// Base retry when no reset was reported (#3152), doubled per redelivery spent
/// so the five allowed redeliveries span 31 hours (#3688).
const RATE_LIMIT_UNKNOWN_RESET_RETRY_SECS: i64 = 3600;
const RATE_LIMIT_UNKNOWN_RESET_MAX_SHIFT: u32 = 4;

/// Redeliveries per rate-limit streak before the session parks on a terminal
/// stop. `EventStore::rate_limit_redelivery_streak` defines the streak.
const RATE_LIMIT_AUTO_RESUME_MAX_REDELIVERIES: i64 = 5;
pub(crate) const MAX_SCHEDULED_WAKE_FAILURES: i64 = 5;

/// The later of the reported reset plus grace and the minimum park floor.
fn rate_limit_resume_at(resets_at: Timestamp, recorded_at_ms: i64, grace_secs: u32) -> Timestamp {
    let resets_plus_grace = resets_at
        .checked_add(crate::time::Duration::seconds(i64::from(grace_secs)))
        .unwrap_or(Timestamp::MAX);
    match Timestamp::from_millis(recorded_at_ms)
        .map(|t| t + crate::time::Duration::seconds(RATE_LIMIT_MIN_PARK_SECS))
    {
        Some(floor) if floor > resets_plus_grace => floor,
        _ => resets_plus_grace,
    }
}

/// When a park's window is expected to end: the reported reset plus grace, else the
/// unknown-reset schedule for the redeliveries spent.
fn scheduled_resume_at(
    info: &crate::acp::state::RateLimitInfo,
    recorded_at_ms: i64,
    streak: i64,
) -> Timestamp {
    match info.resets_at {
        Some(resets_at) => {
            rate_limit_resume_at(resets_at, recorded_at_ms, RATE_LIMIT_AUTO_RESUME_GRACE_SECS)
        }
        None => rate_limit_unknown_reset_retry_at(recorded_at_ms, streak),
    }
}

fn rate_limit_unknown_reset_retry_at(recorded_at_ms: i64, redeliveries: i64) -> Timestamp {
    let shift = redeliveries.clamp(0, i64::from(RATE_LIMIT_UNKNOWN_RESET_MAX_SHIFT)) as u32;
    let retry_after = crate::time::Duration::seconds(
        RATE_LIMIT_UNKNOWN_RESET_RETRY_SECS.saturating_mul(1 << shift),
    );
    Timestamp::from_millis(recorded_at_ms).unwrap_or_else(Timestamp::now) + retry_after
}

fn newest_queued_at_ms(entries: &[crate::daemon::QueuedPromptEntry]) -> Option<i64> {
    entries
        .iter()
        .filter_map(|entry| Timestamp::parse_rfc3339(&entry.created_at).ok())
        .map(|queued_at| queued_at.as_millis())
        .max()
}

/// Whether any queued prompt was minted after the limit that interrupted the
/// turn, so one of them replaced the continuation. Checking every row and not
/// the next one is what honours a replacement queued behind a follow-up the
/// user typed before the limit; that shape costs the interrupted prompt
/// instead, and the alternative costs the user's freshest word.
///
/// An unknown limit never supersedes: the interrupted request is the older one
/// and losing it is final, since the first prompt the drain delivers retires
/// the park.
fn queue_supersedes(newest_at_ms: Option<i64>, limit_at_ms: Option<i64>) -> bool {
    matches!((newest_at_ms, limit_at_ms), (Some(queued), Some(limit)) if queued > limit)
}

/// Sent when a limit ended an agent-initiated turn, which has no prompt to redeliver.
const AGENT_TURN_CONTINUATION: &str = "continue";

/// What the continuation producer decided for one session (#4092).
#[must_use]
pub(crate) enum ContinuationOutcome {
    /// This call installed the interrupted prompt as the next turn. Licenses
    /// the automatic `RateLimitAutoResumed`, like [`Self::Stands`].
    Installed,
    /// The continuation is already in place, a handoff owns the session, or
    /// there was nothing to replay. Licenses the automatic
    /// `RateLimitAutoResumed`, which is the budget's arming step.
    Stands,
    /// A queued prompt owns the next turn, and any continuation an earlier
    /// cadence installed is cleared. That prompt has no other route to a
    /// worker, so the caller still frees the respawn, but no automatic
    /// breadcrumb.
    SupersededByQueue,
    /// The `Stopped` owed to the session is not stored yet, so the interrupted
    /// prompt cannot be derived. Nothing is installed and nothing licenses a
    /// breadcrumb: the park holds and a later pass retries.
    StopOwed,
    /// The interrupted turn could not be read, so an automatic resume must hold the park.
    ReadFailed,
}

/// Installs the rate-limit-interrupted prompt as the next turn so a resume
/// continues the work (#3028).
///
/// Takes the session's submission authority by value: a second claim by the
/// same task would deadlock on the mutex the caller already holds, and holding
/// it across the checks is what stops a turn-accepting surface from slipping
/// between them and the install (#4092).
///
/// Park liveness is not a supersession oracle here
/// ([`crate::acp::event_store::EventStore::rate_limit_park`]): a fresh worker
/// publishes `AcpSessionAssigned`, which retires its own park.
pub(crate) async fn install_rate_limit_continuation(
    state: &Arc<AppState>,
    id: &str,
    _submission: tokio::sync::OwnedMutexGuard<()>,
) -> ContinuationOutcome {
    // The interrupted prompt is read from the history the owed stop closes.
    if !state.acp_supervisor.settle_owed_stop(id).await {
        return ContinuationOutcome::StopOwed;
    }
    if state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && row.terminal_handoff.is_some())
    {
        return ContinuationOutcome::Stands;
    }
    let (text, attachments) = match interrupted_turn(state, id, false).await {
        Ok(Some(prompt)) => prompt,
        Ok(None) => return ContinuationOutcome::Stands,
        Err(error) => {
            tracing::warn!(target: "acp.supervisor", session = %id, %error, "could not read rate-limit continuation");
            return ContinuationOutcome::ReadFailed;
        }
    };
    #[cfg(test)]
    state.session_service.await_install_barrier(id).await;
    // A queued prompt publishes no event, so its row is the only record of a
    // supersession. Only the mint times leave the read guard: a row carries its
    // whole text, and copying that under the shared lock is not worth one
    // timestamp.
    let newest_at_ms = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return ContinuationOutcome::Stands;
        };
        newest_queued_at_ms(&inst.queued_prompts)
    };
    if newest_at_ms.is_some() {
        // `None` covers a pruned limit row and a failed probe alike, and
        // neither proves a supersession, so the continuation stands.
        let limit_at_ms = query_store(
            &state.acp_event_store,
            id,
            "rate-limit supersession",
            |s, id| {
                s.latest_rate_limit_event(id)
                    .map(|(_, recorded_at_ms)| recorded_at_ms)
            },
        )
        .await
        .flatten();
        if queue_supersedes(newest_at_ms, limit_at_ms) {
            // A continuation an earlier cadence installed is no longer next.
            // `/queue` never clears the slot the way `acp_prompt` does, so this
            // is where a newer word takes it back. Only while the resume pass
            // runs: it skips a session whose worker is already live, and that
            // one drains the continuation ahead of the queue.
            state.session_service.clear_pending_initial_turn(id).await;
            return ContinuationOutcome::SupersededByQueue;
        }
    }
    state
        .session_service
        .set_pending_initial_turn(id, text, attachments, crate::daemon::PromptOrigin::Aoe)
        .await;
    ContinuationOutcome::Installed
}

async fn interrupted_turn(
    state: &AppState,
    id: &str,
    before_replacement: bool,
) -> anyhow::Result<Option<(String, Vec<crate::daemon::PromptAttachmentRef>)>> {
    let store = &state.acp_event_store;
    let interrupted = query_store(store, id, "rate-limit continuation", move |s, id| {
        if before_replacement {
            s.restart_rate_limited_turn_prompt(id)
        } else {
            s.rate_limited_turn_prompt_checked(id)
        }
    })
    .await
    .context("could not read the interrupted prompt")??;
    if interrupted.is_some() {
        return Ok(interrupted);
    }
    let agent_turn = query_store(store, id, "rate-limit agent-turn continuation", |s, id| {
        s.rate_limit_interrupted_agent_turn_checked(id)
    })
    .await
    .context("could not read the interrupted agent turn")??;
    Ok(agent_turn.then(|| (AGENT_TURN_CONTINUATION.to_owned(), Vec::new())))
}

/// The caller holds launch and submission exclusion. Commit the next turn before
/// the replacement can assign its ACP session and supersede the park.
pub(crate) async fn prepare_restart_continuation(
    state: &AppState,
    id: &str,
    store: Arc<crate::server::session_store::NativeSessionStore>,
    cancellation: tokio_util::sync::CancellationToken,
    limit_at_ms: Option<i64>,
    installed: &mut Option<String>,
) -> anyhow::Result<()> {
    use crate::session::{LifecycleReservationError, PendingInitialTurn, SessionStore};

    let Some((mut text, mut attachments)) = interrupted_turn(state, id, true).await? else {
        return Ok(());
    };
    #[cfg(test)]
    state.session_service.await_install_barrier(id).await;
    let id = id.to_owned();
    let (turn_key, committed) = tokio::task::spawn_blocking(move || {
        let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&id)?;
        let mut turn_key = None;
        let committed = store.commit_metadata(&mut |rows, _| {
            anyhow::ensure!(
                !cancellation.is_cancelled(),
                LifecycleReservationError::Superseded
            );
            let row = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            if queue_supersedes(newest_queued_at_ms(&row.queued_prompts), limit_at_ms) {
                if row.pending_initial_turn.as_ref().is_some_and(|pending| {
                    pending.synthesized
                        && pending.text == text
                        && pending.attachments == attachments
                }) {
                    row.pending_initial_turn = None;
                }
            } else if row
                .pending_initial_turn
                .as_ref()
                .is_none_or(|pending| pending.synthesized && pending.error.is_some())
            {
                let turn = PendingInitialTurn::acp_restart_continuation(
                    std::mem::take(&mut text),
                    std::mem::take(&mut attachments),
                    limit_at_ms,
                );
                turn_key = Some(turn.id.clone());
                row.pending_initial_turn = Some(turn);
            }
            Ok(())
        });
        Ok::<_, anyhow::Error>((turn_key, committed))
    })
    .await??;
    *installed = turn_key;
    committed
}

/// A newer Stop may advance the generation; compensation pins the profile and exact turn instead.
pub(crate) async fn discard_restart_continuation(
    state: &Arc<AppState>,
    id: &str,
    store: Arc<crate::server::session_store::NativeSessionStore>,
    turn_id: String,
) -> anyhow::Result<()> {
    let exclusion =
        crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), id, true).await?;
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let _exclusion = exclusion;
        store.discard_acp_restart_turn(&id, &turn_id)
    })
    .await?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParkRelease {
    Ordinary,
    Scheduled,
}

/// Releases elapsed rate-limit parks and identifies launches made solely for a scheduled message.
pub(crate) async fn reap_rate_limit_resumes(
    state: &Arc<AppState>,
    attempted: &mut HashSet<String>,
    parked: &HashSet<String>,
) -> HashMap<String, ParkRelease> {
    reap_rate_limit_resumes_at(state, attempted, parked, Timestamp::now()).await
}

async fn reap_rate_limit_resumes_at(
    state: &Arc<AppState>,
    attempted: &mut HashSet<String>,
    parked: &HashSet<String>,
    now: Timestamp,
) -> HashMap<String, ParkRelease> {
    let mut released = HashMap::new();
    let candidates: Vec<crate::session::Instance> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                is_resumable(i)
                    && i.status != crate::session::Status::Stopped
                    && (attempted.contains(&i.id)
                        || crate::server::session_service::has_due_prompt(i, now))
            })
            .cloned()
            .collect()
    };
    // Only a workerless session is parked; a crash-loop park waits for a manual retry.
    let mut workerless = Vec::new();
    for candidate in candidates {
        if state.session_service.sandbox_login.is_held(&candidate.id) {
            continue;
        }
        if parked.contains(&candidate.id) {
            tracing::trace!(target: "acp.supervisor", session = %candidate.id, "rate-limit auto-resume: skipped, session is crash-loop parked");
        } else if !state.acp_supervisor.is_running(&candidate.id).await {
            workerless.push(candidate);
        }
    }
    if workerless.is_empty() {
        return released;
    }
    let settings_by_profile = resolve_per_profile(
        workerless.iter().map(|row| row.source_profile.clone()),
        |c| (c.acp.rate_limit_auto_resume, failover::Settings::of(c)),
    )
    .await;

    for row in workerless {
        let id = row.id.clone();
        let has_queued_prompts = !row.queued_prompts.is_empty();
        if crate::process::worker_registry::stop_requested(&id) {
            continue;
        }
        let skip = |reason: &str| {
            tracing::trace!(target: "acp.supervisor", session = %id, "rate-limit auto-resume: skipped, {reason}");
        };
        let (auto_resume, failover_settings) = settings_by_profile
            .get(&row.source_profile)
            .cloned()
            .unwrap_or_default();
        if failover_settings.enabled {
            failover::note_auth_failure(state, &row).await;
        }
        let Some(park) = query_store(
            &state.acp_event_store,
            &id,
            "rate-limit auto-resume",
            |s, id| s.rate_limit_park(id),
        )
        .await
        else {
            continue;
        };
        let Some(park) = park else {
            skip("session is not parked on a rate limit");
            continue;
        };
        let retry_after = park
            .last_resume_attempt_ms
            .and_then(Timestamp::from_millis)
            .map(|last| last + crate::time::Duration::seconds(RATE_LIMIT_MIN_PARK_SECS));
        let scheduled_due = park.scheduled_wake_failures < MAX_SCHEDULED_WAKE_FAILURES
            && crate::server::session_service::has_due_prompt(&row, now);
        let scheduled_retry_after = park
            .last_scheduled_wake_failure_ms
            .and_then(Timestamp::from_millis)
            .map(|last| last + crate::time::Duration::seconds(RATE_LIMIT_MIN_PARK_SECS));
        if park.cap_reached {
            if !auto_resume && !scheduled_due {
                skip("not enabled for this profile");
                continue;
            }
            // The held slot keeps the resume pass off; a queued prompt has no other route to a worker.
            if auto_resume && has_queued_prompts {
                tracing::info!(target: "acp.supervisor", session = %id, "rate-limit auto-resume: releasing the redelivery-cap park for a queued prompt");
                attempted.remove(&id);
                released.insert(id.clone(), ParkRelease::Ordinary);
            } else if scheduled_due
                && retry_after.is_none_or(|at| now >= at)
                && scheduled_retry_after.is_none_or(|at| now >= at)
                && release_for_due_schedule(state, &id, now, !auto_resume).await
            {
                attempted.remove(&id);
                released.insert(id.clone(), ParkRelease::Scheduled);
            } else {
                skip("redelivery cap park remains held");
            }
            continue;
        }
        // A pruned `RateLimit` row has no reset time and follows the unknown-reset schedule.
        // A stored status that names its date supplies its reset, read from when it was
        // recorded; a clock-only one keeps the timed schedule, since the write can follow it.
        let info = park
            .info
            .clone()
            .unwrap_or_else(crate::acp::state::RateLimitInfo::undated);
        let info = match Timestamp::from_millis(park.recorded_at_ms) {
            Some(recorded_at) => crate::acp::acp_client::refine_from_status(
                info,
                recorded_at,
                crate::acp::acp_client::Observation::Recorded,
            ),
            None => info,
        };
        let Some(streak) = query_store(
            &state.acp_event_store,
            &id,
            "rate-limit redelivery streak",
            |s, id| s.rate_limit_redelivery_streak(id),
        )
        .await
        else {
            continue;
        };
        // The account table serves the failover alone; with it off the schedule is unchanged.
        // `failover::wake_deadline` picks between the park's reset and the account's reports.
        let carried = info.resets_at.map(|reset| {
            rate_limit_resume_at(
                reset,
                park.recorded_at_ms,
                RATE_LIMIT_AUTO_RESUME_GRACE_SECS,
            )
        });
        // A reset copied from a report that named no window is generic evidence under a named
        // park: the park's window never had that reset, so it may only extend it.
        let generic = carried.filter(|_| {
            park.inherited_window.as_deref() == Some("rate_limit") && info.kind != "rate_limit"
        });
        let own = carried.filter(|_| generic.is_none());
        let account = if failover_settings.enabled {
            let view = failover::ParkView {
                kind: &info.kind,
                own_ms: own.map(|at| at.as_millis()),
                observed_at_ms: if generic.is_some() {
                    park.recorded_at_ms
                } else {
                    park.observed_at_ms
                },
                generic: generic.map(|at| crate::acp::event_store::WindowLimit {
                    kind: "rate_limit".into(),
                    until_ms: at.as_millis(),
                    estimated: false,
                    observed_at_ms: park.observed_at_ms,
                }),
            };
            failover::reported_wake(state, &row, &view).await
        } else {
            failover::Reported::default()
        };
        let wake = account.wake;
        let reported = wake.as_ref().filter(|w| !w.own);
        let scheduled_at = match (&reported, carried) {
            (Some(w), _) => Timestamp::from_millis(w.at_ms).or(carried),
            // A reset copied from a report that a newer one invalidated is no schedule; with no
            // such report (no account row yet) it stands.
            (None, carried) => carried.filter(|_| !account.generic_superseded),
        }
        .unwrap_or_else(|| rate_limit_unknown_reset_retry_at(park.recorded_at_ms, streak));
        // A park a swap or resume already touched belongs to the account it ran on then.
        let first_sight = park.last_resume_attempt_ms.is_none();
        // A session that moved off the account its park hit has nothing left to fail over.
        let on_parked_account = park
            .account
            .as_ref()
            .is_none_or(|account| failover::account_key(&row).as_ref() == Some(account));
        // The park's own reset is evidence for its window whichever wake was chosen: it is
        // recorded with its original observation, so a sibling's older report cannot overwrite
        // it and a generic report later corrected cannot take the window with it. Without a
        // reset of its own the park records an estimate, unless a report already stands. A reset
        // inherited from a window-less report is that window's evidence, recorded under it with
        // the source's observation and never as the park's own window.
        let evidence = match (own, generic, &reported) {
            (Some(own), _, _) => Some((info.clone(), own)),
            (None, Some(generic), _) => Some((
                crate::acp::state::RateLimitInfo {
                    kind: "rate_limit".into(),
                    ..info.clone()
                },
                generic,
            )),
            (None, None, None) => Some((info.clone(), scheduled_at)),
            _ => None,
        };
        if let Some((evidence, until)) =
            evidence.filter(|_| failover_settings.enabled && first_sight)
        {
            failover::record_limit(state, &row, &park, &evidence, until, park.observed_at_ms).await;
        }
        let Some(latest_seq) = query_store(
            &state.acp_event_store,
            &id,
            "rate-limit latest-seq",
            |s, id| s.highest_seq(id),
        )
        .await
        else {
            continue;
        };
        // Below the redelivery cap only: an entirely limited pool finds no target and
        // falls through to the timed resume, whose budget ends in the terminal park.
        if failover_settings.enabled
            && first_sight
            && on_parked_account
            && streak < RATE_LIMIT_AUTO_RESUME_MAX_REDELIVERIES
            && failover::maybe_fail_over(
                state,
                &row,
                &failover_settings.accounts,
                latest_seq,
                park.recorded_at_ms,
            )
            .await
        {
            skip("an account failover owns this park");
            continue;
        }
        if !auto_resume && !scheduled_due {
            skip("not enabled for this profile");
            continue;
        }
        // A resume that fired but got no worker retries on the minimum park window.
        let resume_at = retry_after.map_or(scheduled_at, |after| scheduled_at.max(after));
        if now < resume_at {
            skip("park window has not elapsed");
            continue;
        }
        if state.acp_supervisor.is_running(&id).await {
            skip("worker is already live");
            continue;
        }
        if scheduled_due && !auto_resume {
            if scheduled_retry_after.is_none_or(|at| now >= at)
                && release_for_due_schedule(state, &id, now, true).await
            {
                attempted.remove(&id);
                released.insert(id, ParkRelease::Scheduled);
            }
            continue;
        }
        if streak >= RATE_LIMIT_AUTO_RESUME_MAX_REDELIVERIES {
            // Do not clear the pending turn of an explicit spawn or restart.
            let instance_lock = state.instance_lock(&id).await;
            let Ok(_guard) = instance_lock.try_lock() else {
                continue;
            };
            if !state.acp_supervisor.restart_in_progress(&id)
                && state.acp_supervisor.publish_stopped_if_seq(
                    &id,
                    RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
                    latest_seq,
                )
            {
                state.session_service.clear_pending_initial_turn(&id).await;
                tracing::warn!(
                    target: "acp.supervisor",
                    session = %id,
                    redeliveries = streak,
                    max = RATE_LIMIT_AUTO_RESUME_MAX_REDELIVERIES,
                    "rate-limit auto-resume: redelivery cap reached; parking session with a terminal stop"
                );
            }
            continue;
        }
        // Contention is a refusal, not a queue: this is one sequential pass over
        // every session and must not stall behind a submission.
        let Some(submission) = state.session_service.try_prompt_submission(&id).await else {
            skip("a prompt submission owns the session");
            continue;
        };
        let outcome = install_rate_limit_continuation(state, &id, submission).await;
        match outcome {
            ContinuationOutcome::StopOwed => {
                skip("the stop owed to the session is not stored yet");
                continue;
            }
            ContinuationOutcome::ReadFailed => {
                skip("the interrupted turn cannot be read yet");
                continue;
            }
            ContinuationOutcome::Stands | ContinuationOutcome::Installed => {
                state
                    .acp_supervisor
                    .publish_rate_limit_auto_resumed(&id, resume_at, false);
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    resets_at = ?info.resets_at,
                    resume_at = %resume_at,
                    "rate-limit auto-resume: park window elapsed; respawning worker"
                );
            }
            ContinuationOutcome::SupersededByQueue => {
                tracing::info!(
                    target: "acp.supervisor",
                    session = %id,
                    "rate-limit auto-resume: a queued prompt superseded the interrupted prompt; respawning for the queue"
                );
            }
        }
        attempted.remove(&id);
        released.insert(id.clone(), ParkRelease::Ordinary);
    }
    released
}

async fn release_for_due_schedule(
    state: &Arc<AppState>,
    id: &str,
    now: Timestamp,
    defer_continuation: bool,
) -> bool {
    let Some(_submission) = state.session_service.try_prompt_submission(id).await else {
        return false;
    };
    let due = state.instances.read().await.iter().any(|inst| {
        inst.id == id
            && is_resumable(inst)
            && inst.status != crate::session::Status::Stopped
            && crate::server::session_service::has_due_prompt(inst, now)
    });
    if !due
        || crate::process::worker_registry::stop_requested(id)
        || !state.acp_supervisor.settle_owed_stop(id).await
    {
        return false;
    }
    !defer_continuation
        || state
            .session_service
            .defer_rate_limit_continuation(id)
            .await
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{
        enable_auto_resume, newest_startup_cause, queued_prompt, startup_errors, test_state, Tick,
    };
    use super::*;
    use crate::acp::Event;

    /// A session parked on an elapsed limit with `redeliveries` resume cycles
    /// behind it; events are backdated an hour. Its pending-turn slot is empty.
    async fn parked(
        id: &str,
        redeliveries: usize,
    ) -> (
        crate::session::test_support::AppDirGuard,
        Arc<AppState>,
        tempfile::TempDir,
    ) {
        parked_with_reset(
            id,
            redeliveries,
            Timestamp::now() - crate::time::Duration::hours(1),
        )
        .await
    }

    async fn parked_with_reset(
        id: &str,
        redeliveries: usize,
        resets_at: Timestamp,
    ) -> (
        crate::session::test_support::AppDirGuard,
        Arc<AppState>,
        tempfile::TempDir,
    ) {
        let (home, state, project) = test_state(id);
        enable_auto_resume(true);
        let store = &state.acp_event_store;
        let long_ago = Timestamp::now() - crate::time::Duration::hours(1);
        let rate_limit = || Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(resets_at),
                kind: "usage".into(),
            },
        };
        let prompt = || Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "run the nightly task".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let stopped = || Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        };
        let mut events = vec![prompt(), rate_limit(), stopped()];
        for _ in 0..redeliveries {
            events.push(Event::RateLimitAutoResumed {
                resets_at: long_ago,
                manual: false,
            });
            events.extend([prompt(), rate_limit(), stopped()]);
        }
        for (seq, event) in events.iter().enumerate() {
            store
                .record_at(id, seq as u64 + 1, event, long_ago.as_millis())
                .unwrap();
        }
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_string(), store.highest_seq(id))]);
        (home, state, project)
    }

    /// [`parked`] with the interrupted prompt already installed as the
    /// pending initial turn, modelling a resume that fired and left it behind.
    async fn parked_with_continuation(
        id: &str,
        redeliveries: usize,
    ) -> (
        crate::session::test_support::AppDirGuard,
        Arc<AppState>,
        tempfile::TempDir,
    ) {
        let (home, state, project) = parked(id, redeliveries).await;
        state
            .session_service
            .set_pending_initial_turn(
                id,
                "run the nightly task".into(),
                Vec::new(),
                crate::daemon::PromptOrigin::Unknown,
            )
            .await;
        (home, state, project)
    }

    /// The queued continuation's `synthesized` flag, or `None` when no turn
    /// is queued.
    async fn pending_turn(state: &AppState, id: &str) -> Option<bool> {
        state
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.pending_initial_turn.as_ref())
            .map(|t| t.synthesized)
    }

    fn latest_stop_reason(state: &AppState, id: &str) -> Option<String> {
        state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .rev()
            .find_map(|(_, e)| match e {
                Event::Stopped { reason, .. } => Some(reason),
                _ => None,
            })
    }

    async fn save_due_schedule(state: &AppState) {
        state.instances.write().await[0]
            .scheduled_prompts
            .push(crate::session::ScheduledPrompt {
                id: "follow-up".into(),
                text: "Start the next task".into(),
                due_at: Some(Timestamp::now()),
                delivery_started: false,
                delivery_attempt: None,
            });
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_due_schedule_resumes_after_reset_without_replaying_the_interrupted_turn() {
        let id = "scheduled-after-usage-limit";
        for reset_elapsed in [false, true] {
            let now = Timestamp::now();
            let reset = if reset_elapsed {
                now - crate::time::Duration::hours(1)
            } else {
                now + crate::time::Duration::hours(1)
            };
            let (_home, state, _project) = parked_with_reset(id, 0, reset).await;
            enable_auto_resume(false);
            save_due_schedule(&state).await;
            let mut attempted = HashSet::from([id.to_string()]);
            let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
            assert_eq!(released.contains_key(id), reset_elapsed);
            assert_eq!(attempted.contains(id), !reset_elapsed);
            assert_eq!(pending_turn(&state, id).await, None);
            assert_eq!(
                state
                    .session_service
                    .scheduled_prompts(id)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_due_schedule_leaves_a_dashboard_stopped_session_alone() {
        let id = "scheduled-dashboard-stop";
        let (_home, state, _project) = parked(id, 0).await;
        enable_auto_resume(false);
        save_due_schedule(&state).await;
        state.instances.write().await[0].status = crate::session::Status::Stopped;
        assert!(!crate::process::worker_registry::stop_requested(id));
        let mut tick = Tick::default();
        tick.attempted.insert(id.into());
        tick.run(&state).await;
        tick.run_with_rate_limit_pass_due(&state).await;
        let row = &state.instances.read().await[0];
        assert_eq!(row.status, crate::session::Status::Stopped);
        assert_eq!(startup_errors(&state, id), 0);
        assert_eq!(
            state
                .acp_event_store
                .rate_limit_park(id)
                .unwrap()
                .scheduled_wake_failures,
            0
        );
        assert_eq!(row.scheduled_prompts.len(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_due_schedule_backs_off_and_caps_failed_start_attempts() {
        let id = "scheduled-failed-start";
        let (_home, state, _project) = parked(id, 0).await;
        enable_auto_resume(false);
        save_due_schedule(&state).await;
        let mut tick = Tick::default();
        tick.attempted.insert(id.to_owned());
        let login = &state.session_service.sandbox_login;
        let blocked = crate::session::SandboxLoginRequired {
            tool: "claude".into(),
            credential: _project.path().join("login"),
            profile: None,
            command: None,
        };
        login.hold(
            id,
            crate::server::sandbox_login::LaunchOrigin::Unattended,
            &blocked,
        );
        state.acp_supervisor.publish_login_required(id, &blocked);
        let parked = HashSet::new();
        let later = Timestamp::now() + crate::time::Duration::minutes(10);
        assert!(
            reap_rate_limit_resumes_at(&state, &mut tick.attempted, &parked, later)
                .await
                .is_empty()
        );
        assert_eq!(
            state
                .acp_event_store
                .rate_limit_park(id)
                .unwrap()
                .scheduled_wake_failures,
            0
        );
        login.release(id);

        tick.run_with_rate_limit_pass_due(&state).await;
        assert_eq!(
            state
                .acp_event_store
                .rate_limit_park(id)
                .unwrap()
                .scheduled_wake_failures,
            1
        );
        let mut attempted = tick.attempted;
        for count in 2..=MAX_SCHEDULED_WAKE_FAILURES {
            let after_backoff = Timestamp::now() + crate::time::Duration::minutes(1);
            assert!(
                reap_rate_limit_resumes_at(&state, &mut attempted, &parked, after_backoff)
                    .await
                    .get(id)
                    == Some(&ParkRelease::Scheduled)
            );
            state
                .acp_supervisor
                .publish_launch_error(id, "adapter failed".into(), None, true);
            let park = state.acp_event_store.rate_limit_park(id).unwrap();
            assert_eq!(park.scheduled_wake_failures, count);
            assert!(park.last_scheduled_wake_failure_ms.is_some());
            attempted.insert(id.to_owned());
            assert!(reap_rate_limit_resumes(&state, &mut attempted, &parked)
                .await
                .is_empty());
        }
        let much_later = Timestamp::now() + crate::time::Duration::hours(1);
        assert!(
            reap_rate_limit_resumes_at(&state, &mut attempted, &parked, much_later)
                .await
                .is_empty()
        );
        assert_eq!(
            state
                .session_service
                .scheduled_prompts(id)
                .await
                .unwrap()
                .len(),
            1
        );
        enable_auto_resume(true);
        let releases =
            reap_rate_limit_resumes_at(&state, &mut attempted, &parked, much_later).await;
        assert_eq!(releases.get(id), Some(&ParkRelease::Ordinary));
        assert_eq!(pending_turn(&state, id).await, Some(true));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cancelling_a_released_schedule_keeps_the_interrupted_turn() {
        let id = "cancel-scheduled-wake";
        let (_home, state, _project) = parked_with_continuation(id, 0).await;
        enable_auto_resume(false);
        save_due_schedule(&state).await;
        let mut attempted = HashSet::from([id.to_owned()]);
        let parked = HashSet::new();
        let released = reap_rate_limit_resumes(&state, &mut attempted, &parked).await;
        assert_eq!(released.get(id), Some(&ParkRelease::Scheduled));
        state
            .session_service
            .update_scheduled_prompt(
                id,
                crate::server::session_service::ScheduledPromptAction::Cancel {
                    id: "follow-up".into(),
                },
            )
            .await
            .unwrap();
        let turn = state.instances.read().await[0]
            .pending_initial_turn
            .clone()
            .unwrap();
        assert_eq!(turn.text, "run the nightly task");
        assert!(!state.session_service.turn_is_deliverable(id, &turn));
        enable_auto_resume(true);
        attempted.insert(id.to_owned());
        assert_eq!(
            reap_rate_limit_resumes(&state, &mut attempted, &parked)
                .await
                .get(id),
            Some(&ParkRelease::Ordinary)
        );
        let restored = state.instances.read().await[0]
            .pending_initial_turn
            .clone()
            .unwrap();
        assert!(state.session_service.turn_is_deliverable(id, &restored));
        assert_eq!(restored.text, turn.text);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_sandbox_replacement_charges_the_scheduled_wake_budget() {
        use crate::session::test_support::{
            existing_container_runtime, sandbox_needing_login, unset_claude_auth_routes,
            write_fake_shared_credential,
        };

        let id = "scheduled-container-start";
        let (home, state, _project) = parked(id, 0).await;
        let _auth = unset_claude_auth_routes();
        enable_auto_resume(false);
        {
            let mut rows = state.instances.write().await;
            let shared = sandbox_needing_login(home.path(), &mut rows[0]);
            write_fake_shared_credential(&shared);
        }
        save_due_schedule(&state).await;
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        let (_runtime, calls) = existing_container_runtime(home.path(), "claude", false);
        let mut tick = Tick::default();
        tick.attempted.insert(id.into());
        tick.run_with_rate_limit_pass_due(&state).await;
        let log = std::fs::read_to_string(calls).unwrap_or_default();
        // This fixture's stopped container has a legacy store label. Its replacement fails at removal.
        assert!(log.lines().any(|line| line.starts_with("rm -v ")), "{log}");
        let park = state.acp_event_store.rate_limit_park(id).unwrap();
        assert_eq!(park.scheduled_wake_failures, 1, "{log}");
        assert!(park.last_scheduled_wake_failure_ms.is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_scheduled_wake_keeps_its_cause_and_charges_the_budget() {
        use crate::session::test_support::{sandbox_needing_login, unset_claude_auth_routes};

        let id = "scheduled-login-unsupported";
        let (home, state, _project) = parked(id, 0).await;
        let _auth = unset_claude_auth_routes();
        enable_auto_resume(false);
        sandbox_needing_login(home.path(), &mut state.instances.write().await[0]);
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        save_due_schedule(&state).await;
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        let mut tick = Tick::default();
        tick.attempted.insert(id.into());
        tick.run_with_rate_limit_pass_due(&state).await;
        assert_eq!(
            newest_startup_cause(&state, id),
            Some(crate::acp::state::StartupCause::SandboxLoginUnsupported)
        );
        let park = state.acp_event_store.rate_limit_park(id).unwrap();
        assert_eq!(park.scheduled_wake_failures, 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_scheduled_launch_is_reported_and_charged_once() {
        use crate::acp::{acp_client::AcpError, state::StartupCause};
        use crate::server::{acp_reconciler::test_fixtures, test_support as support};
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let id = "scheduled-launch-failure";
        let mut row = test_fixtures::structured_instance(id, project.path().to_str().unwrap());
        row.agent_name = Some("codex".into());
        let launcher: crate::acp::supervisor::Launcher = Arc::new(|_, _| {
            Box::pin(async {
                Err(AcpError::AgentCliMissing {
                    agent: "codex".into(),
                    message: "Install codex before starting this Session.".into(),
                })
            })
        });
        let state = support::build_test_app_state_with_launcher(vec![row], launcher);
        support::seed_native_rows_for_test(&state).await;
        test_fixtures::log_rate_limit_park(&state, id, false);
        enable_auto_resume(false);
        save_due_schedule(&state).await;
        let mut tick = Tick::default();
        tick.attempted.insert(id.into());
        tick.run_with_rate_limit_pass_due(&state).await;
        assert_eq!(startup_errors(&state, id), 1);
        assert_eq!(
            newest_startup_cause(&state, id),
            Some(StartupCause::AgentCliMissing {
                agent: "codex".into()
            })
        );
        assert_eq!(
            state
                .acp_event_store
                .rate_limit_park(id)
                .unwrap()
                .scheduled_wake_failures,
            1
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_due_schedule_waits_for_the_interrupted_turn_with_auto_resume_on() {
        let id = "scheduled-after-continuation";
        let (_home, state, _project) = parked(id, 0).await;
        save_due_schedule(&state).await;
        let mut attempted = HashSet::from([id.to_owned()]);
        assert!(
            reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new())
                .await
                .contains_key(id)
        );
        let row = state.instances.read().await[0].clone();
        let continuation = row.pending_initial_turn.unwrap();
        assert!(continuation.synthesized);
        assert_eq!(continuation.text, "run the nightly task");
        state.acp_supervisor.test_insert_worker(id).await;
        state.acp_supervisor.test_publish_worker_attached(id);
        state.session_service.drain_scheduled_prompt(id).await;
        let scheduled = state.session_service.scheduled_prompts(id).await.unwrap();
        assert_eq!(scheduled.len(), 1);
        assert!(!scheduled[0].delivery_started);
    }

    /// The resume loop holds a park even behind a newer startup error.
    #[tokio::test]
    #[serial_test::serial]
    async fn resume_loop_holds_a_parked_session_behind_a_startup_error() {
        let id = "sess-3514-hold";
        let (_home, state, _project) = parked_with_continuation(id, 0).await;
        enable_auto_resume(false);
        state
            .acp_supervisor
            .publish_startup_error(id, "spawn failed once".into());
        let errors_before = startup_errors(&state, id);

        let mut tick = Tick::default();
        tick.run(&state).await;

        assert!(tick.attempted.contains(id));
        assert_eq!(
            startup_errors(&state, id),
            errors_before,
            "no spawn was attempted"
        );
    }

    /// #3688: a cap park must release its `attempted` slot for an already
    /// queued prompt (nothing else would deliver it) and hold it otherwise.
    #[tokio::test]
    #[serial_test::serial]
    async fn cap_park_releases_attempted_for_a_prompt_already_on_the_queue() {
        for has_queue in [true, false] {
            let id = "sess-3688-cap-queue";
            let (_home, state, _project) = test_state(id);
            enable_auto_resume(true);
            assert!(state.acp_supervisor.publish_stopped_if_seq(
                id,
                RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
                0
            ));
            if has_queue {
                state.instances.write().await[0]
                    .queued_prompts
                    .push(queued_prompt());
            }

            let mut tick = Tick::default();
            tick.attempted.insert(id.to_string());
            reap_rate_limit_resumes(&state, &mut tick.attempted, &HashSet::new()).await;
            assert_eq!(
                !tick.attempted.contains(id),
                has_queue,
                "has_queue={has_queue}"
            );

            tick.run(&state).await;
            assert_eq!(
                startup_errors(&state, id) > 0,
                has_queue,
                "has_queue={has_queue}"
            );
        }
    }

    enum Setup {
        None,
        /// A publish landed between the probe and the CAS.
        CasAhead,
        /// A manual `/acp/spawn` holds the instance lock.
        LockHeld,
    }

    /// Below the cap the pass resumes; at the cap it publishes the terminal park
    /// and drops the continuation, unless the CAS refuses or the lock is contended.
    #[tokio::test]
    #[serial_test::serial]
    async fn rate_limit_reap_resumes_below_the_cap_and_parks_at_it() {
        let max = RATE_LIMIT_AUTO_RESUME_MAX_REDELIVERIES as usize;
        // (streak, setup, released, latest stop reason, queued continuation).
        // A kept continuation is daemon-queued, not user-typed, so it carries
        // `synthesized` and the transcript model skips a duplicate row (#4041).
        let cases = [
            (max - 1, Setup::None, true, "rate_limited", Some(true)),
            (
                max,
                Setup::None,
                false,
                RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
                None,
            ),
            (max, Setup::CasAhead, false, "rate_limited", Some(true)),
            (max, Setup::LockHeld, false, "rate_limited", Some(true)),
        ];
        for (streak, setup, released, reason, kept) in cases {
            let id = "sess-3688";
            let (_home, state, _project) = parked_with_continuation(id, streak).await;
            let lock = state.instance_lock(id).await;
            let _guard = match setup {
                Setup::None => None,
                Setup::CasAhead => {
                    let ahead = state.acp_event_store.highest_seq(id) + 1;
                    state.acp_supervisor.hydrate_seqs([(id.to_string(), ahead)]);
                    None
                }
                Setup::LockHeld => Some(lock.lock().await),
            };
            let mut attempted: HashSet<String> = [id.to_string()].into();

            tokio::time::timeout(
                Duration::from_secs(5),
                reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()),
            )
            .await
            .expect("a contended instance_lock must not block the tick");

            let case = format!("streak={streak}");
            assert_eq!(!attempted.contains(id), released, "{case}");
            assert_eq!(
                latest_stop_reason(&state, id).as_deref(),
                Some(reason),
                "{case}"
            );
            assert_eq!(pending_turn(&state, id).await, kept, "{case}");
        }
    }

    /// A limit that ended an agent-initiated turn has no prompt to redeliver, so
    /// the park resumes with a bare `continue` once its worker is gone (#4373).
    #[tokio::test]
    #[serial_test::serial]
    async fn agent_initiated_park_installs_a_continue_prompt() {
        let id = "sess-4373-continue";
        let (_home, state, _project) = test_state(id);
        enable_auto_resume(true);
        let long_ago = Timestamp::now() - crate::time::Duration::hours(1);
        let events = [
            Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            },
            Event::RateLimit {
                info: crate::acp::state::RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(long_ago),
                    kind: "usage".into(),
                },
            },
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            },
        ];
        for (seq, event) in events.iter().enumerate() {
            state
                .acp_event_store
                .record_at(id, seq as u64 + 1, event, long_ago.as_millis())
                .unwrap();
        }
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_string(), state.acp_event_store.highest_seq(id))]);

        let mut attempted: HashSet<String> = [id.to_string()].into();

        // A live worker keeps the park: the reaper must not resume over it.
        state.acp_supervisor.test_insert_worker(id).await;
        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(released.is_empty() && attempted.contains(id));
        assert_eq!(pending_turn(&state, id).await, None);
        assert_eq!(auto_resumed_breadcrumbs(&state, id), 0);

        state.acp_supervisor.test_remove_worker(id).await;
        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(released.contains_key(id) && !attempted.contains(id));
        let queued = state.instances.read().await[0]
            .pending_initial_turn
            .as_ref()
            .map(|t| (t.text.clone(), t.synthesized));
        assert_eq!(queued, Some((AGENT_TURN_CONTINUATION.to_string(), true)));
        assert_eq!(auto_resumed_breadcrumbs(&state, id), 1);
    }

    /// An owed `rate_limited` stop is stored before the continuation is chosen,
    /// and a failing write holds the park: no breadcrumb, no release, and no
    /// resume that would launch without the interrupted prompt (#6701).
    #[tokio::test]
    #[serial_test::serial]
    async fn an_owed_rate_limit_stop_is_stored_before_the_continuation_is_chosen() {
        let id = "sess-6701-owed-stop";
        let (_home, state, _project) = test_state(id);
        enable_auto_resume(true);
        let store = &state.acp_event_store;
        let long_ago = Timestamp::now() - crate::time::Duration::hours(1);
        let events = [
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "run the nightly task".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::RateLimit {
                info: crate::acp::state::RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(long_ago),
                    kind: "usage".into(),
                },
            },
        ];
        for (seq, event) in events.iter().enumerate() {
            store
                .record_at(id, seq as u64 + 1, event, long_ago.as_millis())
                .unwrap();
        }
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_string(), store.highest_seq(id))]);
        state.acp_supervisor.test_owe_stop(id, "rate_limited");
        store.test_set_writes_failing(true);
        let mut attempted: HashSet<String> = [id.to_string()].into();
        let none = HashSet::new();

        let released = reap_rate_limit_resumes(&state, &mut attempted, &none).await;
        assert!(released.is_empty());
        assert!(attempted.contains(id));
        assert_eq!(auto_resumed_breadcrumbs(&state, id), 0);
        assert_eq!(latest_stop_reason(&state, id), None);
        assert_eq!(pending_turn(&state, id).await, None);

        store.test_set_writes_failing(false);
        let released = reap_rate_limit_resumes(&state, &mut attempted, &none).await;
        assert!(released.contains_key(id));
        assert!(!attempted.contains(id));
        assert_eq!(pending_turn(&state, id).await, Some(true));
        let seq_of = |wanted: fn(&Event) -> bool| {
            store
                .replay_from(id, 0)
                .into_iter()
                .find(|(_, e)| wanted(e))
                .map(|(seq, _)| seq)
        };
        let stopped =
            seq_of(|e| matches!(e, Event::Stopped { reason, .. } if reason == "rate_limited"));
        let resumed = seq_of(|e| matches!(e, Event::RateLimitAutoResumed { .. }));
        assert!(
            stopped.is_some() && stopped < resumed,
            "{stopped:?} {resumed:?}"
        );
    }

    fn auto_resumed_breadcrumbs(state: &AppState, id: &str) -> usize {
        state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter(|(_, e)| matches!(e, Event::RateLimitAutoResumed { .. }))
            .count()
    }

    /// #4092: a queued prompt owns the next turn when at least one row was
    /// minted after the limit that interrupted it. A row queued while the
    /// interrupted turn was still running
    /// is a follow-up the user wants behind it, so the continuation is installed
    /// and its redelivery charged. A row minted after the park clears a
    /// continuation an earlier cadence installed, because `/queue` never clears
    /// the slot itself. The rows are seeded on the instance because the endpoint
    /// stamps the server's clock, which no test can place in the past.
    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_prompt_queued_after_the_park_supersedes_the_continuation() {
        // The `parked` fixture backdates the limit an hour, so these straddle it.
        let after = Timestamp::now();
        let before = Timestamp::now() - crate::time::Duration::hours(2);
        // (label, continuation installed, queued at, turn kept, breadcrumbs)
        let cases = [
            ("queued-after", false, after.to_rfc3339(), None, 0),
            (
                "installed-and-queued-after",
                true,
                after.to_rfc3339(),
                None,
                0,
            ),
            ("queued-before", false, before.to_rfc3339(), Some(true), 1),
            ("queued-at-unreadable", false, "t0".into(), Some(true), 1),
        ];
        for (label, installed, queued_at, kept, breadcrumbs) in cases {
            let id = format!("sess-4092-{label}");
            let (_home, state, _project) = parked(&id, 0).await;
            if installed {
                state
                    .session_service
                    .set_pending_initial_turn(
                        &id,
                        "run the nightly task".into(),
                        Vec::new(),
                        crate::daemon::PromptOrigin::Unknown,
                    )
                    .await;
            }
            state.instances.write().await[0].queued_prompts.push(
                crate::daemon::QueuedPromptEntry {
                    id: "q-1".into(),
                    seq: 0,
                    text: "manual prompt B".into(),
                    attachments: Vec::new(),
                    created_at: queued_at,
                    origin_device: None,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            );
            assert!(
                !state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .is_empty(),
                "{label}: the queue row must land, or the case asserts nothing"
            );
            assert!(
                state.acp_event_store.rate_limit_park(&id).is_some(),
                "{label}: a queued prompt must leave the park standing"
            );
            let mut attempted: HashSet<String> = [id.clone()].into();

            let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;

            assert_eq!(pending_turn(&state, &id).await, kept, "{label}");
            assert_eq!(
                auto_resumed_breadcrumbs(&state, &id),
                breadcrumbs,
                "{label}: a refused continuation must not spend a redelivery"
            );
            assert!(
                !attempted.contains(&id) && released.contains_key(&id),
                "{label}: the queued prompt has no other route to a worker"
            );
        }
    }

    /// #4092: a spawn's own worker publishes `AcpSessionAssigned`, which
    /// retires the park without any prompt having superseded anything, so the
    /// install must key on the interrupted prompt rather than on park liveness.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_manual_install_lands_after_its_own_worker_assigns_the_session() {
        let id = "sess-4092-assigned";
        let (_home, state, _project) = parked(id, 0).await;
        let next_seq = state.acp_event_store.highest_seq(id) + 1;
        state
            .acp_event_store
            .record_at(
                id,
                next_seq,
                &Event::AcpSessionAssigned {
                    acp_session_id: "sid-1".into(),
                },
                Timestamp::now().as_millis(),
            )
            .unwrap();
        assert!(
            state.acp_event_store.rate_limit_park(id).is_none(),
            "the assignment must retire the park, or the case asserts nothing"
        );

        let _outcome = install_rate_limit_continuation(
            &state,
            id,
            state.session_service.prompt_submission(id).await,
        )
        .await;

        assert_eq!(
            pending_turn(&state, id).await,
            Some(true),
            "the interrupted prompt is still the work to continue"
        );
    }

    /// Two accounts of one agent, failover on with `claude-b` in the pool, and the
    /// session's row on `claude-a`.
    async fn failover_session(
        id: &str,
        redeliveries: usize,
    ) -> (
        crate::session::test_support::AppDirGuard,
        Arc<AppState>,
        tempfile::TempDir,
        crate::tmux::status_rules::ProfileRegistryGuard,
    ) {
        let (home, state, project) = parked(id, redeliveries).await;
        let app = crate::session::get_app_dir().unwrap();
        std::fs::write(
            app.join("config.toml"),
            "[acp]\nrate_limit_auto_resume = true\nrate_limit_failover = true\n\
             rate_limit_failover_accounts = [\"claude-a\", \"claude-b\"]\n\
             [session.agent_detect_as]\nclaude-a = \"claude\"\nclaude-b = \"claude\"\nclaude-c = \"claude\"\n\
             [session.agent_config_dir]\nclaude-a = \"~/.claude-a\"\nclaude-b = \"~/.claude-b\"\n",
        )
        .unwrap();
        let profile = crate::session::config::effective_profile("default");
        let registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);
        {
            let mut rows = state.instances.write().await;
            rows[0].tool = "claude-a".into();
            rows[0].detect_as = "claude".into();
        }
        (home, state, project, registry)
    }

    fn account_key_of(tool: &str) -> String {
        failover::path_key(&dirs::home_dir().unwrap().join(format!(".{tool}")))
    }

    /// A pool name without its own `[session.agent_config_dir]` entry would resolve to the
    /// environment's or the default directory, an account the pool never named.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pool_account_needs_a_declared_config_directory() {
        let (_home, state, _project, _registry) = failover_session("sess-pool-declared", 0).await;
        let row = state.instances.read().await[0].clone();
        let pool = failover::resolve_pool(&row, &["claude-b".into(), "claude-c".into()]);
        assert_eq!(
            pool.iter().map(|a| a.tool.as_str()).collect::<Vec<_>>(),
            ["claude-b"],
            "claude-c declares no directory"
        );
    }

    /// While a swap runs, its launch can fail and leave the row naming the target before the
    /// rollback puts the old account back. A park seen in that window belongs to the old account:
    /// the reaper must not write its window under the target, whether it reads the row during the
    /// swap or holds a snapshot of it past the rollback.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_park_seen_mid_swap_never_lands_on_the_swap_target() {
        let id = "sess-failover-midswap";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let before = state.instances.read().await[0].clone();
        state.instances.write().await[0].tool = "claude-b".into();
        let target_snapshot = state.instances.read().await[0].clone();
        let key_b = account_key_of("claude-b");
        let weekly = crate::acp::state::RateLimitInfo {
            status: "limited".into(),
            resets_at: Some(Timestamp::now() + crate::time::Duration::days(7)),
            kind: "seven_day".into(),
        };
        let until = Timestamp::now() + crate::time::Duration::days(7);

        // The reaper pass runs while the claim is held and the row still names the target.
        let running = failover::hold_in_flight(id, "claude-b");
        let mut attempted: HashSet<String> = [id.to_string()].into();
        reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(
            state.acp_event_store.account_state(&key_b).is_none(),
            "nothing is recorded for the target during the swap"
        );

        // A snapshot taken then, used after the rollback restored the old account.
        state.instances.write().await[0].tool = before.tool.clone();
        drop(running);
        let park = state.acp_event_store.rate_limit_park(id).unwrap();
        failover::record_limit(&state, &target_snapshot, &park, &weekly, until, 1).await;
        assert!(
            state.acp_event_store.account_state(&key_b).is_none(),
            "a stale snapshot of the target cannot write the old account's window"
        );
        assert!(failover::reported_wake(
            &state,
            &target_snapshot,
            &failover::ParkView {
                kind: &weekly.kind,
                own_ms: None,
                observed_at_ms: 0,
                generic: None,
            }
        )
        .await
        .wake
        .is_none());
    }

    /// A wake or restart can move a parked session to another account before anything
    /// supersedes its park. The limit stays with the account the launch hit it on, and the
    /// session that left that account is not failed over again.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_limit_stays_with_the_account_that_hit_it() {
        let id = "sess-park-account";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let store = &state.acp_event_store;
        let key_a = account_key_of("claude-a");
        let week = Timestamp::now() + crate::time::Duration::days(7);
        let limit = Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(week),
                kind: "seven_day".into(),
            },
        };
        let seq = store.highest_seq(id) + 1;
        store
            .record_rate_limit(id, seq, &limit, None, Some(&key_a))
            .unwrap();
        store
            .record(
                id,
                seq + 1,
                &Event::Stopped {
                    reason: "rate_limited".into(),
                    initiator: None,
                },
            )
            .unwrap();
        state.instances.write().await[0].tool = "claude-b".into();

        let mut attempted: HashSet<String> = [id.to_string()].into();
        reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;

        assert!(
            store.account_state(&account_key_of("claude-b")).is_none(),
            "the limit is not the new account's"
        );
        assert!(
            store
                .account_state(&key_a)
                .and_then(|account| account.window("seven_day").map(|w| w.until_ms))
                .is_some_and(|until| until >= week.as_millis()),
            "the account that hit the limit keeps it"
        );
        assert_eq!(state.instances.read().await[0].tool, "claude-b");
    }

    /// A turn that reached the model on an account proves its recorded limit is over, and an
    /// older report replayed afterwards cannot bring the limit back. A turn a local command ended
    /// without the model proves nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_turn_served_by_a_limited_account_ends_its_limit() {
        let id = "sess-served-turn";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let store = &state.acp_event_store;
        let key = account_key_of("claude-a");
        let now_ms = Timestamp::now().as_millis();
        let week_ms = 7 * 24 * 3_600_000;
        store.record_account_limit(&key, now_ms + week_ms, "seven_day", now_ms - 60_000, false);
        store.record_account_limit(
            &key,
            now_ms + week_ms,
            "seven_day_opus",
            now_ms - 60_000,
            false,
        );
        let in_force = |store: &crate::acp::event_store::EventStore, kind: &str| {
            store
                .account_state(&key)
                .unwrap()
                .window(kind)
                .is_some_and(|window| window.until_ms > Timestamp::now().as_millis())
        };
        let limited = |store: &crate::acp::event_store::EventStore| in_force(store, "seven_day");
        let turn = |model: bool| {
            let mut events = vec![Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "/usage".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            }];
            if model {
                events.push(Event::AgentThoughtChunk {
                    text: "thinking".into(),
                    message_id: None,
                });
            }
            events.push(Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            });
            for event in events {
                let seq = store.highest_seq(id) + 1;
                store
                    .record_at(id, seq, &event, Timestamp::now().as_millis())
                    .unwrap();
            }
        };

        failover::clear_served_accounts(&state).await;
        turn(false);
        failover::clear_served_accounts(&state).await;
        assert!(limited(store), "a local command proves nothing");

        turn(true);
        failover::clear_served_accounts(&state).await;
        assert!(!limited(store), "the account served a turn");
        assert!(
            in_force(store, "seven_day_opus"),
            "a model's own window may still hold for that model"
        );

        store.record_account_limit(&key, now_ms + week_ms, "seven_day", now_ms - 60_000, false);
        assert!(!limited(store), "an older report stays over");
        store.record_account_limit(
            &key,
            now_ms + week_ms,
            "seven_day",
            Timestamp::now().as_millis() + 1,
            false,
        );
        assert!(limited(store), "a newer report limits it again");
    }

    /// An agent whose conversation AoE cannot locate in an account root has no account here: its
    /// limit must not be written under, or read back from, the default Claude account.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_non_claude_agent_takes_no_part_in_the_account_limits() {
        let id = "sess-non-claude-limits";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        {
            let mut rows = state.instances.write().await;
            rows[0].tool = "codex".into();
            rows[0].detect_as = "codex".into();
        }
        let row = state.instances.read().await[0].clone();
        let claude_default = dirs::home_dir().unwrap().join(".claude");
        let claude_key = claude_default.to_string_lossy().into_owned();
        let now_ms = Timestamp::now().as_millis();
        state.acp_event_store.record_account_limit(
            &claude_key,
            now_ms + 3_600_000,
            "usage",
            now_ms,
            false,
        );

        assert_eq!(failover::account_key(&row), None);
        assert_eq!(
            failover::reported_wake(
                &state,
                &row,
                &failover::ParkView {
                    kind: "usage",
                    own_ms: None,
                    observed_at_ms: 0,
                    generic: None,
                }
            )
            .await
            .wake,
            None,
            "the non-Claude park inherits no Claude deadline"
        );

        let mut attempted: HashSet<String> = [id.to_string()].into();
        reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        let claude = state.acp_event_store.account_state(&claude_key).unwrap();
        assert_eq!(
            claude.window("usage").map(|w| w.until_ms),
            Some(now_ms + 3_600_000),
            "the Claude account's window is untouched by the non-Claude park"
        );
    }

    /// Midnight UTC of the day `at` falls on, and that day as a status text names it ("Nov 18").
    fn utc_midnight(at: Timestamp) -> (Timestamp, String) {
        let midnight =
            Timestamp::from_unix_secs(at.as_unix_secs().div_euclid(86_400) * 86_400).unwrap();
        let day = jiff::Timestamp::from_second(midnight.as_unix_secs())
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date();
        (midnight, day.strftime("%b %-d").to_string())
    }

    /// Waits for the detached failover task to finish.
    async fn failover_settled(id: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while failover::in_flight(id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the failover task must finish");
    }

    /// A park records its account's limit, and a failover the swap refuses (this row has
    /// no recorded conversation) leaves the park to the timed resume: one redelivery, never
    /// a second failover for the same park.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_failover_falls_back_to_the_timed_resume() {
        let id = "sess-failover-refused";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let mut attempted: HashSet<String> = [id.to_string()].into();

        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(
            released.is_empty(),
            "the failover owns the park while it runs"
        );
        failover_settled(id).await;

        let key = account_key_of("claude-a");
        let limit = state.acp_event_store.account_state(&key);
        assert!(
            limit.is_some_and(|s| s.window("usage").is_some()),
            "limit recorded under {key}"
        );
        assert_eq!(state.instances.read().await[0].tool, "claude-a");
        assert_eq!(auto_resumed_breadcrumbs(&state, id), 0);

        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(released.contains_key(id), "the timed resume takes over");
        assert_eq!(auto_resumed_breadcrumbs(&state, id), 1);
        assert_eq!(pending_turn(&state, id).await, Some(true));
    }

    /// A fresh session parked on an account-wide limit never saw the dated reset, so its own
    /// park has none. The account's reported deadline, still in force for the same window,
    /// stands in for it: the timed resume waits for it instead of the 1h estimate, and the
    /// estimate never overwrites it.
    /// A weekly park stored with no `resets_at` still names its reset in the status: the
    /// resume waits for it, not the 1h estimate, and the account records that window as reported.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_undated_weekly_park_waits_for_the_reset_its_status_names() {
        let id = "sess-failover-weekly-text";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let two_hours_ago = (Timestamp::now() - crate::time::Duration::hours(2)).as_millis();
        let (reset, day) = utc_midnight(Timestamp::now() + crate::time::Duration::days(2));
        let status =
            format!("Internal error: You've hit your weekly limit · resets {day}, 12am (UTC)");
        let next = state.acp_event_store.highest_seq(id);
        for (offset, event) in [
            Event::RateLimit {
                info: crate::acp::state::RateLimitInfo {
                    status,
                    resets_at: None,
                    kind: "rate_limit".into(),
                },
            },
            Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            },
        ]
        .iter()
        .enumerate()
        {
            state
                .acp_event_store
                .record_at(id, next + 1 + offset as u64, event, two_hours_ago)
                .unwrap();
        }
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_string(), state.acp_event_store.highest_seq(id))]);
        let now_ms = Timestamp::now().as_millis();
        state.acp_event_store.record_account_limit(
            &account_key_of("claude-b"),
            now_ms + 3_600_000,
            "usage",
            now_ms,
            false,
        );
        let mut attempted: HashSet<String> = [id.to_string()].into();

        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;

        assert!(
            released.is_empty() && attempted.contains(id),
            "the 1h estimate elapsed an hour ago; the weekly reset is two days out"
        );
        let stored = state
            .acp_event_store
            .account_state(&account_key_of("claude-a"))
            .unwrap();
        let window = stored.window("seven_day").unwrap();
        assert_eq!(
            (window.until_ms, window.estimated),
            (
                (reset
                    + crate::time::Duration::seconds(i64::from(RATE_LIMIT_AUTO_RESUME_GRACE_SECS)))
                .as_millis(),
                false
            )
        );
    }

    /// Of a dated park and the account's report for its window, the one observed last stands,
    /// whichever way it moves the deadline.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_later_observation_of_a_window_wins_in_both_directions() {
        const HOUR_MS: i64 = 3_600_000;
        // (id, park reset, report deadline, report observed, session is released)
        // All offsets are in hours from now; the park was recorded two hours ago.
        for (id, park_reset, report_until, report_observed, released) in [
            ("sess-obs-report-extends", 10, 24, -1, false),
            ("sess-obs-report-corrects-down", 10, -1, -1, true),
            ("sess-obs-park-corrects-down", -1, 24, -3, true),
            ("sess-obs-park-corrects-up", 10, 1, -3, false),
        ] {
            let (_home, state, _project, _registry) = failover_session(id, 0).await;
            let recorded = Timestamp::now() - crate::time::Duration::hours(2);
            let next = state.acp_event_store.highest_seq(id);
            for (offset, event) in [
                Event::RateLimit {
                    info: crate::acp::state::RateLimitInfo {
                        status: "You've hit your weekly limit".into(),
                        resets_at: Some(
                            Timestamp::now() + crate::time::Duration::hours(park_reset),
                        ),
                        kind: "seven_day".into(),
                    },
                },
                Event::Stopped {
                    reason: "rate_limited".into(),
                    initiator: None,
                },
            ]
            .iter()
            .enumerate()
            {
                state
                    .acp_event_store
                    .record_at(id, next + 1 + offset as u64, event, recorded.as_millis())
                    .unwrap();
            }
            state
                .acp_supervisor
                .hydrate_seqs([(id.to_string(), state.acp_event_store.highest_seq(id))]);
            let now_ms = Timestamp::now().as_millis();
            state.acp_event_store.record_account_limit(
                &account_key_of("claude-a"),
                now_ms + report_until * HOUR_MS,
                "seven_day",
                now_ms + report_observed * HOUR_MS,
                false,
            );
            // The other account stays limited in another window, so no failover takes the park.
            state.acp_event_store.record_account_limit(
                &account_key_of("claude-b"),
                now_ms + 24 * HOUR_MS,
                "other_window",
                now_ms,
                false,
            );
            let mut attempted: HashSet<String> = [id.to_string()].into();

            let got = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;

            assert_eq!(got.contains_key(id), released, "{id}");
        }
    }

    /// Seeds `id` with a prompt, a `RateLimit` and its stop, recorded at `at_ms`; the limit is
    /// recorded through `record_inherited_rate_limit` when `inherited` names its source window.
    fn park_at(
        state: &AppState,
        id: &str,
        at_ms: i64,
        info: crate::acp::state::RateLimitInfo,
        inherited: Option<(i64, &str)>,
    ) {
        let store = &state.acp_event_store;
        let next = store.highest_seq(id);
        let prompt = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "run the nightly task".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        store.record_at(id, next + 1, &prompt, at_ms).unwrap();
        let limit = Event::RateLimit { info };
        match inherited {
            Some((observed_at_ms, source)) => store
                .record_inherited_rate_limit_at(id, next + 2, &limit, observed_at_ms, source, at_ms)
                .unwrap(),
            None => store.record_at(id, next + 2, &limit, at_ms).unwrap(),
        }
        let stopped = Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        };
        store.record_at(id, next + 3, &stopped, at_ms).unwrap();
        state
            .acp_supervisor
            .hydrate_seqs([(id.to_string(), store.highest_seq(id))]);
    }

    /// A named park that inherited a window-less reset, written while the failover was off, leaves
    /// the account table empty. The first pass with it on records that evidence under the
    /// window-less window with the source's observation, not as the park's own window, so the
    /// account stays held for the other sessions that would fail over into it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_inherited_window_less_reset_is_recorded_as_window_less_evidence() {
        const HOUR_MS: i64 = 3_600_000;
        let id = "sess-inherited-backfill";
        let (_home, state, _project, _registry) = failover_session(id, 0).await;
        let now_ms = Timestamp::now().as_millis();
        let reset = Timestamp::from_millis(now_ms + HOUR_MS).unwrap();
        let wake = rate_limit_resume_at(
            reset,
            now_ms - 3 * HOUR_MS,
            RATE_LIMIT_AUTO_RESUME_GRACE_SECS,
        );
        park_at(
            &state,
            id,
            now_ms - 3 * HOUR_MS,
            crate::acp::state::RateLimitInfo {
                status: "You've hit your weekly limit".into(),
                resets_at: Some(reset),
                kind: "seven_day".into(),
            },
            Some((now_ms - 4 * HOUR_MS, "rate_limit")),
        );
        state.acp_event_store.record_account_limit(
            &account_key_of("claude-b"),
            now_ms + 24 * HOUR_MS,
            "other_window",
            now_ms,
            false,
        );
        let key = account_key_of("claude-a");
        assert!(state.acp_event_store.account_state(&key).is_none());
        let mut attempted: HashSet<String> = [id.to_string()].into();

        let released = reap_rate_limit_resumes(&state, &mut attempted, &HashSet::new()).await;
        assert!(
            !released.contains_key(id),
            "with no account row yet, the inherited reset still holds the session parked"
        );

        let account = state.acp_event_store.account_state(&key).unwrap();
        let generic = account.window("rate_limit").expect("the generic evidence");
        assert_eq!(generic.until_ms, wake.as_millis());
        assert_eq!(generic.observed_at_ms, now_ms - 4 * HOUR_MS);
        assert!(!generic.estimated);
        assert!(
            account.window("seven_day").is_none(),
            "never promoted to the park's own window"
        );
        assert!(!account.has_headroom(now_ms));
    }
}
