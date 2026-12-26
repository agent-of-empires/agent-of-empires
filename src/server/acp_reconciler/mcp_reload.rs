//! Restarts idle structured workers whose MCP set changed since they launched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::idle::process_start_ms;
use super::query_flushed;
use super::resume::respawnable_now;
use crate::acp::mcp_stamp::McpStamp;
use crate::acp::supervisor::{probe_mcp, McpCheck, Observed, SupervisorError};
use crate::daemon::AcpWorkerState;
use crate::server::AppState;

/// A comparison that stays incomplete this many times is given up.
const UNANSWERED_LIMIT: u8 = 10;
const UNANSWERED_RETRY: Duration = Duration::from_secs(30);

/// Runs a pass beside the reconciler, since a plugin may be slow to answer a probe. One at a
/// time, so a change noted meanwhile is taken by the next one.
pub(super) fn start_pass(
    state: &Arc<AppState>,
    plugin_revision: &mut Option<u64>,
    running: &Arc<AtomicBool>,
) {
    let revision = crate::plugin::registry_revision();
    if plugin_revision.replace(revision) != Some(revision) {
        state.acp_supervisor.note_mcp_changed();
    }
    if running.swap(true, Ordering::SeqCst) {
        return;
    }
    let done = Finished(running.clone());
    let pass_state = state.clone();
    state.runtime.work.spawn("acp.mcp_reload", async move {
        let _done = done;
        restart_changed_sessions(&pass_state).await;
    });
}

struct Finished(Arc<AtomicBool>);

impl Drop for Finished {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn restart_changed_sessions(state: &Arc<AppState>) {
    if state.acp_supervisor.take_mcp_changed() {
        queue_checks(state).await;
    }
    let checks = state.acp_supervisor.mcp_checks();
    futures_util::future::join_all(checks.into_iter().map(|(id, check)| async move {
        let next = advance(state, &id, check).await;
        state.acp_supervisor.set_mcp_check(&id, next);
    }))
    .await;
}

async fn queue_checks(state: &Arc<AppState>) {
    let ids: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.is_structured())
        .map(|row| row.id.clone())
        .collect();
    for id in ids {
        // A launch in flight may have read the old files, so it is compared once it runs.
        if state.acp_supervisor.worker_state(&id).await != AcpWorkerState::Absent {
            state.acp_supervisor.queue_mcp_check(&id);
        }
    }
}

enum Probe {
    Unchanged,
    Changed(McpStamp),
    Retry(McpCheck),
    Inconclusive,
}

async fn probe(state: &Arc<AppState>, id: &str, mut check: McpCheck) -> Probe {
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .map(|row| (row.sandbox_info.clone(), row.workspace_info.clone()));
    let (Some((sandbox, workspace)), Some(launched)) = (row, McpStamp::load(id)) else {
        return Probe::Unchanged;
    };
    let resolved = probe_mcp(id, &launched, sandbox.as_ref(), workspace.as_ref()).await;
    // A partial answer never decides a restart.
    match resolved {
        Some((now, false)) if now != launched => Probe::Changed(now),
        Some((_, false)) => Probe::Unchanged,
        _ if check.unanswered < UNANSWERED_LIMIT => {
            check.unanswered += 1;
            check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
            Probe::Retry(check)
        }
        _ => Probe::Inconclusive,
    }
}

/// Leaves the worker running and says so.
fn give_up(state: &AppState, id: &str, mut check: McpCheck) -> Option<McpCheck> {
    let told = state.acp_supervisor.publish_notice(
        id,
        "warning",
        "MCP change not checked",
        "A plugin did not answer or the MCP settings could not be read, so the agent keeps its current MCP servers. Restart the session to apply a change.",
    );
    (!told).then(|| {
        check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
        check
    })
}

/// One step for one session; `None` when nothing is left to do.
async fn advance(state: &Arc<AppState>, id: &str, mut check: McpCheck) -> Option<McpCheck> {
    let supervisor = &state.acp_supervisor;
    let Some(lease) = supervisor.running_lease(id) else {
        // A stopped session reads the current files at its next launch.
        return (supervisor.worker_state(id).await == AcpWorkerState::Resuming).then_some(check);
    };
    if check.not_before.is_some_and(|at| Instant::now() < at) {
        return Some(check);
    }
    if !check.changed {
        let now = match probe(state, id, check).await {
            Probe::Unchanged => return None,
            Probe::Retry(check) => return Some(check),
            Probe::Changed(now) => now,
            Probe::Inconclusive => return give_up(state, id, check),
        };
        let keeps_conversation = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.acp_load_session_capable);
        match keeps_conversation {
            Some(true) => check.changed = true,
            // The agent has not reported its capabilities yet.
            None => {
                check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
                return Some(check);
            }
            Some(false) => {
                // The probes took time: a restarted worker is compared on its own.
                if supervisor.running_lease(id).map(|now| now.epoch()) != Some(lease.epoch()) {
                    return Some(check);
                }
                let change = format!("{}:{}", process_start_ms(id), now.fingerprint);
                if McpStamp::noticed(id, &change) {
                    return None;
                }
                if !supervisor.publish_notice(
                    id,
                    "warning",
                    "MCP servers changed",
                    "This agent cannot resume its conversation, so it was not restarted. Restart the session to apply the change.",
                ) {
                    check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
                    return Some(check);
                }
                McpStamp::note_noticed(id, &change);
                return None;
            }
        }
    }
    // Observed before the probes, so work arriving during them voids the stop.
    let admissions = lease.admissions();
    if lease.has_unsettled_admission() {
        return Some(check);
    }
    let Some(latest_seq) = supervisor.settled_seq(id) else {
        return Some(check);
    };
    // A restart would end what the agent left running or scheduled. A sandboxed command's end is
    // not seen, so it shows as a wake-up.
    if runs_background_task(state, id).await || awaits_wake(state, id).await {
        if !check.announced {
            check.announced = supervisor.publish_notice(
                id,
                "info",
                "MCP change pending",
                "The agent restarts once its background commands and scheduled wake-ups are done. Restart the session to apply the change now.",
            );
        }
        return Some(check);
    }
    if !respawnable_now(state, id).await {
        return Some(check);
    }
    // Reverted while the session was busy.
    match probe(state, id, check).await {
        Probe::Unchanged => return None,
        Probe::Retry(check) => return Some(check),
        Probe::Changed(_) => {}
        Probe::Inconclusive => return give_up(state, id, check),
    }
    let observed = Observed {
        lease: &lease,
        admissions,
        latest_seq: Some(latest_seq),
    };
    // An unprompted conversation has nothing saved to load, so it may start over.
    let keep = has_conversation(state, id).await;
    match supervisor.shutdown_for_reload(id, observed, keep).await {
        Ok(()) => {}
        Err(SupervisorError::Superseded(_)) => return Some(check),
        Err(error) => {
            tracing::warn!(target: "acp.mcp", session = %id, %error, "stopping the worker to reload MCP servers failed");
        }
    }
    if supervisor.worker_state(id).await == AcpWorkerState::Running {
        McpStamp::release_reload(id);
        return Some(check);
    }
    // A teardown still in flight settles later; the request waits for it.
    supervisor.request_respawn(id);
    supervisor.publish_notice(
        id,
        "info",
        "MCP servers reloading",
        "The agent is restarting to apply a change to its MCP servers.",
    );
    None
}

/// A failed probe counts as one.
async fn has_conversation(state: &Arc<AppState>, id: &str) -> bool {
    // A conversation AoE did not create, or one a terminal used, may have no prompt in this log.
    let carried = state.instances.read().await.iter().any(|row| {
        row.id == id
            && row.acp_session_id.as_deref().is_some_and(|conversation| {
                row.agent_session_id.as_deref() == Some(conversation)
                    || !McpStamp::started_empty(id, conversation)
            })
    });
    carried
        || query_flushed(
            &state.acp_supervisor,
            &state.acp_event_store,
            id,
            "MCP reload conversation",
            |s, id| s.has_prompt_since_reset(id),
        )
        .await
        .flatten()
        .unwrap_or(true)
}

/// A failed probe counts as one.
async fn runs_background_task(state: &Arc<AppState>, id: &str) -> bool {
    query_flushed(
        &state.acp_supervisor,
        &state.acp_event_store,
        id,
        "MCP reload background task",
        |s, id| s.has_unresolved_background_tasks(id),
    )
    .await
    .unwrap_or(true)
}

/// A scheduled wake-up or monitor lives in the agent process. A failed probe counts as one.
async fn awaits_wake(state: &Arc<AppState>, id: &str) -> bool {
    query_flushed(
        &state.acp_supervisor,
        &state.acp_event_store,
        id,
        "MCP reload wake-up",
        |s, id| s.awaits_background_wake(id, process_start_ms(id)),
    )
    .await
    .flatten()
    .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::test_state;
    use super::*;
    use crate::acp::supervisor::{ChannelSink, Supervisor};
    use crate::acp::Event;

    fn notices(state: &AppState, id: &str) -> Vec<String> {
        state.acp_supervisor.flush_events();
        state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .filter_map(|(_, event)| match event {
                Event::SessionNotice { title, .. } => Some(title),
                _ => None,
            })
            .collect()
    }

    fn publish(supervisor: &Supervisor<ChannelSink>, id: &str, event: &Event) {
        let seq = supervisor.settled_seq(id).unwrap();
        assert!(supervisor.publish_if_seq(id, event, seq));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_changed_set_restarts_only_an_idle_session_that_keeps_its_conversation() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Work {
            Idle,
            Turn,
            BackgroundTask,
            ExpiredMonitor,
            Loaded,
            Admitted,
        }
        const RELOADED: &str = "MCP servers reloading";
        for (changed, work, keeps, prompted, expected) in [
            (false, Work::Idle, true, true, None),
            (true, Work::Idle, true, true, Some(RELOADED)),
            (true, Work::Idle, true, false, Some(RELOADED)),
            (true, Work::Turn, true, true, None),
            (
                true,
                Work::BackgroundTask,
                true,
                true,
                Some("MCP change pending"),
            ),
            (true, Work::ExpiredMonitor, true, false, Some(RELOADED)),
            (true, Work::Loaded, true, false, Some(RELOADED)),
            (true, Work::Admitted, true, true, None),
            (true, Work::Idle, false, true, Some("MCP servers changed")),
        ] {
            let case = format!("changed={changed} work={work:?} keeps={keeps} prompted={prompted}");
            let (_home, state, project) = test_state("s-mcp");
            state.instances.write().await[0].acp_load_session_capable = Some(keeps);
            let supervisor = &state.acp_supervisor;
            supervisor.test_insert_worker("s-mcp").await;
            let inputs = McpStamp {
                agent_key: "codex".into(),
                adapter: "codex".into(),
                cwd: project.path().into(),
                config_path: project.path().into(),
                ..Default::default()
            };
            let (launched, _) = probe_mcp("s-mcp", &inputs, None, None).await.unwrap();
            launched.save("s-mcp").unwrap();
            if prompted {
                supervisor.publish_user_prompt("s-mcp", "hi".into()).await;
                let ended = Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                };
                publish(supervisor, "s-mcp", &ended);
            }
            state.instances.write().await[0].acp_session_id = Some("native".into());
            if work != Work::Loaded {
                McpStamp::note_started_empty("s-mcp", "native");
            }
            let mut admission = None;
            match work {
                Work::Idle | Work::Loaded => {}
                Work::Admitted => admission = supervisor.test_note_admission("s-mcp"),
                Work::ExpiredMonitor => {
                    let armed = Event::MonitorArmed {
                        description: None,
                        timeout_ms: Some(1),
                        tool_call_id: Some("watch".into()),
                    };
                    let started = Event::MonitorTaskStarted {
                        tool_call_id: "watch".into(),
                        task_id: "watch-task".into(),
                        timeout_ms: Some(1),
                    };
                    for (seq, event) in [(1, armed), (2, started)] {
                        state
                            .acp_event_store
                            .record_at("s-mcp", seq, &event, 1)
                            .unwrap();
                    }
                    supervisor.hydrate_seqs([("s-mcp".to_string(), 2)]);
                }
                Work::Turn => {
                    supervisor.publish_user_prompt("s-mcp", "go".into()).await;
                }
                Work::BackgroundTask => {
                    publish(
                        supervisor,
                        "s-mcp",
                        &Event::BackgroundTaskStarted {
                            task_id: "server".into(),
                            tool_call_id: None,
                            description: None,
                            workflow: None,
                            started_at: None,
                        },
                    );
                }
            }
            if changed {
                std::fs::write(
                    crate::session::get_app_dir().unwrap().join("mcp.json"),
                    r#"{"mcpServers":{"docs":{"command":"docs"}}}"#,
                )
                .unwrap();
            }
            for _ in 0..2 {
                supervisor.note_mcp_changed();
                restart_changed_sessions(&state).await;
            }

            assert_eq!(McpStamp::load("s-mcp"), Some(launched), "{case}");
            assert_eq!(
                notices(&state, "s-mcp"),
                expected.into_iter().collect::<Vec<_>>(),
                "{case}"
            );
            assert_eq!(
                McpStamp::reload_held("s-mcp"),
                expected == Some(RELOADED),
                "{case}"
            );
            assert_eq!(
                McpStamp::conversation_held("s-mcp"),
                (prompted || work == Work::Loaded) && expected == Some(RELOADED),
                "{case}"
            );
            assert_eq!(
                supervisor.take_respawn_requests().len(),
                usize::from(expected == Some(RELOADED)),
                "{case}"
            );
            let ends_work = match work {
                Work::Idle | Work::ExpiredMonitor | Work::Loaded => continue,
                Work::Admitted => {
                    drop(admission.take());
                    restart_changed_sessions(&state).await;
                    assert_eq!(
                        supervisor.take_respawn_requests(),
                        ["s-mcp"],
                        "{case}: the prompt settled"
                    );
                    continue;
                }
                Work::Turn => Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
                Work::BackgroundTask => Event::BackgroundTaskFinished {
                    task_id: "server".into(),
                    status: None,
                    exit_code: None,
                    ended_at: Some(crate::time::Timestamp::now()),
                },
            };
            publish(supervisor, "s-mcp", &ends_work);
            // A finished task holds the worker until the agent's follow-up turn ends.
            publish(
                supervisor,
                "s-mcp",
                &Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            );
            restart_changed_sessions(&state).await;
            assert_eq!(
                supervisor.take_respawn_requests(),
                ["s-mcp"],
                "{case}: the work ended"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_incomplete_comparison_leaves_the_worker_running() {
        use crate::acp::mcp_rewrite::test_support::SlotGuard;
        use crate::acp::mcp_rewrite::{self, McpRewriteContext, RewriteError, RewriteFuture};
        use crate::session::mcp::project_mcp::ProjectMcpServer;

        struct Silent;

        impl mcp_rewrite::McpRewriter for Silent {
            fn rewrite<'a>(
                &'a self,
                _: &'a McpRewriteContext,
                _: Vec<ProjectMcpServer>,
            ) -> RewriteFuture<'a> {
                Box::pin(std::future::ready(Err(RewriteError {
                    plugin: "acme.silent".into(),
                    cause: "timed out".into(),
                })))
            }
        }

        for silent_plugin in [true, false] {
            let (_home, state, project) = test_state("s-mcp");
            state.instances.write().await[0].acp_load_session_capable = Some(true);
            let supervisor = &state.acp_supervisor;
            supervisor.test_insert_worker("s-mcp").await;
            let inputs = McpStamp {
                agent_key: "codex".into(),
                adapter: "codex".into(),
                cwd: project.path().into(),
                config_path: project.path().into(),
                ..Default::default()
            };
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(
                app_dir.join("mcp.json"),
                r#"{"mcpServers":{"docs":{"command":"docs"}}}"#,
            )
            .unwrap();
            let (launched, _) = probe_mcp("s-mcp", &inputs, None, None).await.unwrap();
            launched.save("s-mcp").unwrap();
            let _slot = SlotGuard::clear_on_drop();
            if silent_plugin {
                mcp_rewrite::set_rewriter(Some(Arc::new(Silent)));
            } else {
                let profile = &state.instances.read().await[0].source_profile.clone();
                let name = crate::session::config::effective_profile(profile);
                let path = crate::session::config::profile_config::get_profile_config_path(&name);
                std::fs::write(path.unwrap(), "mcp = false\n").unwrap();
            }
            supervisor.take_mcp_changed();
            supervisor.set_mcp_check(
                "s-mcp",
                Some(McpCheck {
                    unanswered: UNANSWERED_LIMIT,
                    ..Default::default()
                }),
            );

            restart_changed_sessions(&state).await;

            assert_eq!(notices(&state, "s-mcp"), ["MCP change not checked"]);
            assert!(supervisor.take_respawn_requests().is_empty());
            assert!(supervisor.mcp_checks().is_empty());
            assert_eq!(
                supervisor.worker_state("s-mcp").await,
                AcpWorkerState::Running
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_prompt_sent_after_the_idle_check_voids_the_stop() {
        let (_home, state, _project) = test_state("s-mcp");
        let supervisor = &state.acp_supervisor;
        supervisor.test_insert_worker("s-mcp").await;
        let lease = supervisor.running_lease("s-mcp").unwrap();
        let observed = Observed {
            lease: &lease,
            admissions: lease.admissions(),
            latest_seq: supervisor.settled_seq("s-mcp"),
        };
        supervisor.publish_user_prompt("s-mcp", "go".into()).await;

        let stopped = supervisor
            .shutdown_for_reload("s-mcp", observed, true)
            .await;

        assert!(matches!(stopped, Err(SupervisorError::Superseded(_))));
        assert_eq!(
            supervisor.worker_state("s-mcp").await,
            AcpWorkerState::Running
        );
        assert!(
            !McpStamp::reload_held("s-mcp"),
            "a refused stop holds nothing"
        );
    }
}
