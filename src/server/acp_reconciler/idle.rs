//! Idle auto-stop (#1689) and repair of turns that ended with no terminal event (#3190).

use std::sync::Arc;
use std::time::Duration;

use super::{is_resumable, query_store, resolve_per_profile, AppState};
use crate::acp::supervisor::Observed;
use crate::session::Instance;

/// The idle threshold is hours, so the batched activity query runs coarsely.
pub(super) const IDLE_REAP_INTERVAL: Duration = Duration::from_secs(60);

pub(super) const TERMINAL_REPAIR_INTERVAL: Duration = Duration::from_secs(30);

/// How long a cost-bearing `UsageUpdated` must stand as the latest event before
/// the turn counts as finished. Far more patient than `acp_client`'s 3s watchdog
/// because this writes a terminal into the canonical log.
const TERMINAL_REPAIR_GRACE_SECS: u32 = 60;

/// Publishes the `Stopped` an agent-initiated turn never got, inferred from the
/// adapter's end-of-turn marker being latest, never from silence alone. A turn
/// that ended on the usage limit is parked instead, which stops its worker.
pub(super) async fn repair_missing_terminal(state: &Arc<AppState>) {
    // `Waiting` is excluded: an approval is legitimately silent.
    let candidates: Vec<String> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                i.is_structured()
                    && i.terminal_handoff.is_none()
                    && i.status == crate::session::Status::Running
            })
            .map(|i| i.id.clone())
            .collect()
    };
    if candidates.is_empty() {
        return;
    }
    let store = Arc::clone(&state.acp_event_store);
    let ids = candidates.clone();
    let latest_at = match tokio::task::spawn_blocking(move || {
        store.last_event_at_for_sessions(&ids)
    })
    .await
    {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", error = %e, "terminal-repair activity query failed");
            return;
        }
    };
    let now_ms = crate::time::Timestamp::now().as_millis();
    let grace_ms = i64::from(TERMINAL_REPAIR_GRACE_SECS) * 1000;
    for id in candidates {
        if latest_at
            .get(&id)
            .is_none_or(|last| now_ms.saturating_sub(*last) < grace_ms)
        {
            continue;
        }
        // Before the probes, so a prompt admitted during them fails the stop.
        let observed = state
            .acp_supervisor
            .running_lease(&id)
            .map(|lease| (lease.admissions(), lease));
        // A prompt still being published is not in the log yet.
        if observed
            .as_ref()
            .is_some_and(|(_, lease)| lease.has_unsettled_admission())
        {
            continue;
        }
        let probe = query_store(&state.acp_event_store, &id, "terminal-repair", |s, id| {
            (
                s.terminal_repair_probe(id),
                s.has_in_flight_turn(id),
                s.has_open_tool_call_in_epoch(id),
                !s.unresolved_approval_nonces(id).is_empty()
                    || !s.unresolved_elicitation_nonces(id).is_empty(),
            )
        })
        .await;
        let Some((Some(latest), in_flight, open_tool, awaiting_user)) = probe else {
            continue;
        };
        // Same condition as `acp_client`'s `LifecycleSignal::TerminalUsage`.
        let terminal_usage = matches!(
            &latest.substantive,
            crate::acp::Event::UsageUpdated { usage } if usage.cost.is_some()
        );
        if !terminal_usage
            || in_flight
            || open_tool
            || awaiting_user
            || now_ms.saturating_sub(latest.substantive_at_ms) < grace_ms
        {
            continue;
        }
        let sole_text = query_store(
            &state.acp_event_store,
            &id,
            "terminal-repair text",
            |s, id| s.agent_turn_sole_text(id),
        )
        .await
        .flatten();
        if let Some(info) = sole_text
            .as_deref()
            .and_then(crate::acp::state::rate_limit_from_agent_text)
        {
            park_limited_agent_turn(state, &id, info, latest.latest_seq, observed).await;
            continue;
        }
        // Conditional on `latest_seq` (not the substantive seq, which ambient
        // events outrun) so anything published since the probe wins.
        if state.acp_supervisor.publish_stopped_if_seq(
            &id,
            "inferred_prompt_complete",
            latest.latest_seq,
        ) {
            if let Some(owner) = latest.owner {
                state.acp_supervisor.end_tracked_turn(&id, owner).await;
            }
            tracing::info!(
                target: "acp.supervisor",
                session = %id,
                after_seq = latest.latest_seq,
                quiet_ms = now_ms.saturating_sub(latest.substantive_at_ms),
                "terminal-repair: agent-initiated turn ended with no Stopped; published inferred_prompt_complete"
            );
        }
    }
}

/// Ends a turn whose only output was the agent's usage-limit text the way the
/// connection does (#4373): `RateLimit`, a `rate_limited` stop, and no worker,
/// so the rate-limit reaper owns the session (#5990).
async fn park_limited_agent_turn(
    state: &Arc<AppState>,
    id: &str,
    info: crate::acp::state::RateLimitInfo,
    latest_seq: u64,
    observed: Option<(u64, crate::acp::runner_lifecycle::Lease)>,
) {
    let supervisor = &state.acp_supervisor;
    let status = info.status.clone();
    // Only a stored park lets the reaper resume what the stop interrupts.
    if !supervisor.publish_if_seq(id, &crate::acp::Event::RateLimit { info }, latest_seq) {
        return;
    }
    use crate::acp::supervisor::SupervisorError;
    // The stop publishes the `rate_limited` terminal itself.
    let stop = match &observed {
        Some((admissions, lease)) => {
            supervisor
                .shutdown_rate_limited(id, (lease, *admissions))
                .await
        }
        None => Err(SupervisorError::UnknownSession(id.to_string())),
    };
    match stop {
        Ok(()) => {}
        Err(SupervisorError::UnknownSession(_)) => {
            supervisor.publish_stopped_if_seq(id, "rate_limited", latest_seq + 1);
        }
        // A prompt admitted since owns the turn's terminal.
        Err(SupervisorError::Superseded(_)) => return,
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", session = %id, "terminal-repair: usage-limit stop failed: {e}");
            return;
        }
    }
    tracing::info!(
        target: "acp.supervisor",
        session = %id,
        after_seq = latest_seq,
        %status,
        "terminal-repair: agent-initiated turn ended on the usage limit; published RateLimit + rate_limited"
    );
}

/// A worker is auto-stopped only when enabled, not mid-turn, and its last
/// event is at least `threshold_secs` old. No events means never.
fn should_auto_stop(
    now_ms: i64,
    last_event_ms: Option<i64>,
    threshold_secs: u32,
    in_flight: bool,
) -> bool {
    threshold_secs > 0
        && !in_flight
        && last_event_ms
            .is_some_and(|ms| now_ms.saturating_sub(ms) >= i64::from(threshold_secs) * 1000)
}

fn set_dormant(inst: &mut Instance, dormant: bool) {
    if dormant {
        inst.mark_idle_dormant();
    } else {
        inst.idle_dormant_since = None;
    }
}

/// Returns false when the session is gone.
async fn set_dormant_in_memory(state: &AppState, id: &str, dormant: bool) -> bool {
    let mut instances = state.instances.write().await;
    let found = instances
        .iter_mut()
        .find(|i| i.id == id)
        .map(|inst| set_dormant(inst, dormant))
        .is_some();
    state.runtime.bump_projection();
    found
}

async fn persist_dormant(state: &AppState, profile: &str, id: &str, dormant: bool) -> bool {
    let Ok(storage) = crate::session::Storage::new(profile, state.file_watch.clone()) else {
        return false;
    };
    let id = id.to_string();
    tokio::task::spawn_blocking(move || {
        storage.update(|instances, _groups| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                set_dormant(inst, dormant);
            }
            Ok(())
        })
    })
    .await
    .is_ok_and(|r| r.is_ok())
}

/// When the session's runner started, as a wait armed before it died with the previous
/// process. 0, which keeps every wait, when no record tells. The record has whole seconds;
/// rounding down can keep a wait of the previous process, never drop one of this process.
fn process_start_ms(id: &str) -> i64 {
    crate::process::worker_registry::load(id)
        .ok()
        .flatten()
        .and_then(|record| i64::try_from(record.started_at).ok())
        .map_or(0, |secs| secs.saturating_mul(1000))
}

/// Shuts down idle workers and marks them dormant so the resume pass skips
/// them. Dormancy is persisted before shutdown so a persist failure leaves the
/// worker alive rather than orphaned.
pub(super) async fn reap_idle_workers(state: &Arc<AppState>) {
    // Queued work is not idle: reaping would fight wake-on-drain.
    let candidates: Vec<(String, String)> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|i| is_resumable(i) && i.queued_prompts.is_empty())
            .map(|i| (i.id.clone(), i.source_profile.clone()))
            .collect()
    };
    if candidates.is_empty() {
        return;
    }
    let idle_by_profile = resolve_per_profile(candidates.iter().map(|(_, p)| p.clone()), |c| {
        c.acp.auto_stop_idle_secs
    })
    .await;
    let mut live = Vec::new();
    for (id, profile) in candidates {
        let idle_secs = idle_by_profile.get(&profile).copied().unwrap_or(0);
        if idle_secs == 0 {
            continue;
        }
        // Only a running epoch; the lease, admission count and seq pin the stop to the
        // worker and activity observed here. A session that is publishing is not idle.
        if let Some(lease) = state.acp_supervisor.running_lease(&id) {
            let admissions = lease.admissions();
            let Some(seq) = state.acp_supervisor.settled_seq(&id) else {
                continue;
            };
            let seen = (admissions, seq);
            live.push((id, profile, idle_secs, lease, seen));
        }
    }
    if live.is_empty() {
        return;
    }
    let ids: Vec<String> = live.iter().map(|(id, ..)| id.clone()).collect();
    let store = Arc::clone(&state.acp_event_store);
    let latest = match tokio::task::spawn_blocking(move || store.last_event_at_for_sessions(&ids))
        .await
    {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(target: "acp.supervisor", error = %e, "idle-reap activity query failed");
            return;
        }
    };
    let now_ms = crate::time::Timestamp::now().as_millis();
    for (id, profile, idle_secs, lease, (admissions, latest_seq)) in live {
        // A resume is activity: its prompt is recorded only after the worker is ready.
        let last_ms = latest.get(&id).map(|&ms| ms.max(lease.idle_baseline_ms()));
        if !should_auto_stop(now_ms, last_ms, idle_secs, false) {
            continue;
        }
        // Re-check mid-turn: work may have started since the snapshot. A failed probe counts
        // as busy so live work is never stopped.
        let holds_worker = super::query_flushed(
            &state.acp_supervisor,
            &state.acp_event_store,
            &id,
            "idle-reap live work",
            |s, id| {
                Some(s.holds_live_work(id)? || s.awaits_background_wake(id, process_start_ms(id))?)
            },
        )
        .await
        .flatten()
        .unwrap_or(true);
        if !should_auto_stop(now_ms, last_ms, idle_secs, holds_worker)
            || !set_dormant_in_memory(state, &id, true).await
        {
            continue;
        }
        if !persist_dormant(state, &profile, &id, true).await {
            set_dormant_in_memory(state, &id, false).await;
            tracing::warn!(target: "acp.supervisor", session = %id, "idle-reap persist failed; leaving worker alive");
            continue;
        }
        let observed = Observed {
            lease: &lease,
            admissions,
            latest_seq: Some(latest_seq),
        };
        match state
            .acp_supervisor
            .shutdown_idle(&id, Some(observed))
            .await
        {
            Ok(()) | Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) => {
                tracing::info!(target: "acp.supervisor", session = %id, idle_secs, "auto-stopped idle structured view worker");
            }
            Err(e) => {
                // The worker may still run; clear dormancy so it is not blocked forever.
                set_dormant_in_memory(state, &id, false).await;
                persist_dormant(state, &profile, &id, false).await;
                tracing::warn!(target: "acp.supervisor", session = %id, "idle-reap shutdown failed; cleared dormant marker: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::structured_instance;
    use super::*;
    use crate::acp::state::{SessionUsage, ToolCall, UsageCost};
    use crate::acp::Event;
    use crate::time::Timestamp;

    #[test]
    fn should_auto_stop_policy() {
        const HOUR_MS: i64 = 3_600_000;
        let cases = [
            ("disabled threshold", HOUR_MS * 24, Some(0), 0, false, false),
            ("in flight", HOUR_MS * 24, Some(0), 3600, true, false),
            (
                "idle past threshold",
                HOUR_MS * 2,
                Some(0),
                3600,
                false,
                true,
            ),
            (
                "within threshold",
                HOUR_MS,
                Some(HOUR_MS / 2),
                3600,
                false,
                false,
            ),
            ("no events", HOUR_MS * 24, None, 3600, false, false),
            ("exactly at threshold", HOUR_MS, Some(0), 3600, false, true),
        ];
        for (name, now, last, threshold, in_flight, expected) in cases {
            assert_eq!(
                should_auto_stop(now, last, threshold, in_flight),
                expected,
                "{name}"
            );
        }
    }

    /// A prompt resuming a long-quiet session has no newer event until its
    /// worker is ready, so neither the start nor a fresh epoch reads as idle,
    /// and a stop claims only the epoch the reaper observed (#4990).
    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_stops_only_an_idle_running_epoch() {
        use crate::daemon::AcpWorkerState::{Resuming, Running};
        #[derive(Debug)]
        enum Worker {
            Starting,
            /// Admitted an hour ago, installed just now.
            SlowStart,
            Running {
                admitted_secs_ago: i64,
            },
            /// Quiet for an hour, but a prompt was admitted and not yet stored.
            PromptPending,
            /// Quiet for an hour, but an agent-initiated turn never got its `Stopped`.
            OpenAgentTurn,
            /// Quiet for an hour after the root's terminal, but a child still runs.
            RunningChild,
        }
        // (worker, reaped)
        let cases = [
            (Worker::Starting, false),
            (Worker::SlowStart, false),
            (
                Worker::Running {
                    admitted_secs_ago: 0,
                },
                false,
            ),
            (
                Worker::Running {
                    admitted_secs_ago: 3600,
                },
                true,
            ),
            (Worker::PromptPending, false),
            (Worker::OpenAgentTurn, false),
            (Worker::RunningChild, false),
        ];
        for (worker, reaped) in cases {
            let id = "resuming-session";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(
                app_dir.join("config.toml"),
                "[acp]\nauto_stop_idle_secs = 60\n",
            )
            .unwrap();
            let stale_ms = Timestamp::now().as_millis() - 3_600_000;
            state
                .acp_event_store
                .record_at(
                    id,
                    1,
                    &Event::Stopped {
                        reason: "rate_limited".into(),
                        initiator: None,
                    },
                    stale_ms,
                )
                .unwrap();
            let sup = &state.acp_supervisor;
            let (_hold, before) = match worker {
                Worker::Starting => (Some(sup.test_hold_starting(id)), Resuming),
                Worker::SlowStart => {
                    let lease = sup.test_hold_starting(id);
                    lease.test_backdate_idle_baseline(Timestamp::now().as_millis() - 3_600_000);
                    sup.test_finish_starting(&lease);
                    (None, Running)
                }
                Worker::Running { admitted_secs_ago } => {
                    sup.test_insert_worker(id).await;
                    let lease = sup.running_lease(id).unwrap();
                    lease.test_backdate_idle_baseline(
                        Timestamp::now().as_millis() - admitted_secs_ago * 1000,
                    );
                    (None, Running)
                }
                Worker::OpenAgentTurn => {
                    state
                        .acp_event_store
                        .record_at(
                            id,
                            2,
                            &Event::AgentMessageChunk {
                                text: "woken".into(),
                                message_id: None,
                            },
                            stale_ms,
                        )
                        .unwrap();
                    sup.test_insert_worker(id).await;
                    let lease = sup.running_lease(id).unwrap();
                    lease.test_backdate_idle_baseline(Timestamp::now().as_millis() - 3_600_000);
                    (None, Running)
                }
                Worker::RunningChild => {
                    let child = crate::acp::state::SubagentRecord {
                        session_id: "child".into(),
                        parent_session_id: "root".into(),
                        parent_tool_call_id: Some("msg-1".into()),
                        title: None,
                        description: None,
                        state: crate::acp::state::SubagentState::Running,
                        stop_reason: None,
                        error: None,
                        cancel_capable: true,
                        model: None,
                        background: true,
                        runs: 0,
                    };
                    state
                        .acp_event_store
                        .record_at(
                            id,
                            2,
                            &Event::SubagentUpdated {
                                subagent: child,
                                at: Timestamp::now(),
                            },
                            stale_ms,
                        )
                        .unwrap();
                    sup.test_insert_worker(id).await;
                    let lease = sup.running_lease(id).unwrap();
                    lease.test_backdate_idle_baseline(Timestamp::now().as_millis() - 3_600_000);
                    (None, Running)
                }
                Worker::PromptPending => {
                    sup.test_insert_worker(id).await;
                    let lease = sup.running_lease(id).unwrap();
                    lease.test_backdate_idle_baseline(Timestamp::now().as_millis() - 3_600_000);
                    sup.test_note_admission(id);
                    (None, Running)
                }
            };

            reap_idle_workers(&state).await;

            let dormant = {
                let instances = state.instances.read().await;
                instances
                    .iter()
                    .find(|i| i.id == id)
                    .unwrap()
                    .is_idle_dormant()
            };
            assert_eq!(dormant, reaped, "{worker:?}");
            assert_eq!(sup.worker_state(id).await == before, !reaped, "{worker:?}");
        }

        let seen = |lease, admissions| Observed {
            lease,
            admissions,
            latest_seq: None,
        };
        // An epoch replaced after the reaper observed it is not stopped.
        let id = "respawned-session";
        let (_home, state, _project) = super::super::test_fixtures::test_state(id);
        let sup = &state.acp_supervisor;
        sup.test_insert_worker(id).await;
        let observed = sup.running_lease(id).unwrap();
        sup.test_respawn_worker(id).await;
        assert!(matches!(
            sup.shutdown_idle(id, Some(seen(&observed, observed.admissions())))
                .await,
            Err(crate::acp::supervisor::SupervisorError::Superseded(_))
        ));
        assert_eq!(sup.worker_state(id).await, Running);

        // A prompt admitted after the observation, before the claim (#5048).
        let id = "prompted-session";
        let (_home, state, _project) = super::super::test_fixtures::test_state(id);
        let sup = &state.acp_supervisor;
        sup.test_insert_worker(id).await;
        let observed = sup.running_lease(id).unwrap();
        let admissions = observed.admissions();
        sup.publish_user_prompt(id, "hello".into()).await;
        assert!(matches!(
            sup.shutdown_idle(id, Some(seen(&observed, admissions)))
                .await,
            Err(crate::acp::supervisor::SupervisorError::Superseded(_))
        ));
        assert_eq!(sup.worker_state(id).await, Running);
    }

    /// The worker looks idle to every probe, but arms a monitor before the stop is claimed. While
    /// the arm is `publishing`, it has its seq and is not queued yet.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_wait_armed_during_the_check_voids_the_idle_stop() {
        for publishing in [false, true] {
            let id = "arming-session";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(
                app_dir.join("config.toml"),
                "[acp]\nauto_stop_idle_secs = 60\n",
            )
            .unwrap();
            let stale_ms = Timestamp::now().as_millis() - 3_600_000;
            let done = crate::acp::state::test_support::stopped("end_turn");
            state
                .acp_event_store
                .record_at(id, 1, &done, stale_ms)
                .unwrap();
            let sup = &state.acp_supervisor;
            sup.observe_stored_seq(id, 1);
            sup.test_insert_worker(id).await;
            sup.running_lease(id)
                .unwrap()
                .test_backdate_idle_baseline(stale_ms);
            let armed = Event::MonitorArmed {
                description: None,
                timeout_ms: None,
                tool_call_id: None,
            };

            if publishing {
                let (hold, held) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let publisher = std::thread::spawn({
                    let state = Arc::clone(&state);
                    move || {
                        state.acp_supervisor.append_block(id, 1, |seq| {
                            hold.send(()).unwrap();
                            // Bounded, as a stop waits for this publish.
                            let _ = released.recv_timeout(Duration::from_secs(10));
                            let stored = state.acp_event_store.record_at(id, seq, &armed, stale_ms);
                            (stored.unwrap(), true)
                        })
                    }
                });
                held.recv().unwrap();
                reap_idle_workers(&state).await;
                drop(release);
                publisher.join().unwrap();
            } else {
                // The reaper's first write to the rows comes after its probes, so a reader parks
                // it there.
                let rows = state.instances.read().await;
                let reaper = tokio::spawn({
                    let state = Arc::clone(&state);
                    async move { reap_idle_workers(&state).await }
                });
                tokio::time::timeout(Duration::from_secs(10), async {
                    while state.instances.try_read().is_ok() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the reaper decides to stop the worker");
                assert!(sup.publish_if_seq(id, &armed, 1));
                drop(rows);
                reaper.await.unwrap();
            }

            assert_eq!(
                sup.worker_state(id).await,
                crate::daemon::AcpWorkerState::Running,
                "publishing: {publishing}"
            );
            assert!(!state.instances.read().await[0].is_idle_dormant());
        }
    }

    /// One log: a child running past the root's `Stopped` keeps the row busy and
    /// the worker alive; its idle releases both.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_running_child_holds_the_session_until_it_idles() {
        use crate::acp::state::test_support::{prompt, stopped};
        use crate::acp::state::{AcpSessionId, AcpState, AgentName, SubagentRecord, SubagentState};
        use crate::session::Status;
        let id = "child-session";
        let (_home, state, _project) = super::super::test_fixtures::test_state(id);
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            "[acp]\nauto_stop_idle_secs = 60\n",
        )
        .unwrap();
        let store = &state.acp_event_store;
        let sup = &state.acp_supervisor;
        let stale_ms = Timestamp::now().as_millis() - 3_600_000;
        let child = |state| Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: "child".into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: None,
                title: None,
                description: None,
                state,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: true,
                runs: 0,
            },
            at: Timestamp::now(),
        };
        let events = [
            prompt("go"),
            child(SubagentState::Running),
            stopped("end_turn"),
        ];
        for (seq, event) in (1..).zip(&events) {
            store.record_at(id, seq, event, stale_ms).unwrap();
        }
        sup.test_insert_worker(id).await;
        sup.running_lease(id)
            .unwrap()
            .test_backdate_idle_baseline(stale_ms);
        let sidebar = || {
            let mut folded =
                AcpState::new(AcpSessionId(id.into()), AgentName("claude".into()), None);
            for (seq, event) in store.replay_from(id, 0) {
                folded.apply_event(seq, event).unwrap();
            }
            folded.sidebar_status()
        };
        let dormant = || async {
            let instances = state.instances.read().await;
            instances
                .iter()
                .find(|i| i.id == id)
                .unwrap()
                .is_idle_dormant()
        };

        assert_eq!(sidebar(), Status::Running);
        assert_eq!(store.holds_live_work(id), Some(true));
        reap_idle_workers(&state).await;
        assert!(!dormant().await, "a running child is not idle");
        assert_eq!(
            sup.worker_state(id).await,
            crate::daemon::AcpWorkerState::Running
        );

        store
            .record_at(id, 4, &child(SubagentState::Idle), stale_ms)
            .unwrap();
        assert_eq!(sidebar(), Status::Idle);
        assert_eq!(store.holds_live_work(id), Some(false));
        reap_idle_workers(&state).await;
        assert!(dormant().await, "the idle child releases the worker");
        assert_ne!(
            sup.worker_state(id).await,
            crate::daemon::AcpWorkerState::Running
        );
    }

    /// Ten minutes into a wait the worker is past its idle limit, and only the wait holds it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_armed_monitor_or_pending_wakeup_holds_the_worker() {
        use crate::acp::state::test_support::{prompt, stopped};
        use crate::process::worker_registry;
        const MIN: i64 = 60_000;
        const UNREADABLE: &str = "a failed lookup counts as waiting";
        const UPDATED: &str = "a monitor armed before the update its runner outlived";
        let monitor = |timeout_min: i64| Event::MonitorArmed {
            description: Some("watch the job".into()),
            timeout_ms: Some((timeout_min * MIN) as u64),
            tool_call_id: None,
        };
        let wakeup = |in_min: i64| Event::WakeupScheduled {
            at: Timestamp::now() + crate::time::Duration::minutes(in_min),
            reason: None,
            tool_call_id: None,
        };
        let arm = Event::MonitorArmed {
            description: None,
            timeout_ms: Some(0),
            tool_call_id: None,
        };
        let start = Event::BackgroundTaskStarted {
            task_id: "t".into(),
            tool_call_id: None,
            description: None,
            workflow: None,
            started_at: None,
        };
        let unlimited = Event::MonitorArmed {
            description: None,
            timeout_ms: None,
            tool_call_id: None,
        };
        let finished = |status| Event::BackgroundTaskFinished {
            task_id: "t".into(),
            status,
            exit_code: None,
            ended_at: None,
        };
        let completed = Some(crate::acp::state::BackgroundTaskStatus::Completed);
        let end = || stopped("end_turn");
        let reply = Event::AgentMessageChunk {
            text: "done".into(),
            message_id: None,
        };
        // (case, events after the first prompt, process age in minutes, reaped)
        let cases = [
            ("no wait", vec![end()], 60, true),
            ("monitor armed", vec![monitor(30), end()], 60, false),
            ("monitor timed out", vec![monitor(1), end()], 60, true),
            (UNREADABLE, vec![monitor(1), end()], 60, false),
            (
                "a monitor with no known end",
                vec![unlimited.clone(), end()],
                60,
                false,
            ),
            (
                "armed in the second the runner registered",
                vec![unlimited.clone(), end()],
                10,
                false,
            ),
            (UPDATED, vec![unlimited, end()], 60, false),
            (
                "a failed one-minute wakeup after a pending one",
                vec![wakeup(20), wakeup(-9), end()],
                60,
                false,
            ),
            (
                "the same agent restarted after the arm",
                vec![monitor(30), end()],
                5,
                true,
            ),
            ("wakeup pending", vec![wakeup(20), end()], 60, false),
            (
                "background command still running",
                vec![arm.clone(), start.clone(), end()],
                60,
                false,
            ),
            (
                "background command answered with text",
                vec![
                    arm.clone(),
                    start.clone(),
                    end(),
                    finished(completed),
                    reply,
                    stopped("agent_idle"),
                ],
                60,
                true,
            ),
            (
                "background command nothing saw end",
                vec![arm, start, finished(None), end()],
                60,
                false,
            ),
        ];
        for (name, events, process_age, reaped) in cases {
            let id = "watching-session";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(
                app_dir.join("config.toml"),
                "[acp]\nauto_stop_idle_secs = 60\n",
            )
            .unwrap();
            let store = &state.acp_event_store;
            let now_ms = Timestamp::now().as_millis();
            let stale_ms = now_ms - 10 * MIN;
            for (seq, event) in (1..).zip(std::iter::once(prompt("watch it")).chain(events)) {
                store.record_at(id, seq, &event, stale_ms).unwrap();
            }
            if name == UNREADABLE {
                store.test_fail_wait_reads();
            }
            if name == UPDATED {
                store.test_rebuild_waits();
            }
            let sup = &state.acp_supervisor;
            sup.test_insert_worker(id).await;
            sup.running_lease(id)
                .unwrap()
                .test_backdate_idle_baseline(stale_ms);
            // The record of a runner that is gone, so the stop signals no process.
            let mut gone = std::process::Command::new("true").spawn().unwrap();
            gone.wait().unwrap();
            let mut record = worker_registry::WorkerRecord::new(
                id.into(),
                gone.id(),
                app_dir.join("none.sock"),
                "claude".into(),
                "claude".into(),
                app_dir.clone(),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
            );
            record.started_at = ((now_ms - process_age * MIN) / 1000) as u64;
            worker_registry::save(&record).unwrap();

            reap_idle_workers(&state).await;
            let running = sup.worker_state(id).await == crate::daemon::AcpWorkerState::Running;
            assert_eq!(!running, reaped, "{name}");
        }
    }

    /// Case 0 replays the real occurrence: an agent-initiated turn after the
    /// prompt's own `Stopped`, ending on the cost-bearing marker. A turn whose
    /// only output is the usage-limit text parks instead (#5990). The rest are vetoes.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_repair_closes_only_a_finished_agent_turn() {
        fn usage(cost: bool) -> Event {
            Event::UsageUpdated {
                usage: SessionUsage {
                    used: 400_000,
                    size: 1_000_000,
                    cost: cost.then(|| UsageCost {
                        amount: 21.4,
                        currency: "USD".to_string(),
                    }),
                },
            }
        }
        fn tool_call(id: &str) -> ToolCall {
            ToolCall {
                prompt: None,
                id: id.to_string(),
                name: "Terminal".to_string(),
                kind: "execute".to_string(),
                args_preview: "{}".to_string(),
                started_at: Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            }
        }
        fn prompt(text: &str) -> Event {
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                prompt_id: None,
                text: text.to_string(),
                attachments: Vec::new(),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            }
        }
        let finished_turn = |extra: Vec<Event>, tail: Vec<Event>| {
            let mut evs = vec![
                prompt("continue"),
                Event::Stopped {
                    reason: "prompt_complete".to_string(),
                    initiator: None,
                },
                Event::ToolCallStarted {
                    tool_call: tool_call("t1"),
                },
                Event::ToolCallCompleted {
                    tool_call_id: "t1".to_string(),
                    is_error: false,
                    content: String::new(),
                    output: Vec::new(),
                    completed_at: Timestamp::now(),
                    async_subagent: false,
                },
                Event::AgentMessageChunk {
                    text: "Done.".to_string(),
                    message_id: None,
                },
            ];
            evs.extend(extra);
            evs.push(usage(true));
            evs.extend(tail);
            evs
        };
        use crate::session::Status::{Running, Waiting};
        let approval = Event::ApprovalRequested {
            approval: crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce("n-1".to_string()),
                tool_call: tool_call("t-approval"),
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: Timestamp::now(),
                resolved: None,
            },
        };
        const LIMIT: &str =
            "You've hit your 5-hour limit · resets 10pm (America/New_York) · out of usage credits";
        let limit_text = || Event::AgentMessageChunk {
            text: LIMIT.to_string(),
            message_id: None,
        };
        let limited_turn = vec![
            prompt("go"),
            Event::Stopped {
                reason: "prompt_complete".to_string(),
                initiator: None,
            },
            limit_text(),
            usage(true),
        ];
        const INFERRED: Option<&str> = Some("inferred_prompt_complete");
        const PARKED: Option<&str> = Some("rate_limited");
        // (name, events, status, age_secs, expected terminal)
        let cases = vec![
            (
                "usage-limit text is the turn's only output",
                limited_turn.clone(),
                Running,
                120,
                PARKED,
            ),
            (
                "usage-limit text after a tool call",
                finished_turn(vec![limit_text()], vec![]),
                Running,
                120,
                INFERRED,
            ),
            (
                "usage-limit text inside the grace window",
                limited_turn,
                Running,
                5,
                None,
            ),
            (
                "finished agent-initiated turn",
                finished_turn(vec![], vec![]),
                Running,
                120,
                INFERRED,
            ),
            (
                // The seq counter advances for ambient events too.
                "ambient event trails the marker",
                finished_turn(
                    vec![],
                    vec![Event::AcpSessionAssigned {
                        acp_session_id: "acp-1".to_string(),
                    }],
                ),
                Running,
                120,
                INFERRED,
            ),
            (
                "inside the grace window",
                finished_turn(vec![], vec![]),
                Running,
                5,
                None,
            ),
            (
                "latest is cost-free usage",
                finished_turn(vec![], vec![usage(false)]),
                Running,
                120,
                None,
            ),
            (
                "prompt lacks its terminator",
                vec![prompt("go"), usage(true)],
                Running,
                120,
                None,
            ),
            (
                "tool still open",
                finished_turn(
                    vec![Event::ToolCallStarted {
                        tool_call: tool_call("t2"),
                    }],
                    vec![],
                ),
                Running,
                120,
                None,
            ),
            // An approval can outlive the Waiting status; seeded before the marker.
            (
                "unresolved approval",
                finished_turn(vec![approval], vec![]),
                Running,
                120,
                None,
            ),
            (
                "waiting on the user",
                finished_turn(vec![], vec![]),
                Waiting,
                120,
                None,
            ),
        ];

        for (name, events, status, age_secs, expected) in cases {
            let id = "acp-terminal-repair";
            let project = tempfile::TempDir::new().unwrap();
            let mut inst = structured_instance(id, &project.path().to_string_lossy());
            inst.status = status;
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let at_ms = Timestamp::now().as_millis() - age_secs * 1000;
            let last_seq = events.len() as u64;
            for (idx, event) in events.iter().enumerate() {
                state
                    .acp_event_store
                    .record_at(id, idx as u64 + 1, event, at_ms)
                    .unwrap();
            }
            state
                .acp_supervisor
                .hydrate_seqs([(id.to_string(), last_seq)]);

            repair_missing_terminal(&state).await;

            let published: Vec<Event> = state
                .acp_event_store
                .replay_from(id, last_seq)
                .into_iter()
                .map(|(_, e)| e)
                .collect();
            let stop = |reason: &str| Event::Stopped {
                reason: reason.to_string(),
                initiator: None,
            };
            let want = match expected {
                None => vec![],
                Some("rate_limited") => vec![
                    Event::RateLimit {
                        info: crate::acp::state::rate_limit_from_agent_text(LIMIT).unwrap(),
                    },
                    stop("rate_limited"),
                ],
                Some(reason) => vec![stop(reason)],
            };
            assert_eq!(
                serde_json::to_value(&published).unwrap(),
                serde_json::to_value(&want).unwrap(),
                "{name}"
            );
            if expected == PARKED {
                let store = &state.acp_event_store;
                assert!(store.rate_limit_park(id).is_some(), "{name}: parked");
                assert!(
                    store.rate_limit_interrupted_agent_turn(id),
                    "{name}: resumes with a bare continuation"
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_repair_retires_only_the_owner_of_the_cost_event() {
        use crate::acp::acp_client::CancelClaim;
        use crate::acp::state::TurnIdentity;

        let start = |identity: TurnIdentity| Event::TurnStarted {
            generation: identity.generation,
            ordinal: identity.ordinal,
        };
        for newer_turn in [false, true] {
            let id = "acp-repair-owner";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
            state.instances.write().await[0].status = crate::session::Status::Running;
            let sup = &state.acp_supervisor;
            sup.test_insert_worker_cmd_recording(id).await;
            let turns = sup.test_turns(id).await;
            turns.set_generation(sup.running_lease(id).unwrap().epoch());
            let owner = turns.begin_for_test();
            let newer = newer_turn.then(|| turns.begin_for_test());
            assert_eq!(
                sup.live_turn_identity(id).await,
                Some(newer.unwrap_or(owner))
            );

            let store = &state.acp_event_store;
            let at_ms = Timestamp::now().as_millis() - 120_000;
            let events = [
                Some(start(owner)),
                Some(Event::UsageUpdated {
                    usage: SessionUsage {
                        used: 1,
                        size: 10,
                        cost: Some(UsageCost {
                            amount: 0.1,
                            currency: "USD".into(),
                        }),
                    },
                }),
                newer.map(start),
            ];
            for (seq, event) in (1..).zip(events.into_iter().flatten()) {
                store.record_at(id, seq, &event, at_ms).unwrap();
            }
            let last_seq = store.highest_seq(id);
            sup.hydrate_seqs([(id.to_string(), last_seq)]);

            repair_missing_terminal(&state).await;

            assert!(matches!(
                store.replay_from(id, last_seq).as_slice(),
                [(seq, Event::Stopped { reason, .. })]
                    if *seq == last_seq + 1 && reason == "inferred_prompt_complete"
            ));
            assert_eq!(sup.live_turn_identity(id).await, newer);
            assert_eq!(turns.begin_cancel(Some(owner)), CancelClaim::Stale);
        }
    }

    /// The production shape: a live worker is stopped with a `rate_limited`
    /// terminal, leaving a workerless park for the reaper (#5990). A prompt
    /// admitted but not yet stored keeps the worker, however long it takes.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_repair_stops_the_worker_of_a_limited_agent_turn() {
        for admitted_unstored in [false, true] {
            let id = "acp-limited-live";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
            state.instances.write().await[0].status = crate::session::Status::Running;
            let sup = &state.acp_supervisor;
            sup.test_insert_worker(id).await;
            let lease = sup.running_lease(id).unwrap();
            // Backdated after the admission, so only its unsettled publication protects the worker.
            let _admission = admitted_unstored.then(|| sup.test_note_admission(id));
            lease.test_backdate_idle_baseline(Timestamp::now().as_millis() - 3_600_000);
            let at_ms = Timestamp::now().as_millis() - 120_000;
            let events = [
                Event::Stopped {
                    reason: "prompt_complete".to_string(),
                    initiator: None,
                },
                Event::AgentMessageChunk {
                    text: "You've hit your 5-hour limit · resets 10pm (America/New_York)"
                        .to_string(),
                    message_id: None,
                },
                Event::UsageUpdated {
                    usage: SessionUsage {
                        used: 1,
                        size: 10,
                        cost: Some(UsageCost {
                            amount: 0.1,
                            currency: "USD".to_string(),
                        }),
                    },
                },
            ];
            for (idx, event) in events.iter().enumerate() {
                state
                    .acp_event_store
                    .record_at(id, idx as u64 + 1, event, at_ms)
                    .unwrap();
            }
            let last_seq = events.len() as u64;
            sup.hydrate_seqs([(id.to_string(), last_seq)]);

            repair_missing_terminal(&state).await;

            let store = &state.acp_event_store;
            let tail = store.replay_from(id, last_seq).len();
            if admitted_unstored {
                assert!(sup.is_running(id).await);
                assert_eq!(tail, 0);
                continue;
            }
            assert!(!sup.is_running(id).await);
            // A test worker's stop publishes nothing, so the reason it asked for
            // is read from the lease and the closing event recorded here.
            assert_eq!(lease.test_stop_reason().as_deref(), Some("rate_limited"));
            assert_eq!(tail, 1, "RateLimit");
            store
                .record_at(
                    id,
                    last_seq + 2,
                    &Event::Stopped {
                        reason: "rate_limited".to_string(),
                        initiator: None,
                    },
                    Timestamp::now().as_millis(),
                )
                .unwrap();
            assert!(store.rate_limit_park(id).is_some());
            assert!(store.rate_limit_interrupted_agent_turn(id));
        }
    }
}
