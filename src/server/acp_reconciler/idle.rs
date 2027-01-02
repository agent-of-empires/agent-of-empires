//! Idle auto-stop (#1689) and repair of turns that ended with no terminal event (#3190).

use std::sync::Arc;
use std::time::Duration;

use super::{is_resumable, query_control, resolve_per_profile, try_query_flushed, AppState};
use crate::acp::event_store::ControlKnowledge::Known;

/// The idle threshold is hours; probe it coarsely.
pub(super) const IDLE_REAP_INTERVAL: Duration = Duration::from_secs(60);

pub(super) const TERMINAL_REPAIR_INTERVAL: Duration = Duration::from_secs(30);

/// How long a cost-bearing `UsageUpdated` must stand as the latest event before
/// the turn counts as finished. Far more patient than `acp_client`'s 3s watchdog
/// because this writes a terminal into the canonical log.
const TERMINAL_REPAIR_GRACE_SECS: u32 = 60;

#[cfg(test)]
type IdleDecisionGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
#[cfg(test)]
static IDLE_DECISION_GATE: std::sync::Mutex<Option<IdleDecisionGate>> = std::sync::Mutex::new(None);
#[cfg(test)]
static IDLE_PROBE_GATE: std::sync::Mutex<Option<IdleDecisionGate>> = std::sync::Mutex::new(None);

/// Publishes the `Stopped` an agent-initiated turn never got, inferred from the
/// adapter's end-of-turn marker being latest, never from silence alone. A turn
/// that ended on the usage limit is parked instead, which stops its worker,
/// unless its proxy owns the limit.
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
        // A subscriber can see the persisted event while its SDK publication still
        // holds the lease's retirement fence. Observe the settled publication before parking.
        let probe = try_query_flushed(state, &id, "terminal-repair", |store, id| {
            (
                store.terminal_repair_probe(id),
                store.has_in_flight_turn(id),
                store.has_open_tool_call_in_epoch(id),
                !store.unresolved_approval_nonces(id).is_empty()
                    || !store.unresolved_elicitation_nonces(id).is_empty(),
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
            || !matches!(in_flight, Ok(Known(false)))
            || open_tool
            || awaiting_user
            || now_ms.saturating_sub(latest.substantive_at_ms) < grace_ms
        {
            continue;
        }
        let Some(_submission) = state.session_service.try_prompt_submission(&id).await else {
            continue;
        };
        if !state.acp_supervisor.proxy_handles_rate_limit(&id).await {
            // The journal sequence fences both the run-owned probe and the legacy fallback.
            let limit = query_control(
                &state.acp_event_store,
                &id,
                "terminal-repair quota",
                move |s, id| s.terminal_repair_limit(id, latest.latest_seq),
            )
            .await;
            match limit {
                Ok(Some(limit)) => {
                    park_limited_agent_turn(
                        state,
                        &id,
                        limit.info,
                        limit.autonomous,
                        latest.latest_seq,
                        observed,
                    )
                    .await;
                    continue;
                }
                Ok(None) => {}
                Err(_) => continue,
            }
        }
        #[cfg(test)]
        crate::acp::startup_claim::retry_test_gate::RevertGate::wait(&format!(
            "{id}#terminal-repair"
        ))
        .await;
        // Conditional on `latest_seq` (not the substantive seq, which ambient
        // events outrun) so anything published since the probe wins.
        if state
            .acp_supervisor
            .publish_repaired_stop_if_seq(
                &id,
                "inferred_prompt_complete",
                latest.latest_seq,
                observed
                    .as_ref()
                    .map(|(admissions, lease)| (lease, *admissions)),
            )
            .await
        {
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

/// Persists the observed park, then retires the worker only if the same lease,
/// admission count and publication sequence still own it.
async fn park_limited_agent_turn(
    state: &Arc<AppState>,
    id: &str,
    info: crate::acp::state::RateLimitInfo,
    identity: Option<Arc<crate::acp::event_sender::NativeAutonomousIdentity>>,
    latest_seq: u64,
    observed: Option<(u64, crate::acp::runner_lifecycle::Lease)>,
) {
    let supervisor = &state.acp_supervisor;
    let status = info.status.clone();
    if observed.as_ref().is_some_and(|(admissions, lease)| {
        lease.has_unsettled_admission()
            || lease.admissions() != *admissions
            || supervisor.running_lease(id).as_ref() != Some(lease)
    }) || !supervisor
        .publish_repaired_rate_limit_if_seq(
            id,
            info,
            identity,
            latest_seq,
            observed
                .as_ref()
                .map(|(admissions, lease)| (lease, *admissions)),
        )
        .await
    {
        return;
    }
    use crate::acp::supervisor::SupervisorError;
    // The stop publishes the `rate_limited` terminal itself.
    if let Some((admissions, lease)) = &observed {
        match supervisor
            .shutdown_rate_limited(id, (lease, *admissions), latest_seq + 1)
            .await
        {
            Ok(()) => {}
            Err(SupervisorError::Superseded(_)) => return,
            Err(e) => {
                tracing::warn!(target: "acp.supervisor", session = %id, "terminal-repair: usage-limit stop failed: {e}");
                return;
            }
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

// Waits armed by a previous process must not hold its replacement.
pub(super) fn process_start_ms(id: &str) -> i64 {
    crate::process::worker_registry::load(id)
        .ok()
        .flatten()
        .and_then(|record| i64::try_from(record.started_at).ok())
        .map_or(0, |secs| secs.saturating_mul(1000))
}

/// Whether a running worker holds work that stopping it would lose. A failed probe counts as
/// busy so live work is never stopped.
pub(crate) async fn holds_worker(state: &AppState, id: &str) -> bool {
    super::query_flushed(
        &state.acp_supervisor,
        &state.acp_event_store,
        id,
        "live work",
        |store, id| {
            !matches!(store.holds_live_work(id), Ok(Known(false)))
                || store.awaits_background_wake(id, process_start_ms(id)) != Some(false)
        },
    )
    .await
    .unwrap_or(true)
}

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
    for (id, profile) in candidates {
        let idle_secs = idle_by_profile.get(&profile).copied().unwrap_or(0);
        if idle_secs == 0 {
            continue;
        }
        let Some(submission) = state.session_service.try_prompt_submission(&id).await else {
            continue;
        };
        #[cfg(test)]
        let probe_gate = { IDLE_PROBE_GATE.lock().unwrap().take() };
        #[cfg(test)]
        if let Some((entered, release)) = probe_gate {
            _ = entered.send(());
            _ = release.await;
        }
        if !matches!(
            try_query_flushed(state, &id, "idle-reap quota hold", |store, id| store
                .rate_limit_park(id),)
            .await,
            Some(Ok(Known(None)))
        ) {
            continue;
        }
        let Some((lease, activity_seq)) = state.acp_supervisor.idle_observation(&id) else {
            continue;
        };
        let admissions = lease.admissions();
        let Some(scope) = lease.native_scope().ok().flatten() else {
            continue;
        };
        let probe = try_query_flushed(state, &id, "idle-reap eligibility", |store, id| {
            (
                store
                    .last_event_at_for_sessions(&[id.to_owned()])
                    .remove(id),
                store.holds_live_work(id),
                store.has_open_tool_call_in_epoch(id),
                store.awaits_background_wake(id, process_start_ms(id)) != Some(false)
                    || !store.unresolved_approval_nonces(id).is_empty()
                    || !store.unresolved_elicitation_nonces(id).is_empty(),
                store.latest_reply_id(id),
            )
        })
        .await;
        let Some((latest, holds_live_work, open_tool, awaiting_user, reply_id)) = probe else {
            continue;
        };
        let last_ms = latest.map(|last| last.max(lease.idle_baseline_ms()));
        if open_tool
            || awaiting_user
            || !should_auto_stop(
                crate::time::Timestamp::now().as_millis(),
                last_ms,
                idle_secs,
                !matches!(holds_live_work, Ok(Known(false))),
            )
        {
            continue;
        }
        if !state
            .acp_supervisor
            .begin_idle_stop(&lease, activity_seq, reply_id.as_deref())
            .await
        {
            continue;
        }
        let receipt = match state.session_service.mark_idle_dormant(&id, scope).await {
            Ok(Some(receipt)) => receipt,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(target: "acp.supervisor", session = %id, %error,
                    "idle dormancy persistence declined; worker retained");
                continue;
            }
        };
        #[cfg(test)]
        let gate = { IDLE_DECISION_GATE.lock().unwrap().take() };
        #[cfg(test)]
        if let Some((entered, release)) = gate {
            _ = entered.send(());
            _ = release.await;
        }
        match state
            .acp_supervisor
            .shutdown_idle(&id, (&lease, admissions), activity_seq, receipt.stamp)
            .await
        {
            Ok(retirement) => {
                drop(receipt);
                drop(submission);
                state
                    .acp_supervisor
                    .settle_idle_retirement(retirement)
                    .await;
                tracing::info!(target: "acp.supervisor", session = %id, idle_secs,
                    "accepted idle structured worker retirement");
            }
            Err(error) => {
                if let Err(rollback) = state
                    .session_service
                    .rollback_idle_dormancy(&id, receipt)
                    .await
                {
                    tracing::warn!(target: "acp.supervisor", session = %id, %rollback,
                        "idle dormancy rollback remains unconfirmed");
                }
                tracing::debug!(target: "acp.supervisor", session = %id, %error,
                    "idle retirement declined; newer activity or ownership retained");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::Event;

    async fn wait_for_worker_sequence(state: &AppState, id: &str, expected: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if state
                    .acp_supervisor
                    .idle_observation(id)
                    .is_some_and(|(_, seq)| seq >= expected)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual worker publication reaches the activity fence");
    }

    /// A prompt resuming a long-quiet session has no newer event until its
    /// worker is ready, so neither the start nor a fresh epoch reads as idle,
    /// and a stop claims only the epoch the reaper observed (#4990).
    #[tokio::test]
    #[serial_test::serial]
    async fn reaper_stops_only_an_idle_running_epoch() {
        use crate::acp::event_store::ControlKnowledge::{Indeterminate, Known};
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                for case in ["fresh", "idle", "unknown", "prompt_pending"] {
                    let live = managed_idle_session(scope, case).await;
                    let id = live.id().to_owned();
                    if case == "fresh" {
                        live.client
                            .lease
                            .test_backdate_idle_baseline(crate::time::Timestamp::now().as_millis());
                    } else if case == "prompt_pending" {
                        live.state.acp_supervisor.test_note_admission(&id);
                    } else if case == "unknown" {
                        let retained = live.state.acp_event_store.highest_seq(&id).unwrap();
                        live.state
                            .acp_event_store
                            .test_conn()
                            .execute(
                                "DELETE FROM acp_events WHERE session_id=?1 AND seq<?2",
                                rusqlite::params![id, i64::try_from(retained).unwrap()],
                            )
                            .unwrap();
                        live.state.acp_event_store.control_cache().forget(&id);
                        assert!(matches!(
                            live.state.acp_event_store.rate_limit_park(&id).unwrap(),
                            Indeterminate
                        ));
                    } else {
                        assert!(matches!(
                            live.state.acp_event_store.rate_limit_park(&id).unwrap(),
                            Known(None)
                        ));
                    }
                    reap_idle_workers(&live.state).await;
                    let dormant = live
                        .state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .is_idle_dormant();
                    assert_eq!(dormant, case == "idle");
                    if case != "idle" {
                        assert_eq!(
                            live.state.acp_supervisor.current_lease(&id),
                            Some(live.client.lease.clone())
                        );
                    }
                    assert_eq!(
                        live.native
                            .requests()
                            .iter()
                            .filter(|method| *method == "session/new")
                            .count(),
                        1
                    );
                    assert!(!live
                        .native
                        .requests()
                        .iter()
                        .any(|method| method == "session/load"));
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn automatic_retirement_keeps_a_claude_conversation_until_it_is_saved() {
        use crate::acp::mcp_stamp::McpStamp;
        use crate::server::managed::with_managed;
        use crate::session::Storage;

        with_managed(|scope| {
            Box::pin(async move {
                let storage = Storage::open_reference("test").unwrap();
                for reason in ["idle", "mcp"] {
                    let (mut live, prompt) = start_managed_idle_turn(scope, reason, true).await;
                    assert_eq!(prompt["params"]["sessionId"], live.sid);
                    finish_managed_idle_turn(&mut live, &prompt).await;
                    let id = live.id();
                    let supervisor = &live.state.acp_supervisor;
                    let lease = &live.client.lease;
                    assert!(!holds_worker(&live.state, id).await);

                    for saved in [false, true] {
                        if saved {
                            live.save_claude_transcript();
                        }
                        assert_eq!(supervisor.has_native_save_evidence(lease).await, saved);
                        if reason == "mcp" {
                            assert_mcp_retirement(&live, saved).await;
                        } else {
                            reap_idle_workers(&live.state).await;
                        }
                        assert_eq!(
                            supervisor.running_lease(id),
                            (!saved).then(|| lease.clone())
                        );
                        assert_eq!(McpStamp::reload_held(id), saved && reason == "mcp");
                        let row = storage
                            .load()
                            .unwrap()
                            .into_iter()
                            .find(|row| row.id == id)
                            .unwrap();
                        row.require_resolved_acp_selection().unwrap();
                        assert_eq!(row.acp_session_id.as_deref(), Some(live.sid.as_str()));
                        assert_eq!(row.is_idle_dormant(), saved && reason == "idle");
                    }
                    let mut requests = live.native.requests();
                    requests.retain(|method| {
                        matches!(
                            method.as_str(),
                            "session/new" | "session/load" | "session/prompt"
                        )
                    });
                    assert_eq!(requests, ["session/new", "session/prompt"]);
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn automatic_retirement_requires_the_packaged_launch_and_its_selected_transcript() {
        use crate::acp::mcp_stamp::McpStamp;
        use crate::server::{managed::with_managed, test_support::managed_packaged_claude_session};
        use crate::session::{capture::store, Storage};

        with_managed(|scope| {
            Box::pin(async move {
                crate::session::config::update_config(|config| config.acp.auto_stop_idle_secs = 60)
                    .unwrap();
                crate::server::test_support::refresh_canonical_metadata_for_test(&scope.state).await;
                let storage = Storage::open_reference("test").unwrap();
                for reason in ["opaque", "cli-override", "idle", "mcp"] {
                    let attested = matches!(reason, "idle" | "mcp");
                    let folder = scope.tempdir();
                    crate::session::config::update_config(|config| {
                        config.environment = if reason == "cli-override" {
                            vec!["CLAUDE_CODE_EXECUTABLE=/unverified/claude".into()]
                        } else {
                            Vec::new()
                        };
                    })
                    .unwrap();
                    crate::server::test_support::refresh_canonical_metadata_for_test(&scope.state)
                        .await;
                    let mut live = managed_packaged_claude_session(
                        scope,
                        reason,
                        folder.path().into(),
                        reason != "opaque",
                    )
                    .await;
                    let request = live.start_prompt("save this exact conversation").await;
                    packaged_reply(&live, "msg_packaged_1", "first packaged reply").await;
                    finish_managed_idle_turn(&mut live, &request).await;
                    if attested {
                        assert!(live.state.acp_supervisor.has_native_save_evidence(&live.client.lease).await);
                        let request = live.start_prompt("reply without flushing the transcript").await;
                        packaged_reply(&live, "msg_packaged_2", "latest packaged reply").await;
                        finish_managed_idle_turn(&mut live, &request).await;
                    }
                    let id = live.id();
                    let supervisor = &live.state.acp_supervisor;
                    let lease = &live.client.lease;
                    let row = || storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
                    let saved = row();
                    assert_eq!(saved.acp_session_id.as_deref(), Some(live.sid.as_str()));
                    assert!(saved.agent_session_binding.is_none(), "not a Terminal binding");
                    let cwd = std::path::Path::new(&saved.project_path).canonicalize().unwrap();
                    let transcript = store::transcript_path(
                        store::transcript_layout("claude").unwrap(), folder.path(),
                        cwd.to_str().unwrap(), &live.sid,
                    );
                    let first = std::fs::read(&transcript).expect("the launched CLI wrote the transcript");
                    let receipt = live.client.original_request_context().unwrap().receipt.unwrap();
                    assert_eq!(receipt.store.is_some(), attested);
                    assert_eq!(
                        saved.selected_claude_store_pin().map(|pin| pin.store),
                        attested.then(|| folder.path().to_owned()),
                    );

                    if attested {
                        // The file still has the same SID and a complete earlier reply.
                        assert!(!supervisor.has_native_save_evidence(lease).await);
                        if reason == "idle" {
                            reap_idle_workers(&live.state).await;
                        } else {
                            assert_mcp_retirement(&live, false).await;
                        }
                        assert_eq!(supervisor.running_lease(id).as_ref(), Some(lease));
                        let mut complete = first;
                        let second = serde_json::json!({"type":"assistant", "sessionId":live.sid,
                            "message":{"id":"msg_packaged_2", "role":"assistant", "content":[
                                {"type":"text", "text":"latest packaged reply"}
                            ]}});
                        serde_json::to_writer(&mut complete, &second).unwrap();
                        complete.push(b'\n');
                        std::fs::remove_file(&transcript).unwrap();
                        assert!(!supervisor.has_native_save_evidence(lease).await);
                        let mut torn = complete.clone();
                        torn.remove(torn.len() - 2); // Keep the newline, remove only the last brace.
                        std::fs::write(&transcript, torn).unwrap();
                        assert!(!supervisor.has_native_save_evidence(lease).await);
                        let wrong = String::from_utf8_lossy(&complete)
                            .replace(live.sid.as_str(), "other-sid");
                        std::fs::write(&transcript, wrong).unwrap();
                        assert!(!supervisor.has_native_save_evidence(lease).await);
                        if reason == "idle" {
                            reap_idle_workers(&live.state).await;
                        } else {
                            assert_mcp_retirement(&live, false).await;
                        }
                        assert_eq!(supervisor.running_lease(id).as_ref(), Some(lease));
                        std::fs::write(&transcript, &complete).unwrap();
                    }
                    assert_eq!(supervisor.has_native_save_evidence(lease).await, attested);
                    if reason == "mcp" {
                        assert_mcp_retirement(&live, true).await;
                    } else {
                        reap_idle_workers(&live.state).await;
                    }
                    assert_eq!(supervisor.running_lease(id), (!attested).then(|| lease.clone()));
                    assert_eq!(row().is_idle_dormant(), reason == "idle");
                    assert_eq!(McpStamp::reload_held(id), reason == "mcp");
                    assert_eq!(row().acp_session_id.as_deref(), Some(live.sid.as_str()));
                    if reason == "mcp" {
                        // The managed harness does not run reconciliation for the old owner's ACK.
                        live.client.shutdown().await.expect("settle the captured MCP predecessor");
                        assert!(supervisor.current_lease(id).is_none());
                        assert!(McpStamp::reload_held(id));
                        let drift = scope.tempdir();
                        std::env::set_var("CLAUDE_CONFIG_DIR", drift.path());
                        let sid = live.sid.clone();
                        let (mut config, native) = scope.native_peer(cwd, "claude", "claude", move |request| {
                            let result = match request["method"].as_str().unwrap() {
                                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                                "session/load" => {
                                    assert_eq!(request["params"]["sessionId"], sid);
                                    serde_json::json!({})
                                }
                                method => panic!("the replacement must only Load: {method}"),
                            };
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                        });
                        let launcher = &receipt.store.as_ref().unwrap().configuration[0].path;
                        scope.use_packaged_claude(&mut config, true, launcher.parent());
                        let events = scope.bind_external_launch(id, config);
                        let trigger = super::super::resume::trigger_resume_background(
                            &live.state.session_service,
                            id,
                            crate::process::worker_registry::ResumeAuthority::Automatic,
                            crate::server::sandbox_login::LaunchOrigin::Unattended,
                            None,
                        ).await.unwrap();
                        assert!(matches!(trigger, super::super::resume::ResumeTrigger::Started));
                        let replacement = scope.observe_external_resume(id.to_owned(), events).await;
                        replacement.ready().await;
                        let receipt = replacement.original_request_context().unwrap().receipt.unwrap();
                        assert_eq!(receipt.store.as_ref().unwrap().stores, [folder.path().to_owned()]);
                        assert_eq!(receipt.store.as_ref().unwrap().configuration[0].path, *launcher);
                        assert_eq!(native.requests(), ["initialize", "session/load"]);
                        let loaded: serde_json::Value = serde_json::from_slice(
                            &std::fs::read(folder.path().join("fixture-loaded-reply.json")).unwrap(),
                        ).unwrap();
                        assert_eq!(loaded["id"], "msg_packaged_2");
                        assert_eq!(loaded["content"][0]["text"], "latest packaged reply");
                        assert!(!drift.path().join("fixture-loaded-reply.json").exists());
                    }
                }
            })
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_sandboxed_worker_stops_once_its_container_shows_the_conversation_saved() {
        use crate::acp::acp_client::{SessionSandbox, TEST_LAUNCH_SANDBOX};
        use crate::acp::supervisor::{Observed, SupervisorError};
        use crate::process::worker_registry;
        use crate::server::managed::with_managed;
        use crate::session::capture::store;
        use crate::session::test_support::local_exec_container_runtime;

        with_managed(|scope| {
            Box::pin(async move {
                let root = scope.tempdir();
                let (_runtime, execs, _) = local_exec_container_runtime(root.path());
                let info = serde_json::from_value(serde_json::json!({"enabled": true,
                    "image": "alpine", "container_name": "aoe-sandbox-idle",
                    "container_workdir": "/workspace/p"}))
                .unwrap();
                let sandbox =
                    SessionSandbox::from_info(&info, root.path(), root.path(), None).unwrap();
                *TEST_LAUNCH_SANDBOX.lock().unwrap() = Some(sandbox);
                let (mut live, prompt) = start_managed_idle_turn(scope, "sandbox", true).await;
                reply(&live, "msg_1").await;
                finish_managed_idle_turn(&mut live, &prompt).await;
                let (id, lease) = (live.id().to_owned(), live.client.lease.clone());
                let state = live.state.clone();
                let supervisor = &state.acp_supervisor;
                idle_pass(&live).await;
                idle_pass(&live).await;
                assert!(execs.exists(), "the container was asked");
                assert_eq!(
                    supervisor.running_lease(&id),
                    Some(lease.clone()),
                    "unsaved"
                );

                let transcript = store::transcript_path(
                    store::transcript_layout("claude").unwrap(),
                    std::env::var("CLAUDE_CONFIG_DIR").unwrap().as_ref(),
                    "/workspace/p",
                    &live.sid,
                );
                std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                let line = |id| {
                    format!(
                        "{}\n",
                        serde_json::json!({"message": {"id": id, "content": [{"type": "text", "text": id}]}})
                    )
                };
                std::fs::write(&transcript, line("msg_1")).unwrap();
                let (_, seq) = supervisor.idle_observation(&id).unwrap();
                live.client.test_note_sandbox_save("another", seq);
                idle_pass(&live).await;
                assert_eq!(
                    supervisor.running_lease(&id),
                    Some(lease.clone()),
                    "other id"
                );

                assert_mcp_retirement(&live, false).await;
                let mut record = worker_registry::load(&id).unwrap().unwrap();
                record.build_version.push_str("-stale");
                worker_registry::save(&record).unwrap();
                let observed = Observed {
                    lease: &lease,
                    admissions: lease.admissions(),
                    latest_seq: supervisor.settled_seq(&id),
                };
                let update = supervisor
                    .shutdown_stale_build(&id, observed, lease.spawned_runner().unwrap())
                    .await;
                assert!(
                    matches!(update, Err(SupervisorError::Superseded(_))),
                    "{update:?}"
                );

                let prompt = live.start_prompt("newer activity").await;
                reply(&live, "msg_2").await;
                finish_managed_idle_turn(&mut live, &prompt).await;
                idle_pass(&live).await;
                assert_eq!(
                    supervisor.running_lease(&id),
                    Some(lease.clone()),
                    "older answer"
                );
                idle_pass(&live).await;
                assert_eq!(
                    supervisor.running_lease(&id),
                    Some(lease.clone()),
                    "second turn unsaved"
                );

                let saved = line("msg_1") + &line("msg_2");
                std::fs::write(&transcript, &saved).unwrap();
                idle_pass(&live).await;
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                *IDLE_DECISION_GATE.lock().unwrap() = Some((entered_tx, release_rx));
                let refuse = async {
                    tokio::time::timeout(Duration::from_secs(5), entered_rx)
                        .await
                        .unwrap()
                        .unwrap();
                    let busy = worker_registry::try_registry_lock(&id).unwrap().unwrap();
                    release_tx.send(()).unwrap();
                    busy
                };
                let (_, busy) = tokio::join!(idle_pass(&live), refuse);
                drop(busy);
                std::fs::write(&transcript, "").unwrap();
                idle_pass(&live).await;
                idle_pass(&live).await;
                assert_eq!(
                    supervisor.running_lease(&id),
                    Some(lease),
                    "emptied after a refused stop"
                );

                std::fs::write(&transcript, &saved).unwrap();
                idle_pass(&live).await;
                idle_pass(&live).await;
                assert_eq!(supervisor.running_lease(&id), None);
            })
        })
        .await;
    }

    async fn reply(live: &crate::server::test_support::ManagedControlSession, message_id: &str) {
        packaged_reply(live, message_id, message_id).await;
    }

    async fn packaged_reply(
        live: &crate::server::test_support::ManagedControlSession,
        message_id: &str,
        text: &str,
    ) {
        live.native
            .send(
                serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk",
                        "messageId":message_id,"content":{"type":"text","text":text}}
                }}),
            )
            .await;
    }

    async fn idle_pass(live: &crate::server::test_support::ManagedControlSession) {
        reap_idle_workers(&live.state).await;
        crate::server::api::sessions::tests::wait_for("the sandbox check", || {
            !live.client.sandbox_check_running()
        })
        .await;
    }

    async fn assert_mcp_retirement(
        live: &crate::server::test_support::ManagedControlSession,
        saved: bool,
    ) {
        use crate::acp::supervisor::{Observed, SupervisorError};
        let supervisor = &live.state.acp_supervisor;
        let lease = &live.client.lease;
        let id = live.id();
        let observed = Observed {
            lease,
            admissions: lease.admissions(),
            latest_seq: supervisor.settled_seq(id),
        };
        let result = supervisor
            .shutdown_for_reload(id, observed, supervisor.mcp_revision())
            .await;
        if saved {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(SupervisorError::Superseded(_))),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn admitted_unpublished_prompt_vetoes_observed_idle_retirement() {
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let live = managed_idle_session(scope, "idle-unpublished-admission").await;
                let id = live.id().to_owned();
                let lease = live.client.lease.clone();
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                let release = scope.hold_release(release_tx);
                *IDLE_DECISION_GATE.lock().unwrap() = Some((entered_tx, release_rx));
                let state = live.state.clone();
                let reaper = scope.spawn_helper(async move {
                    reap_idle_workers(&state).await;
                });
                tokio::time::timeout(Duration::from_secs(5), entered_rx)
                    .await
                    .unwrap()
                    .unwrap();
                let before = live.state.acp_event_store.highest_seq(&id).unwrap();
                live.state.acp_supervisor.test_note_admission(&id);
                assert_eq!(live.state.acp_event_store.highest_seq(&id).unwrap(), before);
                assert!(release.release());
                reaper.await.unwrap();
                assert_eq!(live.state.acp_supervisor.current_lease(&id), Some(lease));
                let row = live
                    .state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                let durable = crate::session::Storage::open_reference("test")
                    .unwrap()
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert!(row.idle_dormant_since.is_none());
                assert!(durable.idle_dormant_since.is_none());
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn same_lease_worker_activity_cancels_idle_decision_without_losing_queued_intent() {
        use crate::server::managed::with_managed;
        with_managed(|scope| Box::pin(async move {
            let live = managed_idle_session(scope, "idle-worker-activity").await;
            let id = live.id().to_owned();
            let lease = live.client.lease.clone();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let release = scope.hold_release(release_tx);
            *IDLE_DECISION_GATE.lock().unwrap() = Some((entered_tx, release_rx));
            let state = live.state.clone();
            let reaper = scope.spawn_helper(async move { reap_idle_workers(&state).await; });
            tokio::time::timeout(Duration::from_secs(5), entered_rx).await.unwrap().unwrap();
            assert!(live.state.session_service.try_prompt_submission(&id).await.is_none());
            let old_stamp = live.state.instances.read().await.iter().find(|row| row.id == id).unwrap().idle_dormant_since.unwrap();
            let storage = crate::session::Storage::open_reference("test").unwrap();
            assert_eq!(storage.load().unwrap().iter().find(|row| row.id == id).unwrap().idle_dormant_since, Some(old_stamp));
            let before = live.state.acp_event_store.highest_seq(&id).unwrap();
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"late native output"}}
            }})).await;
            wait_for_worker_sequence(&live.state, &id, before+1).await;
            let state = live.state.clone();
            let queue_id = id.clone();
            let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
            let queued_task = scope.spawn_helper(async move {
                let queued = state.session_service.enqueue_prompt(&queue_id, "queued-after-idle-probe".into(),
                    "keep this intent".into(), Vec::new(), None, crate::server::session_service::QueueSender::default()).await.unwrap();
                queued_tx.send(queued).unwrap();
            });
            assert!(release.release());
            reaper.await.unwrap();
            queued_task.await.unwrap();
            let queued = queued_rx.await.unwrap();
            assert_eq!(live.state.acp_supervisor.current_lease(&id), Some(lease));
            let memory = live.state.instances.read().await.iter().find(|row| row.id == id).unwrap().clone();
            let durable = storage.load().unwrap().into_iter().find(|row| row.id == id).unwrap();
            for row in [&memory, &durable] {
                assert!(row.idle_dormant_since.is_none());
                assert_eq!(row.queued_prompts.as_slice(), std::slice::from_ref(&queued));
            }
            assert!(live.state.session_service.try_prompt_submission(&id).await.is_some());
        })).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_running_child_holds_the_session_until_it_idles() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::state::SubagentState;
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = managed_idle_session(scope, "idle-child").await;
                let id = live.id().to_owned();
                for (wire_state, observed, holds) in [
                    ("running", SubagentState::Running, true),
                    ("idle", SubagentState::Idle, false),
                ] {
                    live.native
                        .send(serde_json::json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": {"sessionId": live.sid, "update": {
                                "sessionUpdate": "subagent_update", "sessionId": "child",
                                "state": {"state": wire_state}, "background": true
                            }}
                        }))
                        .await;
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            let event = live.client.next_event().await.expect("child update");
                            if matches!(event, crate::acp::Event::SubagentUpdated { subagent, .. }
                                if subagent.state == observed)
                            {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("announced child activity reaches the durable view");
                    live.state
                        .acp_supervisor
                        .flush_session_events(&id)
                        .await
                        .unwrap();
                    live.make_quota_due();
                    assert_eq!(
                        live.state.acp_event_store.holds_live_work(&id).unwrap(),
                        Known(holds)
                    );
                    reap_idle_workers(&live.state).await;
                    let rows = live.state.instances.read().await;
                    assert_eq!(
                        rows.iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .is_idle_dormant(),
                        !holds,
                    );
                }
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_substantive_completion_before_sequence_capture_vetoes_idle_retirement() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = managed_idle_session(scope, "idle-fresh-completion").await;
                let id = live.id().to_owned();
                let lease = live.client.lease.clone();
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                let release = scope.hold_release(release_tx);
                *IDLE_PROBE_GATE.lock().unwrap() = Some((entered_tx, release_rx));
                let state = live.state.clone();
                let reaper = scope.spawn_helper(async move {
                    reap_idle_workers(&state).await;
                });
                tokio::time::timeout(Duration::from_secs(5), entered_rx)
                    .await
                    .unwrap()
                    .unwrap();
                // The reaper owns the submission lock here. Agent-initiated
                // output can still arrive without submitting another prompt.
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"new substantive output"}}
                }})).await;
                live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":live.sid,"update":{"sessionUpdate":"usage_update","used":10,"size":100,
                        "cost":{"amount":0.1,"currency":"USD"}}
                }})).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if matches!(live.client.next_event().await.unwrap(), Event::UsageUpdated { .. }) {
                            break;
                        }
                    }
                }).await.unwrap();
                assert_eq!(
                    live.state.acp_event_store.has_in_flight_turn(&id).unwrap(),
                    Known(false)
                );
                assert!(release.release());
                reaper.await.unwrap();
                assert_eq!(live.state.acp_supervisor.current_lease(&id), Some(lease));
                assert!(live
                    .state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .idle_dormant_since
                    .is_none());
                assert!(crate::session::Storage::open_reference("test")
                    .unwrap()
                    .load()
                    .unwrap()
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .idle_dormant_since
                    .is_none());
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn idle_mark_and_rollback_decline_replaced_native_ownership_or_newer_state() {
        use crate::server::managed::with_managed;
        use futures_util::FutureExt as _;
        with_managed(|managed| {
            Box::pin(async move {
                for after_mark in [false, true] {
                    for change in [
                        "creation",
                        "generation",
                        "wake",
                        "queue",
                        "profile",
                        "absent",
                    ] {
                        if change == "wake" && !after_mark {
                            continue;
                        }
                        let live = managed_idle_session(managed, change).await;
                        let id = live.id().to_owned();
                        let state = live.state.clone();
                        let lease = live.client.lease.clone();
                        let native_scope = lease.native_scope().unwrap().unwrap();
                        let receipt = if after_mark {
                            Some(
                                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                                    loop {
                                        match state.session_service.mark_idle_dormant(&id, native_scope.clone()).await {
                                            Ok(Some(receipt)) => break receipt,
                                            Ok(None) => {}
                                            Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {}
                                            Err(error) => panic!("idle mark failed: {error:#}"),
                                        }
                                        tokio::task::yield_now().await;
                                    }
                                })
                                .await
                                .unwrap(),
                            )
                        } else {
                            None
                        };
                        let storage = crate::session::Storage::open_reference("test").unwrap();
                        let original_rows = storage.load_instances_complete().unwrap();
                        let mut replacement = original_rows
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .clone();
                        match change {
                            "creation" => {
                                replacement.created_at += crate::time::Duration::new(0, 1)
                            }
                            "generation" => replacement.lifecycle_generation += 1,
                            "wake" => replacement.idle_dormant_since = None,
                            "queue" => {
                                replacement.idle_dormant_since = Some(
                                    crate::time::Timestamp::now()
                                        + crate::time::Duration::seconds(1),
                                );
                                replacement
                                    .queued_prompts
                                    .push(super::super::test_fixtures::queued_prompt());
                            }
                            "profile" | "absent" => {}
                            _ => unreachable!(),
                        }
                        let project = managed.tempdir();
                        let profile = crate::session::get_profile_dir("test").unwrap();
                        let retained = project.path().join("retained-original-profile");
                        if change == "profile" {
                            std::fs::rename(&profile, &retained).unwrap();
                            crate::server::test_support::seed_instances_on_disk_for_test(
                                "test",
                                vec![replacement.clone()],
                            );
                        } else {
                            storage
                                .update_complete(|rows, _| {
                                    rows.retain(|row| row.id != id);
                                    if change != "absent" {
                                        rows.push(replacement.clone());
                                    }
                                    Ok(())
                                })
                                .unwrap();
                        }
                        let checked = std::panic::AssertUnwindSafe(async {
                            let current = crate::session::Storage::open_reference("test").unwrap();
                            let before = current.load_instances_complete().unwrap();
                            if let Some(receipt) = receipt {
                                assert!(
                                    !matches!(
                                        state
                                            .session_service
                                            .rollback_idle_dormancy(&id, receipt)
                                            .await,
                                        Ok(true)
                                    ),
                                    "{change}"
                                );
                            } else {
                                assert!(
                                    !matches!(
                                        state
                                            .session_service
                                            .mark_idle_dormant(&id, native_scope)
                                            .await,
                                        Ok(Some(_))
                                    ),
                                    "{change}"
                                );
                            }
                            assert_eq!(
                                serde_json::to_value(current.load_instances_complete().unwrap())
                                    .unwrap(),
                                serde_json::to_value(before).unwrap(),
                                "{change}, after_mark={after_mark}"
                            );
                            assert_eq!(state.acp_supervisor.current_lease(&id), Some(lease));
                        })
                        .catch_unwind()
                        .await;
                        if change == "profile" {
                            std::fs::remove_dir_all(&profile).unwrap();
                            std::fs::rename(&retained, &profile).unwrap();
                        }
                        storage
                            .update_complete(|rows, _| {
                                *rows = original_rows.clone();
                                Ok(())
                            })
                            .unwrap();
                        if let Err(panic) = checked {
                            std::panic::resume_unwind(panic);
                        }
                    }
                }
            })
        })
        .await;
    }

    /// An agent-initiated turn after the prompt's own `Stopped` ends on the
    /// cost-bearing marker. Unknown, recent, and waiting work must not close.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_repair_publishes_only_for_known_finished_work() {
        use crate::server::managed::with_managed;
        with_managed(|scope| Box::pin(async move {
            for case in ["known", "late-handoff", "unknown", "fresh", "waiting", "sql"] {
                let mut live = managed_idle_session(scope, case).await;
                let id = live.id().to_owned();
                send_maintenance_usage(&live).await;
                await_maintenance_usage(&mut live).await;
                if case != "fresh" { live.make_quota_due(); }
                live.state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap().status =
                    if case == "waiting" { crate::session::Status::Waiting } else { crate::session::Status::Running };
                let mut before = live.state.acp_event_store.highest_seq(&id).unwrap();
                if case == "late-handoff" {
                    assert!(live.state.acp_supervisor.publish_if_seq(
                        &id, &crate::acp::state::test_support::handoff_failed(1), before
                    ));
                    before = live.state.acp_event_store.highest_seq(&id).unwrap();
                }
                if case == "unknown" {
                    live.state.acp_event_store.test_conn().execute("DELETE FROM acp_events WHERE session_id=?1 AND seq<?2",
                        rusqlite::params![id, i64::try_from(before).unwrap()]).unwrap();
                }
                if case == "sql" {
                    live.state.acp_event_store.test_conn().execute_batch("ALTER TABLE acp_rate_limit_budgets RENAME TO hidden_repair_budgets").unwrap();
                }
                live.state.acp_event_store.control_cache().forget(&id);
                repair_missing_terminal(&live.state).await;
                if case == "sql" {
                    live.state.acp_event_store.test_conn().execute_batch("ALTER TABLE hidden_repair_budgets RENAME TO acp_rate_limit_budgets").unwrap();
                }
                let events = live.state.acp_event_store.replay_from(&id, before).unwrap();
                let repaired = events.iter().filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { reason, .. }
                    if reason == "inferred_prompt_complete")).count();
                assert_eq!(repaired, usize::from(matches!(case, "known" | "late-handoff")), "{case}");
                live.client.stop_session().await;
            }
        })).await;
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn pending_sdk_publication_defers_idle_stop() {
        pending_sdk_publication_defers_maintenance(false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn pending_sdk_publication_defers_terminal_repair() {
        pending_sdk_publication_defers_maintenance(true).await;
    }

    async fn pending_sdk_publication_defers_maintenance(repair: bool) {
        use super::super::test_fixtures::Tick;
        use crate::acp::startup_claim::retry_test_gate::RevertGate;
        use crate::server::managed::with_managed;

        with_managed(|scope| Box::pin(async move {
                let mut busy = managed_idle_session(scope, "pending-sdk").await;
                let mut free = managed_idle_session(scope, "independent-maintenance").await;
                let state = busy.state.clone();
                let mut tick = Tick { idle_and_terminal_due: true, ..Default::default() };
                if repair {
                    crate::session::config::update_config(|config| config.acp.auto_stop_idle_secs = 0).unwrap();
                    for live in [&mut busy, &mut free] {
                        send_maintenance_usage(live).await;
                        await_maintenance_usage(live).await;
                        live.make_quota_due();
                        state.instances.write().await.iter_mut().find(|row| row.id == live.id()).unwrap().status =
                            crate::session::Status::Running;
                    }
                }
                let id = busy.id().to_owned();
                let before = state.acp_event_store.highest_seq(&id).unwrap();
                let (gate, entered) = RevertGate::arm(&format!("{id}#sdk-usage"));
                send_maintenance_usage(&busy).await;
                tokio::time::timeout(Duration::from_secs(5), entered).await.unwrap().unwrap();

                tokio::time::timeout(Duration::from_secs(5), tick.run_with_rate_limit_pass_due(&state))
                    .await.expect("one pending SDK item cannot block maintenance for another Session");
                assert_eq!(state.acp_supervisor.running_lease(&id), Some(busy.client.lease.clone()));
                assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), before);
                let retired_or_repaired = |id, reason| state.acp_event_store.replay_from(id, 0).unwrap().iter()
                    .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { reason: got, .. } if got == reason))
                    .count();
                let reason = if repair { "inferred_prompt_complete" } else { "idle_auto_stop" };
                assert_eq!(retired_or_repaired(free.id(), reason), 1);
                gate.release();

                await_maintenance_usage(&mut busy).await;
                busy.make_quota_due();
                if repair {
                    let (probe, captured) = RevertGate::arm(&format!("{id}#terminal-repair"));
                    state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap().status =
                        crate::session::Status::Running;
                    let mut pass = Box::pin(tick.run_with_rate_limit_pass_due(&state));
                    tokio::select! {
                        result = tokio::time::timeout(Duration::from_secs(5), captured) => result.unwrap().unwrap(),
                        () = &mut pass => panic!("the repair did not reach writer admission"),
                    }
                    let (sdk, entered) = RevertGate::arm(&format!("{id}#sdk-usage"));
                    send_maintenance_usage(&busy).await;
                    tokio::time::timeout(Duration::from_secs(5), entered).await.unwrap().unwrap();
                    probe.release();
                    tokio::time::timeout(Duration::from_secs(5), pass).await.unwrap();
                    assert_eq!(retired_or_repaired(&id, reason), 0);
                    sdk.release();
                    await_maintenance_usage(&mut busy).await;
                    busy.make_quota_due();
                    state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap().status =
                        crate::session::Status::Running;
                }
                tick.run_with_rate_limit_pass_due(&state).await;
                assert_eq!(retired_or_repaired(&id, reason), 1);
                busy.client.shutdown().await.unwrap();
                free.client.shutdown().await.unwrap();
        })).await;
    }

    async fn send_maintenance_usage(live: &crate::server::test_support::ManagedControlSession) {
        live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
            "sessionId":live.sid,"update":{"sessionUpdate":"usage_update","used":10,"size":100,
                "cost":{"amount":0.1,"currency":"USD"}}
        }})).await;
    }

    async fn await_maintenance_usage(
        live: &mut crate::server::test_support::ManagedControlSession,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                live.client.next_event().await.unwrap(),
                Event::UsageUpdated { .. }
            ) {}
            live.state
                .acp_supervisor
                .flush_session_events(live.id())
                .await
                .unwrap();
        })
        .await
        .expect("the original SDK receipt reaches the journal");
    }

    async fn managed_idle_session(
        scope: &mut crate::server::managed::ManagedScope,
        label: &str,
    ) -> crate::server::test_support::ManagedControlSession {
        managed_idle_session_with_autonomous(scope, label, true).await
    }

    async fn managed_idle_session_with_autonomous(
        scope: &mut crate::server::managed::ManagedScope,
        label: &str,
        negotiated: bool,
    ) -> crate::server::test_support::ManagedControlSession {
        let (mut live, request) = start_managed_idle_turn(scope, label, negotiated).await;
        live.save_claude_transcript();
        finish_managed_idle_turn(&mut live, &request).await;
        live
    }

    async fn start_managed_idle_turn(
        scope: &mut crate::server::managed::ManagedScope,
        label: &str,
        negotiated: bool,
    ) -> (
        crate::server::test_support::ManagedControlSession,
        serde_json::Value,
    ) {
        use crate::server::test_support::{
            managed_control_session, managed_control_session_without_autonomous,
        };
        crate::session::config::update_config(|config| config.acp.auto_stop_idle_secs = 60)
            .unwrap();
        crate::server::test_support::refresh_canonical_metadata_for_test(&scope.state).await;
        let mut live = if negotiated {
            managed_control_session(scope, label, "claude", None).await
        } else {
            managed_control_session_without_autonomous(scope, label).await
        };
        let request = live.start_prompt("establish a real completed turn").await;
        (live, request)
    }

    async fn finish_managed_idle_turn(
        live: &mut crate::server::test_support::ManagedControlSession,
        request: &serde_json::Value,
    ) {
        live.finish_prompt(request, None).await;
        live.state
            .acp_supervisor
            .flush_session_events(live.id())
            .await
            .unwrap();
        live.make_quota_due();
        live.client.lease.test_backdate_idle_baseline(
            (crate::time::Timestamp::now() - crate::time::Duration::hours(1)).as_millis(),
        );
    }
    /// The production #5990 transcript survives a retained reattach and parks.
    /// Only a fresh, admitted load of its exact conversation may receive continue.
    #[tokio::test]
    #[serial_test::serial]
    async fn terminal_repair_stops_the_worker_of_a_limited_agent_turn() {
        use crate::server::managed::with_managed;

        with_managed(|scope| {
            Box::pin(async move {
                const LIMIT: &str = "You've hit your 5-hour limit · resets 10pm (America/New_York) · out of usage credits";
                let mut deferred_for_ack = false;
                for (label, negotiated, autonomous, admitted_unstored) in [
                    ("qualified-quota", true, true, false),
                    ("unsettled-admission", true, true, true),
                    ("negotiated-without-run", true, false, false),
                    ("legacy-quota", false, false, false),
                    ("proxy-claimed-quota", false, false, false),
                    ("legacy-reattach", false, false, false),
                    ("legacy-unsettled-admission", false, false, true),
                    ("legacy-mixed-output", false, false, false),
                    ("legacy-completed-tool", false, false, false),
                ] {
                    let mut live = managed_idle_session_with_autonomous(scope, label, negotiated).await;
                    let id = live.id().to_owned();
                    if autonomous {
                        live.native.send(serde_json::json!({
                            "jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                            "params":{"version":1,"sessionId":live.sid,
                                "runId":uuid::Uuid::new_v4(),"source":"irc"}
                        })).await;
                    }
                    let prefix = match label {
                        "legacy-mixed-output" => vec![serde_json::json!({
                            "sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text":"This is a quote, not an actual limit: "}
                        })],
                        "legacy-completed-tool" => vec![
                            serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"finished-tool",
                                "title":"Inspect status","status":"in_progress"}),
                            serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":"finished-tool",
                                "status":"completed"}),
                        ],
                        _ => Vec::new(),
                    };
                    for update in prefix.into_iter().chain([
                        serde_json::json!({"sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text": LIMIT}}),
                        serde_json::json!({"sessionUpdate":"usage_update","used":1,"size":10,
                            "cost":{"amount":0.1,"currency":"USD"}}),
                    ]) {
                        live.native.send(serde_json::json!({
                            "jsonrpc":"2.0","method":"session/update",
                            "params":{"sessionId":live.sid,"update":update}
                        })).await;
                    }
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            if matches!(
                                live.client.next_event().await.expect("Native publication"),
                                Event::UsageUpdated { usage } if usage.used == 1
                            ) {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("usage reaches the durable log");

                    if label == "legacy-reattach" {
                        let before_attach = live.state.acp_event_store.highest_seq(&id).unwrap();
                        live.client = scope.adopt(live.client, false).await;
                        live.client.ready().await;
                        live.state = live.client.app_state();
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                if matches!(
                                    live.client.next_event().await.expect("retained publication"),
                                    Event::AcpSessionAssigned { acp_session_id, connection_ready: true, .. }
                                        if acp_session_id == live.sid
                                ) {
                                    break;
                                }
                            }
                        })
                        .await
                        .expect("retained controller durably reassigns the original SID");
                        assert!(live.state.acp_event_store.replay_from(&id, before_attach).unwrap()
                            .iter().any(|row| matches!(row.event.as_ref(),
                                Event::AcpSessionAssigned { acp_session_id, .. } if acp_session_id == &live.sid)));
                    }

                    let state = &live.state;
                    let sup = &state.acp_supervisor;
                    sup.flush_session_events(&id).await.unwrap();
                    let store = &state.acp_event_store;
                    let claimed = label == "proxy-claimed-quota";
                    if claimed {
                        sup.test_claim_rate_limit(&id).await;
                    }
                    if negotiated {
                        assert_eq!(store.has_open_agent_turn(&id).unwrap(), Known(autonomous));
                    }
                    let admission = admitted_unstored.then(|| {
                        sup.test_note_admission(&id).expect("same worker owns admission")
                    });
                    live.client.lease.test_backdate_idle_baseline(
                        (crate::time::Timestamp::now() - crate::time::Duration::hours(1))
                            .as_millis(),
                    );
                    live.make_quota_due();
                    state.instances.write().await.iter_mut().find(|row| row.id == id)
                        .unwrap().status = crate::session::Status::Running;
                    let before = store.highest_seq(&id).unwrap();
                    let should_park = matches!(label, "qualified-quota" | "legacy-quota" | "legacy-reattach");
                    if should_park {
                        assert!(store.terminal_repair_limit(&id, before - 1).unwrap().is_none());
                    }
                    if label == "legacy-completed-tool" {
                        assert!(!store.has_open_tool_call_in_epoch(&id));
                    }
                    let probed = store.terminal_repair_limit(&id, before).unwrap();
                    if admitted_unstored || should_park || claimed {
                        let limit = probed.expect(label);
                        assert_eq!(limit.info.status, LIMIT);
                        assert_eq!(limit.autonomous.is_some(), autonomous);
                    } else {
                        assert!(probed.is_none(), "{label}");
                    }
                    repair_missing_terminal(state).await;
                    drop(admission);

                    let tail = store.replay_from(&id, before).unwrap();
                    if !should_park {
                        assert!(sup.is_running(&id).await, "{label}");
                        assert!(matches!(store.rate_limit_park(&id).unwrap(), Known(None)));
                        assert!(!tail.iter().any(|row| matches!(
                            row.event.as_ref(), Event::RateLimit { .. }
                        )));
                        if admitted_unstored {
                            assert!(tail.is_empty(), "{label}");
                        }
                        if claimed {
                            assert!(tail.iter().any(|row| matches!(
                                row.event.as_ref(), Event::Stopped { reason, .. }
                                    if reason == "inferred_prompt_complete"
                            )));
                        }
                        live.client.stop_session().await;
                        continue;
                    }

                    assert!(!sup.is_running(&id).await, "{label}: quota retirement did not settle");
                    let quota = tail.iter().position(|row| matches!(
                        row.event.as_ref(), Event::RateLimit { info } if info.kind == "rate_limit"
                    )).expect("the owned limit is stored");
                    let terminal = tail.iter().position(|row| matches!(
                        row.event.as_ref(), Event::Stopped { reason, .. } if reason == "rate_limited"
                    )).expect("the exact worker publishes its terminal");
                    assert!(quota < terminal);
                    assert_eq!(
                        tail[quota].metadata.autonomous_rate_limit.is_some(), autonomous
                    );
                    store.control_cache().forget(&id);
                    let Known(Some(park)) = store.rate_limit_park(&id).unwrap() else {
                        panic!("{label}: the workerless park survives cold replay");
                    };
                    assert_eq!(park.info.as_ref().unwrap().status, LIMIT);
                    assert_eq!(store.rate_limit_interrupted_agent_turn(&id).unwrap(), Known(true));
                    assert_eq!(store.rate_limited_turn_prompt(&id).unwrap(), Known(None));
                    assert_eq!(store.has_open_agent_turn(&id).unwrap(), Known(false));
                    if autonomous {
                        let scope = live.client.lease.native_scope().unwrap().unwrap();
                        let generation = state.instances.read().await.iter().find(|row| row.id == id)
                            .unwrap().lifecycle_generation;
                        assert!(matches!(
                            store.restart_rate_limit_interruption(&id, park.seq, scope.context, generation).unwrap(),
                            Known((None, true)),
                        ));
                        continue;
                    }
                    assert!(tail[quota].metadata.host_action);
                    assert!(tail[quota].metadata.native_origin.is_none());
                    assert!(tail.iter().all(|row| row.metadata.native_autonomous.is_none()));
                    let parked_control = state.session_service.fold_control_state(&id).await.unwrap();
                    assert_eq!(parked_control.rate_limit.as_ref().unwrap().status, LIMIT);
                    assert!(!parked_control.native_autonomous_active);
                    let cwd = state.instances.read().await.iter().find(|row| row.id == id)
                        .unwrap().project_path.clone();
                    let sid = live.sid.clone();
                    let (config, replacement_peer) = scope.native_peer(
                        std::path::PathBuf::from(cwd), "claude", "claude",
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
                                let blocks = request["params"]["prompt"].as_array().unwrap();
                                assert_eq!(blocks.len(), 1);
                                assert_eq!(blocks[0]["text"], "continue");
                                Some(serde_json::json!({
                                    "jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}
                                }))
                            }
                            "session/cancel" => None,
                            method => panic!("quota release must load the original SID: {method}"),
                        },
                    );
                    let mut events = state.acp_events_tx.subscribe();
                    drop(scope.bind_external_launch(&id, config));
                    super::super::test_fixtures::enable_auto_resume(true);
                    live.make_quota_due();
                    // Physical retirement can clear the registry while the exact
                    // lease still owns a durable binding checkpoint.
                    {
                        let registry = crate::process::worker_registry::registry_lock_until(
                            &id,
                            tokio::time::Instant::now() + Duration::from_secs(10),
                        )
                        .await
                        .expect("old worker releases registry admission");
                        assert!(registry.record().unwrap().is_none());
                    }
                    if sup.retired_binding_targets().iter().any(|(session, target)| {
                        session == &id && target.lease.as_ref() == Some(&live.client.lease)
                    }) {
                        deferred_for_ack = true;
                        let submission = state.session_service.prompt_submission(&id).await;
                        let before_ack = store.highest_seq(&id).unwrap();
                        super::super::rate_limit::resume_rate_limited(
                            state,
                            &id,
                            submission,
                            super::super::rate_limit::QuotaResume::Automatic { park_seq: park.seq },
                        )
                        .await
                        .expect("automatic release defers while the old lease owns its checkpoint");
                        assert_eq!(store.highest_seq(&id).unwrap(), before_ack);
                        assert!(replacement_peer.requests().is_empty());
                    }
                    // Drive the same exact-producer checkpoint and ACK as maintenance.
                    crate::server::acp_events::commit_background_bindings(state).await;
                    assert!(sup.capture_retirement(&id).unwrap().is_unowned());
                    // Closing an extra terminal reserves and releases a Stop generation
                    // without stopping the ACP session or changing its parked conversation.
                    let worker_state = state.clone();
                    let worker_id = id.clone();
                    let (context, generation) = tokio::task::spawn_blocking(move || {
                        use crate::session::{LifecycleOperation, SessionStore};
                        let mut row = tokio::runtime::Handle::current()
                            .block_on(worker_state.instances.read())
                            .iter().find(|row| row.id == worker_id).unwrap().clone();
                        let native = crate::server::session_store::NativeSessionStore::open(
                            worker_state, &row.source_profile, Some(worker_id),
                        ).unwrap();
                        let _ownership = row.acquire_auxiliary_locks_in(&native).unwrap();
                        let previous = row.lifecycle_generation;
                        let generation = row.acquire_lifecycle_reservation(
                            &native, LifecycleOperation::Stop, None,
                        ).unwrap();
                        row.release_lifecycle_reservation(&native, LifecycleOperation::Stop).unwrap();
                        native.adopt_runtime_fields(&row).unwrap();
                        assert!(generation > previous);
                        let context = crate::acp::state::NativeEventContext::capture(
                            &row, native.storage(),
                        ).unwrap();
                        (context, generation)
                    }).await.unwrap();
                    assert!(matches!(
                        store.restart_rate_limit_interruption(&id, park.seq, context, generation).unwrap(),
                        Known((None, true)),
                    ));
                    let manual = label == "legacy-reattach";
                    let resume = if manual {
                        super::super::rate_limit::QuotaResume::Manual
                    } else {
                        super::super::rate_limit::QuotaResume::Automatic { park_seq: park.seq }
                    };
                    let submission = state.session_service.prompt_submission(&id).await;
                    tokio::time::timeout(
                        Duration::from_secs(15),
                        super::super::rate_limit::resume_rate_limited(
                            state,
                            &id,
                            submission,
                            resume,
                        ),
                    )
                    .await
                    .expect("quota release settles")
                    .expect("quota release resumes the parked conversation");
                    super::super::test_fixtures::enable_auto_resume(false);

                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let frame = events.recv().await.expect("replacement publishes its real turn");
                            if frame.session_id == id && matches!(frame.event.as_ref(),
                                Event::Stopped { reason, .. } if reason == "prompt_complete")
                            {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("the replacement completes the synthesized continuation");
                    let control = state.session_service.fold_control_state(&id).await.unwrap();
                    assert!(control.connection_ready && !control.turn_active);
                    assert!(sup.is_running(&id).await);
                    assert_eq!(replacement_peer.requests(), ["initialize", "session/load", "session/prompt"]);
                    let resumed = store.replay_from(&id, tail[terminal].seq).unwrap();
                    assert!(resumed.iter().any(|row| matches!(
                        row.event.as_ref(), Event::RateLimitAutoResumed { manual: recorded, .. }
                            if *recorded == manual
                    )));
                    let delivered: Vec<_> = resumed.iter().filter_map(|row| match row.event.as_ref() {
                        Event::UserPromptSent { text, synthesized, .. } => Some((text.as_str(), *synthesized)),
                        _ => None,
                    }).collect();
                    assert_eq!(delivered, [("continue", true)]);
                    sup.shutdown_and_wait(&id, Duration::from_secs(10)).await.unwrap();
                }
                assert!(deferred_for_ack, "exercise automatic release before the exact binding ACK");
            })
        })
        .await;
    }

    /// Ten minutes into a wait the worker is past its idle limit, and only the wait holds it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_armed_monitor_or_pending_wakeup_holds_the_worker() {
        use crate::acp::state::test_support::{prompt, stopped};
        use crate::time::Timestamp;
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
            description: Some("watch a background task".into()),
            timeout_ms: None,
            tool_call_id: Some("watch".into()),
        };
        let start = Event::MonitorTaskStarted {
            tool_call_id: "watch".into(),
            task_id: "t".into(),
            timeout_ms: None,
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
                "monitor task still running",
                vec![arm.clone(), start.clone(), end()],
                60,
                false,
            ),
            (
                "monitor task answered with text",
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
                "monitor task end was not observed",
                vec![arm, start, finished(None), end()],
                60,
                false,
            ),
        ];
        for (name, events, process_age, reaped) in cases {
            let id = "watching-session";
            let (_home, state, _project) = super::super::test_fixtures::test_state(id);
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
            let waiting = store.awaits_background_wake(id, now_ms - process_age * MIN);
            assert_eq!(waiting == Some(false), reaped, "{name}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_wait_armed_during_the_check_voids_the_idle_stop() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let live = managed_idle_session(scope, "idle-monitor").await;
                let id = live.id().to_owned();
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                let release = scope.hold_release(release_tx);
                *IDLE_DECISION_GATE.lock().unwrap() = Some((entered_tx, release_rx));
                let state = live.state.clone();
                let reaper = scope.spawn_helper(async move {
                    reap_idle_workers(&state).await;
                });
                tokio::time::timeout(Duration::from_secs(5), entered_rx)
                    .await
                    .unwrap()
                    .unwrap();
                let seq = live.state.acp_event_store.highest_seq(&id).unwrap();
                let armed = Event::MonitorArmed {
                    description: None,
                    timeout_ms: None,
                    tool_call_id: None,
                };
                assert!(live.state.acp_supervisor.publish_if_seq(&id, &armed, seq));
                assert!(release.release());
                reaper.await.unwrap();
                assert_eq!(
                    live.state.acp_supervisor.current_lease(&id),
                    Some(live.client.lease.clone())
                );
                assert!(!live
                    .state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .is_idle_dormant());
            })
        })
        .await;
    }
}
