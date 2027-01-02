//! Restarts idle structured workers whose MCP set changed since they launched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;

use super::idle::process_start_ms;
use super::{is_resumable, query_flushed};
use crate::acp::establishment::{AcpEstablishment, EstablishmentTarget};
use crate::acp::event_store::ControlKnowledge::Known;
use crate::acp::mcp_stamp::{Fingerprint, McpStamp};
use crate::acp::runner_lifecycle::Lease;
use crate::acp::supervisor::{probe_mcp, McpCheck, NoticeFence, Observed, SupervisorError};
use crate::daemon::AcpWorkerState;
use crate::process::worker_registry;
use crate::server::AppState;
use crate::session::{Instance, Status};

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
    if check.not_before.is_some_and(|at| Instant::now() < at) {
        return Some(check);
    }
    if McpStamp::reload_held(id) {
        // Attach can return before the retained source finishes Native bootstrap.
        supervisor.recover_unfinished_mcp_reload(id);
        if McpStamp::reload_held(id) {
            // An unestablished replacement has no approved baseline to compare.
            return Some(check);
        }
    }
    if matches!(
        reload_selection(state, id).await,
        ReloadSelection::Connecting
    ) {
        return Some(check);
    }
    let fence = supervisor.notice_fence(id);
    // A probe takes time: a replaced worker is compared on its own.
    let replaced = || supervisor.running_lease(id).map(|now| now.epoch()) != Some(lease.epoch());
    if replaced() {
        return Some(check);
    }
    if !check.changed {
        let compared = supervisor.mcp_revision();
        let probed = probe(state, id, check).await;
        if replaced() || !supervisor.mcp_unchanged_since(compared) {
            return Some(check);
        }
        let fingerprint = match probed {
            Probe::Unchanged => return None,
            Probe::Retry(check) => return Some(check),
            Probe::Changed { fingerprint } => fingerprint,
            Probe::Inconclusive => return give_up(state, &fence, id, check),
        };
        let refusal = match reload_selection(state, id).await {
            ReloadSelection::Connecting => return Some(check),
            ReloadSelection::Refused(message) => Some(message),
            ReloadSelection::Saved => launch_context_refusal(id),
        };
        if let Some(refusal) = refusal {
            if replaced() {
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
    let Some((background_work, drained)) = query_flushed(
        supervisor,
        &state.acp_event_store,
        id,
        "MCP reload live work",
        |store, id| {
            // A sandboxed command's end is not seen, so it shows as a wake-up.
            let background_work = store.has_unresolved_background_tasks(id)
                || store.awaits_background_wake(id, process_start_ms(id)) != Some(false);
            let drained = !background_work
                && matches!(store.holds_live_work(id), Ok(Known(false)))
                && matches!(store.rate_limit_park(id), Ok(Known(None)))
                && !store.has_open_tool_call_in_epoch(id)
                && store.unresolved_approval_nonces(id).is_empty()
                && store.unresolved_elicitation_nonces(id).is_empty();
            (background_work, drained)
        },
    )
    .await
    else {
        return Some(check);
    };
    if background_work {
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
    if !drained {
        return Some(check);
    }
    // What allows a restart may have changed since the change was found.
    match reload_selection(state, id).await {
        ReloadSelection::Connecting => return Some(check),
        ReloadSelection::Saved if launch_context_refusal(id).is_none() => {}
        _ => {
            check.changed = false;
            return Some(check);
        }
    }
    if !idle_current_worker(state, &lease).await {
        return Some(check);
    }
    // Missing save evidence only explains a delay once the current worker is idle and usable.
    if !supervisor.has_native_save_evidence(&lease).await {
        if !check.announced {
            check.announced = supervisor.publish_notice(
                &fence,
                id,
                "info",
                "MCP change pending",
                "The changed MCP settings are not in use yet. This conversation has not been verified as saved. Open a separate session to use the new settings now.",
            );
        }
        check.not_before = Some(Instant::now() + UNANSWERED_RETRY);
        return Some(check);
    }
    // Reverted while the session was busy.
    let compared = supervisor.mcp_revision();
    let probed = probe(state, id, check).await;
    // A change signalled meanwhile, such as a revert, makes the answer stale.
    if replaced() || !supervisor.mcp_unchanged_since(compared) {
        return Some(check);
    }
    match probed {
        Probe::Unchanged => return None,
        Probe::Retry(check) => return Some(check),
        Probe::Changed { .. } => {}
        Probe::Inconclusive => return give_up(state, &fence, id, check),
    }
    // Recheck the usable actor and the saved selection after the slow probe. The shutdown
    // checks the durable selection and fences the final stop against new work and MCP writes.
    match reload_selection(state, id).await {
        ReloadSelection::Connecting => return Some(check),
        ReloadSelection::Saved if launch_context_refusal(id).is_none() => {}
        _ => {
            check.changed = false;
            return Some(check);
        }
    }
    if !idle_current_worker(state, &lease).await {
        return Some(check);
    }
    let observed = Observed {
        lease: &lease,
        admissions,
        latest_seq: Some(latest_seq),
    };
    match supervisor.shutdown_for_reload(id, observed, compared).await {
        Ok(()) => {}
        Err(SupervisorError::Superseded(_)) => {
            #[cfg(test)]
            eprintln!("MCP reload deferred: shutdown superseded");
            return Some(check);
        }
        Err(error) if error.is_registry_busy() => {
            #[cfg(test)]
            eprintln!("MCP reload deferred: shutdown returned RegistryBusy (lock/fence category)");
            return Some(check);
        }
        Err(error) => {
            #[cfg(test)]
            eprintln!("MCP reload deferred: other shutdown error");
            tracing::warn!(target: "acp.mcp", session = %id, %error, "stopping the worker to reload MCP servers failed");
            return Some(check);
        }
    }
    if supervisor.worker_state(id).await == AcpWorkerState::Running {
        // A replacement already owns the session and will settle its own hold.
        return None;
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

fn has_saved_load(row: &Instance) -> bool {
    matches!(
        row.acp_establishment,
        Some(AcpEstablishment::Applied { .. })
    ) && matches!(
        row.selected_acp_target(),
        Ok(EstablishmentTarget::Load { ref session_id, import: false })
            if row.acp_session_id.as_ref() == Some(session_id)
    )
}

async fn idle_current_worker(state: &AppState, lease: &Lease) -> bool {
    let id = lease.session_id();
    let Some(mut current) = state.acp_supervisor.current_native_availability(id).await else {
        return false;
    };
    if &current.lease != lease
        || !matches!(
            current.client.wait_until_usable().now_or_never(),
            Some(Ok(()))
        )
    {
        return false;
    }
    let instances = state.instances.read().await;
    let selected = instances
        .iter()
        .find(|row| row.id == id)
        .is_some_and(|row| {
            is_resumable(row)
                && row.status == Status::Idle
                && row.queued_prompts.is_empty()
                && row.pending_initial_turn.is_none()
                && row.acp_load_session_capable == Some(true)
                && has_saved_load(row)
                && current
                    .scope
                    .choice
                    .as_ref()
                    .is_some_and(|choice| choice.matches(row))
        });
    matches!(current.refresh(id, selected), Ok(true)) && current.ready
}

enum ReloadSelection {
    Connecting,
    Refused(&'static str),
    Saved,
}

async fn reload_selection(state: &AppState, id: &str) -> ReloadSelection {
    let instances = state.instances.read().await;
    let Some(row) = instances.iter().find(|row| row.id == id) else {
        return ReloadSelection::Refused("The session is no longer available.");
    };
    if matches!(
        row.acp_establishment,
        Some(AcpEstablishment::Pending { .. })
    ) {
        return ReloadSelection::Connecting;
    }
    if row.acp_load_session_capable == Some(false) {
        return ReloadSelection::Refused("This agent cannot resume its conversation, so it kept its current MCP servers. Start a new session to use the changed servers.");
    }
    if !has_saved_load(row) {
        return ReloadSelection::Refused("AoE could not confirm the saved conversation, so the agent kept its current MCP servers. Use Retry in the dashboard if available, or choose Start fresh to use the changed servers without the earlier context.");
    }
    if crate::session::config::enforce_sandbox(row.is_sandboxed()).is_err() {
        return ReloadSelection::Refused("A sandbox is now required, so this host session kept its current MCP servers. Start a new sandboxed session to apply the change.");
    }
    ReloadSelection::Saved
}

/// Extra roots and environment from the launch request are not stored, so only that caller can
/// give them again. Only a readable worker record shows there were none.
fn launch_context_refusal(id: &str) -> Option<&'static str> {
    let Ok(Some(record)) = worker_registry::load_strict(id) else {
        #[cfg(test)]
        eprintln!("MCP reload refused: launch record not available (missing/unreadable/busy)");
        return Some("What this session was started with could not be read, so it was not restarted. Restart the session to apply the change.");
    };
    // Older runners record one empty key for "none".
    let none = record.additional_dirs.is_empty()
        && record
            .provider_env_keys
            .iter()
            .all(|key| key.is_empty() || key == "AOE_AGENT_MODEL");
    #[cfg(test)]
    if !none {
        eprintln!("MCP reload refused: extra launch context");
    }
    (!none).then_some("This session was started with extra directories, an agent, a model or environment values that an automatic restart would drop, so it was not restarted. Start it again with them to apply the change.")
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{structured_instance, test_state};
    use super::*;
    use crate::acp::establishment::NativeOperationCorrelation;
    use crate::acp::event_sender::{EventMetadata, EventScope};
    use crate::acp::mcp_rewrite::test_support::SlotGuard;
    use crate::acp::mcp_rewrite::{
        set_rewriter, McpRewriteContext, McpRewriter, RewriteError, RewriteFuture,
    };
    use crate::acp::protocol::{
        AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
    };
    use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
    use crate::acp::runner_lifecycle::RunnerIdentity;
    use crate::acp::state::NativeEventOrigin;
    use crate::acp::supervisor::test_support::attested_test_birth;
    use crate::acp::supervisor::{ChannelSink, Supervisor};
    use crate::acp::Event;
    use crate::server::managed::{with_managed, ManagedScope};
    use crate::server::test_support::{managed_control_session, ManagedControlSession};
    use crate::session::mcp::project_mcp::ProjectMcpServer;

    const NATIVE_SID: &str = "acp-s-mcp";
    const RUNNER_PID: u32 = i32::MAX as u32;

    fn reload_test_state() -> (
        crate::session::test_support::AppDirGuard,
        Arc<AppState>,
        tempfile::TempDir,
    ) {
        let home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::TempDir::new().unwrap();
        let row = structured_instance("s-mcp", project.path().to_str().unwrap());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(RUNNER_PID);
        let state = crate::server::test_support::build_test_app_state_impl(
            vec![row],
            Vec::new(),
            Vec::new(),
            None,
            false,
            |_| {},
            |supervisor| supervisor.with_process_control(control),
        );
        (home, state, project)
    }

    fn reload_record(
        row: &Instance,
        extra_roots: Vec<std::path::PathBuf>,
    ) -> worker_registry::WorkerRecord {
        let project = std::path::Path::new(&row.project_path);
        let mut record = worker_registry::WorkerRecord::new(
            row.id.clone(),
            RUNNER_PID,
            project.join("sock"),
            "codex".into(),
            "codex".into(),
            project.into(),
            None,
            extra_roots,
            // What a runner without request env recorded.
            vec![String::new()],
            Some(NATIVE_SID.into()),
            Some(row.source_profile.clone()),
        );
        record.generation = 1;
        record.runner_identity = Some(attested_test_birth(RUNNER_PID, record.generation));
        record
    }

    async fn saved_load_row(state: &AppState) -> Instance {
        let mut row = state.instances.read().await[0].clone();
        row.status = Status::Idle;
        row.acp_load_session_capable = Some(true);
        row.acp_session_id = Some(NATIVE_SID.into());
        row.acp_establishment = Some(AcpEstablishment::Applied {
            attempt_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".parse().unwrap(),
        });
        row
    }

    async fn persist_row(state: &AppState, row: &Instance) {
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        state.instances.write().await[0] = row.clone();
    }

    async fn saved_reload_session(scope: &mut ManagedScope, label: &str) -> ManagedControlSession {
        // The managed harness does not run the daemon's status and capability listener.
        let state = scope.state.clone();
        let listener =
            scope.spawn_helper(crate::server::acp_events::acp_event_listener(state.clone()));
        let mut live = managed_control_session(scope, label, "claude", None).await;
        let id = live.id().to_owned();
        let wait_for_status = async |status| {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state.instances.read().await.iter().any(|row| {
                        row.id == id
                            && row.status == status
                            && row.acp_load_session_capable == Some(true)
                    }) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("the Native listener must project {status:?} and Load capability")
            });
        };
        let request = live.start_prompt("establish a saved conversation").await;
        wait_for_status(Status::Running).await;
        live.save_claude_transcript();
        live.finish_prompt(&request, None).await;
        wait_for_status(Status::Idle).await;
        listener.abort();
        _ = listener.await;

        let lease = &live.client.lease;
        let supervisor = &state.acp_supervisor;
        supervisor.flush_session_events(&id).await.unwrap();
        // Wait for the idle projection to release its fence, and verify the stop's durable input.
        let native = lease.native_scope().unwrap().unwrap();
        let sid = live.sid.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = native
                .fence
                .lock_observation_matching(|row| {
                    has_saved_load(row)
                        && row.acp_session_id.as_deref() == Some(sid.as_str())
                        && row.queued_prompts.is_empty()
                        && row.launch_is_finalized()
                        && native
                            .choice
                            .as_ref()
                            .is_some_and(|choice| choice.matches(row))
                })
                .expect("the same saved Native choice is on disk");
        })
        .await
        .unwrap();
        assert_eq!(
            state.acp_event_store.holds_live_work(&id).unwrap(),
            Known(false)
        );
        assert!(supervisor.has_native_save_evidence(lease).await);
        assert!(matches!(
            reload_selection(&state, &id).await,
            ReloadSelection::Saved
        ));
        assert_eq!(launch_context_refusal(&id), None);
        assert!(idle_current_worker(&state, lease).await);
        live
    }

    fn notices(state: &AppState, id: &str) -> Vec<String> {
        state.acp_supervisor.flush_events();
        state
            .acp_event_store
            .replay_from(id, 0)
            .expect("MCP notices are readable")
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::SessionNotice { title, .. } => Some(title.clone()),
                _ => None,
            })
            .collect()
    }

    fn publish(supervisor: &Supervisor<ChannelSink>, id: &str, event: &Event) {
        let seq = supervisor.settled_seq(id).unwrap();
        assert!(supervisor.publish_if_seq(id, event, seq));
    }

    // The command recorder has no SDK drain, so use the same journal scope for admission and completion.
    fn turn_metadata(state: &AppState, row: &Instance, owner: RunnerIdentity) -> EventMetadata {
        let lease = state.acp_supervisor.running_lease(&row.id).unwrap();
        let scope = lease.native_scope().unwrap().unwrap();
        EventMetadata {
            scope: EventScope::OperationCurrent,
            native_origin: Some(NativeEventOrigin {
                context: scope.context,
                generation: row.lifecycle_generation,
                attempt_id: scope.choice.unwrap().authority.unwrap().id,
                producer: uuid::Uuid::new_v4(),
                owner: Some(owner),
            }),
            operation: Some(AcpOperationMetadata {
                correlation: NativeOperationCorrelation::new(None),
                outcome: None,
            }),
            ..EventMetadata::history()
        }
    }

    fn record_turn_event(state: &AppState, id: &str, event: &Event, metadata: &EventMetadata) {
        let supervisor = &state.acp_supervisor;
        let seq = supervisor.settled_seq(id).unwrap() + 1;
        state
            .acp_event_store
            .record(id, seq, event, metadata)
            .unwrap();
        supervisor.hydrate_seqs([(id.to_owned(), seq)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn a_probe_overtaken_by_a_purged_or_replaced_worker_is_not_acted_on() {
        #[derive(Debug, Clone, Copy)]
        enum Meanwhile {
            Purged,
            Replaced,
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
                    supervisor.shutdown("s-mcp").await.unwrap();
                    match self.1 {
                        Meanwhile::Purged => {
                            supervisor.purge_session("s-mcp", true).unwrap();
                        }
                        Meanwhile::Replaced => {
                            supervisor.test_insert_worker("s-mcp").await;
                        }
                    }
                    Err(RewriteError {
                        plugin: "acme.gate".into(),
                        cause: "no answer".into(),
                    })
                })
            }
        }
        for meanwhile in [Meanwhile::Purged, Meanwhile::Replaced] {
            let (_home, state, project) = test_state("s-mcp");
            let row = saved_load_row(&state).await;
            persist_row(&state, &row).await;
            state
                .acp_supervisor
                .test_insert_native_worker_cmd_recording(&row)
                .await;
            McpStamp {
                agent_key: "codex".into(),
                adapter: "codex".into(),
                cwd: project.path().into(),
                config_path: project.path().into(),
                ..Default::default()
            }
            .save("s-mcp")
            .unwrap();
            let asked = Arc::new(AtomicBool::new(false));
            let _rewriter = SlotGuard::clear_on_drop();
            set_rewriter(Some(Arc::new(Overtaking(
                state.clone(),
                meanwhile,
                asked.clone(),
            ))));
            // The last try of the initial comparison would otherwise publish a notice.
            let check = McpCheck {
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

    #[tokio::test]
    #[serial_test::serial]
    async fn a_probe_overtaken_while_a_plugin_answers_is_not_acted_on() {
        struct Signalling(Arc<AppState>, Arc<AtomicBool>);

        impl McpRewriter for Signalling {
            fn rewrite<'a>(
                &'a self,
                _: &'a McpRewriteContext,
                _: Vec<ProjectMcpServer>,
            ) -> RewriteFuture<'a> {
                Box::pin(async move {
                    self.1.store(true, Ordering::SeqCst);
                    self.0.acp_supervisor.note_mcp_changed();
                    // This stale empty set must not make the change look reverted.
                    Ok(Vec::new().into())
                })
            }
        }

        with_managed(|scope| {
            Box::pin(async move {
                let live = saved_reload_session(scope, "mcp-probe-overtaken").await;
                let id = live.id();
                let state = &live.state;
                let supervisor = &state.acp_supervisor;
                std::fs::write(
                    crate::session::get_app_dir().unwrap().join("mcp.json"),
                    r#"{"mcpServers":{"docs":{"command":"docs"}}}"#,
                )
                .unwrap();
                let check = McpCheck {
                    changed: true,
                    ..Default::default()
                };
                assert!(matches!(
                    probe(state, id, check).await,
                    Probe::Changed { .. }
                ));

                let asked = Arc::new(AtomicBool::new(false));
                let next = {
                    let _rewriter = SlotGuard::clear_on_drop();
                    set_rewriter(Some(Arc::new(Signalling(state.clone(), asked.clone()))));
                    advance(state, id, check).await
                };

                assert!(asked.load(Ordering::SeqCst), "no final probe ran");
                let next = next.expect("the stale result must be checked again");
                assert_eq!(
                    supervisor.running_lease(id),
                    Some(live.client.lease.clone())
                );
                assert!(notices(state, id).is_empty());
                assert!(!McpStamp::reload_held(id));
                assert!(supervisor.take_respawn_requests().is_empty());

                // The same change can retire the same saved worker without an intervening signal.
                eprintln!("MCP reload: beginning second advance");
                let pending = advance(state, id, next).await;
                let _diag = crate::test_diag::on_panic("second MCP advance", || match pending {
                    Some(check) => format!(
                        "deferred: changed={}, announced={}, not_before set={}, unanswered={}; \
                         cause unknown without a refusal or shutdown marker",
                        check.changed,
                        check.announced,
                        check.not_before.is_some(),
                        check.unanswered
                    ),
                    None => "second advance completed".into(),
                });
                assert!(pending.is_none());
                assert!(supervisor.running_lease(id).is_none());
                assert!(McpStamp::reload_held(id));
                assert_eq!(supervisor.take_respawn_requests(), [id.to_owned()]);
            })
        })
        .await;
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
    async fn a_changed_set_cannot_restart_a_session_without_save_evidence() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Work {
            Idle,
            Turn,
            BackgroundTask,
            ExpiredMonitor,
            Admitted,
            ExtraRoot,
            NoRecord,
            BadRecord,
            SandboxRequired,
            Unestablished,
            Unusable,
            PendingLoad,
            BlockedLoad,
            WrongSelection,
            UnsentHeader,
            NewVariable,
            LiteralHeader,
        }
        const PENDING: &str = "MCP change pending";
        for (changed, work, keeps, prompted, expected) in [
            (false, Work::Idle, true, true, None),
            (true, Work::Idle, true, true, Some(PENDING)),
            (true, Work::Idle, true, false, Some(PENDING)),
            (true, Work::Turn, true, true, None),
            (
                true,
                Work::BackgroundTask,
                true,
                true,
                Some("MCP change pending"),
            ),
            (true, Work::ExpiredMonitor, true, false, Some(PENDING)),
            (true, Work::Admitted, true, true, None),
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
            (true, Work::Unusable, true, false, None),
            (true, Work::PendingLoad, true, false, None),
            (
                true,
                Work::BlockedLoad,
                true,
                false,
                Some("MCP servers changed"),
            ),
            (
                true,
                Work::WrongSelection,
                true,
                false,
                Some("MCP servers changed"),
            ),
            (true, Work::UnsentHeader, true, true, None),
            (true, Work::NewVariable, true, true, Some(PENDING)),
            (true, Work::LiteralHeader, true, true, None),
        ] {
            let case = format!("changed={changed} work={work:?} keeps={keeps} prompted={prompted}");
            let (_home, state, project) = reload_test_state();
            let mut row = saved_load_row(&state).await;
            if matches!(work, Work::PendingLoad | Work::BlockedLoad) {
                let storage = crate::session::Storage::open_reference("default").unwrap();
                let attempt = row.arm_acp_establishment(&storage, None).unwrap();
                if work == Work::BlockedLoad {
                    row.block_acp_establishment(
                        &storage,
                        &attempt,
                        crate::acp::establishment::EstablishmentBlockReason::OutcomeUnknown,
                    )
                    .unwrap();
                }
            }
            if work == Work::WrongSelection {
                row.resume_intent = crate::session::ResumeIntent::Use("other-native".into());
            }
            row.acp_load_session_capable = Some(keeps);
            persist_row(&state, &row).await;
            let extra_roots = match work {
                Work::ExtraRoot => vec!["/extra".into()],
                _ => Vec::new(),
            };
            let record = reload_record(&row, extra_roots);
            let owner = RunnerIdentity::from_record(&record);
            match work {
                Work::NoRecord => {}
                Work::BadRecord => {
                    let path = worker_registry::record_path("s-mcp").unwrap();
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, "{").unwrap();
                }
                _ => worker_registry::save(&record).unwrap(),
            }
            let supervisor = &state.acp_supervisor;
            if work == Work::Unusable {
                supervisor.test_insert_unassigned_worker("s-mcp").await;
                let lease = supervisor.running_lease("s-mcp").unwrap();
                supervisor.test_bind_native_scope(&lease, &row);
            } else {
                supervisor
                    .test_insert_attested_native_worker_cmd_recording(&row, owner)
                    .await;
            }
            let lease = supervisor.running_lease("s-mcp").unwrap();
            assert!(!supervisor.has_native_save_evidence(&lease).await, "{case}");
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
                };
                publish(supervisor, "s-mcp", &ended);
            }
            let mut admission = None;
            let mut turn = None;
            match work {
                Work::Idle
                | Work::Unusable
                | Work::PendingLoad
                | Work::BlockedLoad
                | Work::WrongSelection
                | Work::ExtraRoot
                | Work::NoRecord
                | Work::BadRecord
                | Work::UnsentHeader
                | Work::NewVariable
                | Work::LiteralHeader => {}
                Work::Unestablished => McpStamp::hold_for_test("s-mcp").unwrap(),
                Work::SandboxRequired => {
                    crate::session::update_config(|config| config.sandbox.required = true).unwrap()
                }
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
                    let store = &state.acp_event_store;
                    assert_eq!(
                        store.holds_live_work("s-mcp").unwrap(),
                        Known(false),
                        "{case}: recording host input does not admit a Native turn"
                    );
                    let metadata = turn_metadata(&state, &row, owner);
                    record_turn_event(&state, &row.id, &Event::ThinkingStarted, &metadata);
                    turn = Some(metadata);
                    assert_eq!(
                        store.has_in_flight_main_turn("s-mcp").unwrap(),
                        Known(true),
                        "{case}: the Native operation is now admitted"
                    );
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
                work == Work::Unestablished,
                "{case}"
            );
            assert_eq!(supervisor.running_lease("s-mcp"), Some(lease), "{case}");
            assert!(supervisor.take_respawn_requests().is_empty(), "{case}");
            let ends_work = match work {
                Work::Idle
                | Work::ExpiredMonitor
                | Work::Unusable
                | Work::PendingLoad
                | Work::BlockedLoad
                | Work::WrongSelection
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
                        notices(&state, "s-mcp"),
                        [PENDING],
                        "{case}: the prompt settled"
                    );
                    assert!(supervisor.take_respawn_requests().is_empty(), "{case}");
                    continue;
                }
                Work::Unestablished => {
                    McpStamp::release_reload("s-mcp");
                    restart_changed_sessions(&state).await;
                    assert_eq!(
                        notices(&state, "s-mcp"),
                        [PENDING],
                        "{case}: the hold no longer delays comparison"
                    );
                    assert!(supervisor.take_respawn_requests().is_empty(), "{case}");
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
            if let Some(mut metadata) = turn {
                metadata.operation.as_mut().unwrap().outcome =
                    Some(AcpOriginalRequestResult::Succeeded);
                metadata.prompt_observation = Some(AcpPromptObservation::Written {
                    window_id: AcpPromptWindowId::new(),
                });
                record_turn_event(&state, &row.id, &ends_work, &metadata);
                assert_eq!(
                    state
                        .acp_event_store
                        .has_in_flight_main_turn(&row.id)
                        .unwrap(),
                    Known(false),
                    "{case}: the same Native operation ended"
                );
            } else {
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
            }
            restart_changed_sessions(&state).await;
            assert_eq!(
                notices(&state, "s-mcp"),
                [PENDING],
                "{case}: the work ended"
            );
            assert!(supervisor.take_respawn_requests().is_empty(), "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_mcp_check_stays_queued_while_native_new_is_pending() {
        use serde_json::json;

        with_managed(|scope| {
            Box::pin(async move {
                let state = scope.state.clone();
                let supervisor = &state.acp_supervisor;
                let project = scope.tempdir();
                let (started, mut request_ids) = tokio::sync::mpsc::unbounded_channel();
                let (config, peer) =
                    scope.native_peer(project.path().into(), "codex", "codex", move |request| {
                        match request["method"].as_str().unwrap() {
                            "initialize" => Some(json!({
                                "jsonrpc": "2.0", "id": request["id"], "result": {
                                    "protocolVersion": 1, "agentCapabilities": {"loadSession": true}
                                }
                            })),
                            "session/new" => {
                                started.send(request["id"].clone()).unwrap();
                                None
                            }
                            method => panic!("unexpected Native request: {method}"),
                        }
                    });
                let managed = scope.spawn(config, "mcp-during-connect").await.unwrap();
                let request = tokio::time::timeout(Duration::from_secs(10), request_ids.recv())
                    .await
                    .expect("the peer receives New")
                    .expect("the peer withheld its reply");
                let id = managed.id.as_str();
                let storage = crate::session::Storage::open_reference("test").unwrap();
                let read_row = || {
                    storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap()
                };
                let Some(AcpEstablishment::Pending { attempt, .. }) = read_row().acp_establishment
                else {
                    panic!("Native New must still be pending");
                };
                std::fs::write(
                    crate::session::get_app_dir().unwrap().join("mcp.json"),
                    r#"{"mcpServers":{"docs":{"command":"docs"}}}"#,
                )
                .unwrap();
                supervisor.note_mcp_changed();
                restart_changed_sessions(&state).await;
                assert!(supervisor
                    .mcp_checks()
                    .iter()
                    .any(|(queued, _)| queued == id));
                assert!(notices(&state, id).is_empty());
                assert!(supervisor.take_respawn_requests().is_empty());

                let sid = uuid::Uuid::new_v4().to_string();
                peer.send(json!({"jsonrpc": "2.0", "id": request, "result": {"sessionId": sid}}))
                    .await;
                managed.ready().await;
                supervisor.flush_session_events(id).await.unwrap();
                let sealed = read_row();
                assert_eq!(
                    sealed.acp_establishment,
                    Some(AcpEstablishment::Applied {
                        attempt_id: attempt.id
                    })
                );
                assert_eq!(sealed.acp_session_id.as_deref(), Some(sid.as_str()));
                assert_eq!(
                    state.acp_event_store.holds_live_work(id).unwrap(),
                    Known(false)
                );
                assert_eq!(supervisor.running_lease(id), Some(managed.lease.clone()));
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_incomplete_comparison_leaves_the_worker_running() {
        struct Silent;

        impl McpRewriter for Silent {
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
                set_rewriter(Some(Arc::new(Silent)));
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
        with_managed(|scope| {
            Box::pin(async move {
                for since in [
                    Since::Prompted,
                    Since::Signalled,
                    Since::Writing,
                    Since::WritingBeforeComparison,
                ] {
                    let live = saved_reload_session(scope, &format!("mcp-stop-{since:?}")).await;
                    let id = live.id();
                    let lease = &live.client.lease;
                    let supervisor = &live.state.acp_supervisor;
                    let observe = || Observed {
                        lease,
                        admissions: lease.admissions(),
                        latest_seq: Some(supervisor.settled_seq(id).unwrap()),
                    };
                    let stop = |observed, compared| async move {
                        tokio::time::timeout(Duration::from_secs(10), async {
                            loop {
                                let result =
                                    supervisor.shutdown_for_reload(id, observed, compared).await;
                                match result {
                                    Err(error) if error.is_registry_busy() => {
                                        tokio::task::yield_now().await;
                                    }
                                    result => break result,
                                }
                            }
                        })
                        .await
                        .expect("reload can acquire the exact session fences")
                    };
                    let observed = observe();
                    let mut compared = supervisor.mcp_revision();
                    let write = match since {
                        Since::Prompted => {
                            supervisor.publish_user_prompt(id, "go".into()).await;
                            None
                        }
                        Since::Signalled => {
                            supervisor.note_mcp_changed();
                            None
                        }
                        Since::Writing | Since::WritingBeforeComparison => {
                            let (stored, on_disk) = tokio::sync::oneshot::channel();
                            let (release, released) = tokio::sync::oneshot::channel();
                            let release = scope.hold_release(release);
                            let state = live.state.clone();
                            let write = scope.spawn_helper(async move {
                                crate::server::api::run_write(&state, move || {
                                    let path =
                                        crate::session::get_app_dir().unwrap().join("mcp.json");
                                    std::fs::write(path, r#"{"mcpServers":{}}"#).unwrap();
                                    stored.send(()).unwrap();
                                    released.blocking_recv().unwrap();
                                    Ok(())
                                })
                                .await
                                .unwrap();
                            });
                            tokio::time::timeout(Duration::from_secs(10), on_disk)
                                .await
                                .expect("the dashboard stores MCP settings")
                                .unwrap();
                            if since == Since::WritingBeforeComparison {
                                compared = supervisor.mcp_revision();
                            }
                            Some((release, write))
                        }
                    };

                    let stopped = stop(observed, compared).await;

                    assert!(
                        matches!(stopped, Err(SupervisorError::Superseded(_))),
                        "{since:?}: {stopped:?}"
                    );
                    assert_eq!(
                        supervisor.running_lease(id),
                        Some(lease.clone()),
                        "{since:?}"
                    );
                    assert!(
                        !McpStamp::reload_held(id),
                        "{since:?}: a refused stop holds nothing"
                    );
                    if let Some((release, write)) = write {
                        assert!(release.release());
                        write.await.unwrap();
                        assert!(supervisor.mcp_unchanged_since(supervisor.mcp_revision()));
                    }

                    // A fresh observation can stop this worker once the race is gone.
                    supervisor.flush_session_events(id).await.unwrap();
                    stop(observe(), supervisor.mcp_revision())
                        .await
                        .unwrap_or_else(|error| panic!("{since:?}: fresh stop failed: {error}"));
                    assert!(supervisor.running_lease(id).is_none(), "{since:?}");
                    assert!(McpStamp::reload_held(id), "{since:?}");
                }
            })
        })
        .await;
    }
}
