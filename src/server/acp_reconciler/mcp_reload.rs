//! Restarts idle structured workers whose MCP set changed since they launched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::idle::process_start_ms;
use super::query_flushed;
use super::resume::respawnable_now;
use crate::acp::mcp_stamp::{Fingerprint, McpStamp};
use crate::acp::supervisor::{probe_mcp, McpCheck, NoticeFence, Observed, SupervisorError};
use crate::daemon::AcpWorkerState;
use crate::process::worker_registry;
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
    Changed { fingerprint: Fingerprint },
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
    let Some((sandbox, workspace)) = row else {
        return Probe::Unchanged;
    };
    let Some(launched) = McpStamp::load(id) else {
        return Probe::Inconclusive;
    };
    let resolved = probe_mcp(id, &launched, sandbox.as_ref(), workspace.as_ref()).await;
    // A partial answer never decides a restart.
    match resolved {
        Some((now, false)) if now != launched => Probe::Changed {
            fingerprint: now.fingerprint,
        },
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
fn give_up(
    state: &AppState,
    fence: &NoticeFence,
    id: &str,
    mut check: McpCheck,
) -> Option<McpCheck> {
    let told = state.acp_supervisor.publish_notice(
        fence,
        id,
        "warning",
        "MCP change not checked",
        "The agent's MCP servers could not be compared, so it keeps its current ones. Restart the session to apply a change.",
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
    // A replacement without its conversation yet has no baseline of its own to compare.
    if check.not_before.is_some_and(|at| Instant::now() < at) || McpStamp::reload_held(id) {
        return Some(check);
    }
    let fence = supervisor.notice_fence(id);
    // A probe takes time: a replaced worker is compared on its own. A switch owns its worker,
    // also while it waits for the new agent without the session locks.
    let overtaken = || {
        supervisor.is_switching(id)
            || supervisor.running_lease(id).map(|now| now.epoch()) != Some(lease.epoch())
    };
    if overtaken() {
        return Some(check);
    }
    if !check.changed {
        let compared = supervisor.mcp_revision();
        let probed = probe(state, id, check).await;
        if overtaken() || !supervisor.mcp_unchanged_since(compared) {
            return Some(check);
        }
        let fingerprint = match probed {
            Probe::Unchanged => return None,
            Probe::Retry(check) => return Some(check),
            Probe::Changed { fingerprint } => fingerprint,
            Probe::Inconclusive => return give_up(state, &fence, id, check),
        };
        let keeps_conversation = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.acp_load_session_capable);
        let refusal = match keeps_conversation {
            Some(true) => restart_refusal(state, id).await,
            Some(false) => Some("This agent cannot resume its conversation, so it was not restarted. Restart the session to apply the change."),
            // The agent has not reported its capabilities yet.
            None => {
                check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
                return Some(check);
            }
        };
        if let Some(refusal) = refusal {
            if overtaken() {
                return Some(check);
            }
            let change = format!("{}:{:?}", process_start_ms(id), fingerprint);
            if McpStamp::noticed(id, &change) {
                return None;
            }
            if !supervisor.publish_notice(&fence, id, "warning", "MCP servers changed", refusal) {
                check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
                return Some(check);
            }
            McpStamp::note_noticed(id, &change);
            return None;
        }
        check.changed = true;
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
                &fence,
                id,
                "info",
                "MCP change pending",
                "The agent restarts once its background commands and scheduled wake-ups are done. Restart the session to apply the change now.",
            );
        }
        return Some(check);
    }
    // What allows a restart may have changed since the change was found.
    if restart_refusal(state, id).await.is_some() {
        check.changed = false;
        return Some(check);
    }
    if !respawnable_now(state, id).await {
        return Some(check);
    }
    // Reverted while the session was busy.
    let compared = supervisor.mcp_revision();
    let probed = probe(state, id, check).await;
    // A change signalled meanwhile, such as a revert, makes the answer stale.
    if overtaken() || !supervisor.mcp_unchanged_since(compared) {
        return Some(check);
    }
    match probed {
        Probe::Unchanged => return None,
        Probe::Retry(check) => return Some(check),
        Probe::Changed { .. } => {}
        Probe::Inconclusive => return give_up(state, &fence, id, check),
    }
    let observed = Observed {
        lease: &lease,
        admissions,
        latest_seq: Some(latest_seq),
    };
    // An unprompted conversation has nothing saved to load, so it may start over.
    let keep = has_conversation(state, id).await;
    // The probes took time.
    if restart_refusal(state, id).await.is_some() {
        check.changed = false;
        return Some(check);
    }
    match supervisor
        .shutdown_for_reload(id, observed, keep, compared)
        .await
    {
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
        &fence,
        id,
        "info",
        "MCP servers reloading",
        "The agent is restarting to apply a change to its MCP servers.",
    );
    None
}

/// Why the worker cannot be replaced automatically.
async fn restart_refusal(state: &AppState, id: &str) -> Option<&'static str> {
    let sandboxed = state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && row.is_sandboxed());
    if crate::session::config::enforce_sandbox(sandboxed).is_err() {
        return Some("A sandbox is now required, so this host session was not restarted and keeps its current MCP servers. Start a new sandboxed session to apply the change.");
    }
    launch_context_refusal(id)
}

/// Extra roots and environment from the launch request are not stored, so only that caller can
/// give them again. Only a readable worker record shows there were none.
fn launch_context_refusal(id: &str) -> Option<&'static str> {
    let Ok(Some(record)) = worker_registry::load_strict(id) else {
        return Some("What this session was started with could not be read, so it was not restarted. Restart the session to apply the change.");
    };
    // Older runners record one empty key for "none".
    let none = record.additional_dirs.is_empty()
        && record
            .provider_env_keys
            .iter()
            .all(|key| key.is_empty() || key == "AOE_AGENT_MODEL");
    (!none).then_some("This session was started with extra directories, an agent, a model or environment values that an automatic restart would drop, so it was not restarted. Start it again with them to apply the change.")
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
    use crate::acp::mcp_rewrite::test_support::SlotGuard;
    use crate::acp::mcp_rewrite::{
        set_rewriter, McpRewriteContext, McpRewriter, RewriteError, RewriteFuture,
    };
    use crate::acp::supervisor::{ChannelSink, Supervisor};
    use crate::acp::Event;
    use crate::session::mcp::project_mcp::ProjectMcpServer;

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

    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_probe_overtaken_while_a_plugin_answers_is_not_acted_on() {
        #[derive(Debug, Clone, Copy)]
        enum Meanwhile {
            Purged,
            Replaced,
            Signalled,
        }
        struct Overtaking(Arc<AppState>, Meanwhile, Arc<AtomicBool>);
        impl McpRewriter for Overtaking {
            fn rewrite<'a>(
                &'a self,
                _: &'a McpRewriteContext,
                _: Vec<ProjectMcpServer>,
            ) -> RewriteFuture<'a> {
                Box::pin(async move {
                    self.2.store(true, Ordering::SeqCst);
                    let supervisor = &self.0.acp_supervisor;
                    match self.1 {
                        Meanwhile::Purged => {
                            supervisor.shutdown("s-mcp").await.unwrap();
                            supervisor.purge_session("s-mcp", true).unwrap();
                        }
                        Meanwhile::Replaced => {
                            supervisor.shutdown("s-mcp").await.unwrap();
                            supervisor.test_insert_worker("s-mcp").await;
                        }
                        Meanwhile::Signalled => {
                            supervisor.note_mcp_changed();
                            return Ok(Vec::new().into());
                        }
                    }
                    Err(RewriteError {
                        plugin: "acme.gate".into(),
                        cause: "no answer".into(),
                    })
                })
            }
        }
        for meanwhile in [Meanwhile::Purged, Meanwhile::Replaced, Meanwhile::Signalled] {
            let (_home, state, project) = test_state("s-mcp");
            state.acp_supervisor.test_insert_worker("s-mcp").await;
            McpStamp {
                agent_key: "codex".into(),
                adapter: "codex".into(),
                cwd: project.path().into(),
                config_path: project.path().into(),
                ..Default::default()
            }
            .save("s-mcp")
            .unwrap();
            // Without a record the session may not be restarted at all; with one, the
            // fake worker's teardown would hold up the other cases.
            if matches!(meanwhile, Meanwhile::Signalled) {
                let record = worker_registry::WorkerRecord::new(
                    "s-mcp".into(),
                    i32::MAX as u32,
                    project.path().join("sock"),
                    "codex".into(),
                    "codex".into(),
                    project.path().into(),
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                );
                worker_registry::save(&record).unwrap();
            }
            let _rewriter = SlotGuard::clear_on_drop();
            let asked = Arc::new(AtomicBool::new(false));
            let rewriter = Overtaking(state.clone(), meanwhile, asked.clone());
            set_rewriter(Some(Arc::new(rewriter)));
            // The last try of a comparison, or the probe that precedes the stop.
            let check = McpCheck {
                changed: matches!(meanwhile, Meanwhile::Signalled),
                unanswered: UNANSWERED_LIMIT,
                ..Default::default()
            };

            let next = advance(&state, "s-mcp", check).await;

            assert!(asked.load(Ordering::SeqCst), "{meanwhile:?}: no probe ran");
            assert!(next.is_some(), "{meanwhile:?}");
            assert_eq!(notices(&state, "s-mcp"), [""; 0], "{meanwhile:?}");
            assert!(!McpStamp::reload_held("s-mcp"), "{meanwhile:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_purge_that_fails_late_still_refuses_an_earlier_checks_notice() {
        let (_home, state, _project) = test_state("s-mcp");
        let supervisor = &state.acp_supervisor;
        let fence = supervisor.notice_fence("s-mcp");
        // A directory in the stamp's place cannot be removed as a file.
        let stamp = worker_registry::mcp_stamp_path("s-mcp").unwrap();
        std::fs::create_dir_all(&stamp).unwrap();
        assert!(supervisor.purge_session("s-mcp", true).is_err());
        std::fs::remove_dir(&stamp).unwrap();
        supervisor.purge_session("s-mcp", true).unwrap();

        assert!(!supervisor.publish_notice(&fence, "s-mcp", "info", "late", ""));
        assert_eq!(notices(&state, "s-mcp"), [""; 0]);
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
            Switching,
            ExtraRoot,
            NoRecord,
            BadRecord,
            SandboxRequired,
            Unestablished,
            UnsentHeader,
            NewVariable,
            LiteralHeader,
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
            (true, Work::Switching, true, true, None),
            (
                true,
                Work::ExtraRoot,
                true,
                true,
                Some("MCP servers changed"),
            ),
            (
                true,
                Work::NoRecord,
                true,
                true,
                Some("MCP servers changed"),
            ),
            (
                true,
                Work::BadRecord,
                true,
                true,
                Some("MCP servers changed"),
            ),
            (
                true,
                Work::SandboxRequired,
                true,
                true,
                Some("MCP servers changed"),
            ),
            (true, Work::Idle, false, true, Some("MCP servers changed")),
            (true, Work::Unestablished, true, true, None),
            (true, Work::UnsentHeader, true, true, None),
            (true, Work::NewVariable, true, true, Some(RELOADED)),
            (true, Work::LiteralHeader, true, true, None),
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
            let http = |header: &str, value: &str| {
                let server = format!(
                    r#"{{"type":"http","url":"https://docs.example","headers":{{"{header}":"{value}"}}}}"#
                );
                std::fs::write(
                    crate::session::get_app_dir().unwrap().join("mcp.json"),
                    format!(r#"{{"mcpServers":{{"docs":{server}}}}}"#),
                )
                .unwrap();
            };
            if matches!(work, Work::UnsentHeader | Work::NewVariable) {
                http("Authorization", "${AOE_TEST_UNSET_A}");
            }
            if work == Work::LiteralHeader {
                let mode = vec!["AOE_TEST_MODE=fast".into()];
                crate::session::update_config(|config| config.environment = mode).unwrap();
                http("X-Mode", "${AOE_TEST_MODE}");
            }
            let (launched, _) = probe_mcp("s-mcp", &inputs, None, None).await.unwrap();
            launched.save("s-mcp").unwrap();
            if prompted {
                supervisor.publish_user_prompt("s-mcp", "hi".into()).await;
                let ended = Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                    prompt_response: None,
                };
                publish(supervisor, "s-mcp", &ended);
            }
            state.instances.write().await[0].acp_session_id = Some("native".into());
            if work != Work::Loaded {
                McpStamp::note_started_empty("s-mcp", "native");
            }
            let extra_roots = match work {
                Work::ExtraRoot => vec!["/extra".into()],
                _ => Vec::new(),
            };
            let record = worker_registry::WorkerRecord::new(
                "s-mcp".into(),
                i32::MAX as u32,
                project.path().join("sock"),
                "codex".into(),
                "codex".into(),
                project.path().into(),
                None,
                extra_roots,
                // What a runner without request env recorded.
                vec![String::new()],
                None,
                None,
            );
            match work {
                Work::NoRecord => {}
                Work::BadRecord => {
                    let path = worker_registry::record_path("s-mcp").unwrap();
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, "{").unwrap();
                }
                _ => worker_registry::save(&record).unwrap(),
            }
            let mut admission = None;
            let mut switching = None;
            match work {
                Work::Idle
                | Work::Loaded
                | Work::ExtraRoot
                | Work::NoRecord
                | Work::BadRecord
                | Work::UnsentHeader
                | Work::NewVariable
                | Work::LiteralHeader => {}
                Work::Unestablished => McpStamp::hold_reload("s-mcp", false).unwrap(),
                Work::SandboxRequired => {
                    crate::session::update_config(|config| config.sandbox.required = true).unwrap()
                }
                Work::Admitted => admission = supervisor.test_note_admission("s-mcp"),
                Work::Switching => {
                    switching = Some(supervisor.begin_switch_request("s-mcp").unwrap())
                }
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
            if matches!(work, Work::UnsentHeader | Work::NewVariable) {
                http("Authorization", "${AOE_TEST_UNSET_B}");
            }
            if work == Work::LiteralHeader {
                http("X-Mode", "fast");
            }
            if work == Work::NewVariable {
                let added = vec!["AOE_TEST_UNSET_B=set".into()];
                crate::session::update_config(|config| config.environment = added).unwrap();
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
                expected == Some(RELOADED) || work == Work::Unestablished,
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
                Work::Idle
                | Work::ExpiredMonitor
                | Work::Loaded
                | Work::ExtraRoot
                | Work::NoRecord
                | Work::BadRecord
                | Work::SandboxRequired
                | Work::UnsentHeader
                | Work::NewVariable
                | Work::LiteralHeader => continue,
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
                Work::Switching => {
                    drop(switching.take());
                    restart_changed_sessions(&state).await;
                    assert_eq!(
                        supervisor.take_respawn_requests(),
                        ["s-mcp"],
                        "{case}: the switch ended"
                    );
                    continue;
                }
                Work::Unestablished => {
                    McpStamp::establish_reload("s-mcp");
                    restart_changed_sessions(&state).await;
                    assert_eq!(
                        supervisor.take_respawn_requests(),
                        ["s-mcp"],
                        "{case}: the replacement was established"
                    );
                    continue;
                }
                Work::Turn => Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                    prompt_response: None,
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
                    prompt_response: None,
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

        for cause in ["plugin", "settings", "stamp", "definitions"] {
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
            if cause != "stamp" {
                launched.save("s-mcp").unwrap();
            }
            let _slot = SlotGuard::clear_on_drop();
            if cause == "plugin" {
                mcp_rewrite::set_rewriter(Some(Arc::new(Silent)));
            } else if cause == "definitions" {
                std::fs::write(app_dir.join("mcp.json"), "{").unwrap();
            } else if cause == "settings" {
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
    async fn a_native_entry_that_turns_malformed_is_not_a_removal() {
        let (_home, _state, project) = test_state("s-mcp");
        let native = dirs::home_dir().unwrap().join(".claude.json");
        let write = |second: &str| {
            let config = format!(r#"{{"mcpServers":{{"a":{{"command":"a"}},"b":{second}}}}}"#);
            std::fs::write(&native, config).unwrap();
        };
        let mut inputs = McpStamp {
            agent_key: "claude".into(),
            adapter: "claude".into(),
            cwd: project.path().into(),
            config_path: project.path().into(),
            ..Default::default()
        };
        write(r#"{"command":"b"}"#);
        let (launched, _) = probe_mcp("s-mcp", &inputs, None, None).await.unwrap();
        write(r#"{"type":"nope"}"#);
        let (_, incomplete) = probe_mcp("s-mcp", &launched, None, None).await.unwrap();
        assert!(incomplete, "newly malformed");
        inputs.skipped.insert("b".into());
        let (_, incomplete) = probe_mcp("s-mcp", &inputs, None, None).await.unwrap();
        assert!(!incomplete, "malformed since the launch");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_prompt_or_mcp_write_after_the_last_check_voids_the_stop() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Since {
            Prompted,
            Signalled,
            // The dashboard restored the settings on disk and has not returned yet.
            Writing,
            // As above, for a comparison begun after the write started.
            WritingBeforeComparison,
        }
        for since in [
            Since::Prompted,
            Since::Signalled,
            Since::Writing,
            Since::WritingBeforeComparison,
        ] {
            let (_home, state, _project) = test_state("s-mcp");
            let supervisor = &state.acp_supervisor;
            supervisor.test_insert_worker("s-mcp").await;
            let lease = supervisor.running_lease("s-mcp").unwrap();
            let observed = Observed {
                lease: &lease,
                admissions: lease.admissions(),
                latest_seq: supervisor.settled_seq("s-mcp"),
            };
            let mut compared = supervisor.mcp_revision();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let mut write = None;
            match since {
                Since::Prompted => {
                    supervisor.publish_user_prompt("s-mcp", "go".into()).await;
                }
                Since::Signalled => supervisor.note_mcp_changed(),
                Since::Writing | Since::WritingBeforeComparison => {
                    let (stored, on_disk) = tokio::sync::oneshot::channel();
                    let state = state.clone();
                    write = Some(tokio::spawn(async move {
                        crate::server::api::run_write(&state, move || {
                            let path = crate::session::get_app_dir().unwrap().join("mcp.json");
                            std::fs::write(path, r#"{"mcpServers":{}}"#).unwrap();
                            stored.send(()).unwrap();
                            released.recv().unwrap();
                            Ok(())
                        })
                        .await
                    }));
                    on_disk.await.unwrap();
                    if since == Since::WritingBeforeComparison {
                        compared = supervisor.mcp_revision();
                    }
                }
            }

            let stopped = supervisor
                .shutdown_for_reload("s-mcp", observed, true, compared)
                .await;

            assert!(
                matches!(stopped, Err(SupervisorError::Superseded(_))),
                "{since:?}"
            );
            assert_eq!(
                supervisor.worker_state("s-mcp").await,
                AcpWorkerState::Running
            );
            assert!(
                !McpStamp::reload_held("s-mcp"),
                "a refused stop holds nothing"
            );
            if let Some(write) = write {
                release.send(()).unwrap();
                write.await.unwrap().unwrap();
                assert!(supervisor.mcp_unchanged_since(supervisor.mcp_revision()));
            }
        }
    }
}
