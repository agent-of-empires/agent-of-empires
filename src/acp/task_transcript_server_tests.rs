use crate::acp::background_agent::TailerStart;
use crate::acp::establishment::NativeResourceAuthority;
use crate::acp::event_sender::{AcpEventData, SdkEvent};
use crate::acp::state::{BackgroundTaskStatus, Event};
use crate::acp::task_transcript::{ActiveTasks, IdleHook, TaskTailer, READ_CHUNK_BYTES};
use crate::acp::workflow_journal::WorkflowJournal;
use crate::file_watch::FileWatchService;
use crate::server::managed::{with_managed, ManagedClient, ManagedScope, NativePeer};
use std::io::Write;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver};

const NOTIFIED_AT: &str = "2026-01-01T00:00:05Z";

/// The shape of the entries Claude Code writes: a JSON line whose string
/// holds the notification.
fn notification_line(task_id: &str, status: Option<&str>) -> String {
    let status = status
        .map(|s| format!("<status>{s}</status>\\n"))
        .unwrap_or_default();
    format!(
            "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"timestamp\":\"{NOTIFIED_AT}\",\"content\":\"<task-notification>\\n<task-id>{task_id}</task-id>\\n<tool-use-id>toolu_1</tool-use-id>\\n{status}</task-notification>\"}}\n"
        )
}

struct Fixture {
    _managed: ManagedClient,
    _peer: NativePeer,
    authority: Arc<NativeResourceAuthority>,
    prior_authority: Option<Arc<NativeResourceAuthority>>,
    second_authority: Option<Arc<NativeResourceAuthority>>,
    workflow: Option<(
        crate::acp::state::WorkflowLaunch,
        crate::acp::state::WorkflowAgents,
    )>,
    session_id: String,
    task_id: String,
    home: PathBuf,
    transcript: PathBuf,
    active: Arc<ActiveTasks>,
    tx: Option<Sender<SdkEvent>>,
    rx: Receiver<SdkEvent>,
    idle: IdleHook,
    idle_rx: UnboundedReceiver<()>,
}

enum FixtureSource<'a> {
    Bash(Option<&'a str>),
    BashPair,
    Workflow,
}

async fn fixture(scope: &mut ManagedScope, initial: &str) -> Fixture {
    fixture_with_prior(scope, initial, None).await
}

async fn fixture_with_prior(
    scope: &mut ManagedScope,
    initial: &str,
    prior_tool: Option<&str>,
) -> Fixture {
    fixture_for(scope, initial, FixtureSource::Bash(prior_tool)).await
}

async fn fixture_for(
    scope: &mut ManagedScope,
    initial: &str,
    source: FixtureSource<'_>,
) -> Fixture {
    let prior_tool = match &source {
        FixtureSource::Bash(prior) => *prior,
        FixtureSource::BashPair | FixtureSource::Workflow => None,
    };
    let selected_task = "t-1";
    let mut native = resource_test_support::NativeBootstrap::new(scope, "claude").await;
    let prompt = native.start_prompt().await;
    let home = native.home.clone();
    let session_id = native.session_id.clone();
    let transcript = native.transcript.clone();
    let receipt = Arc::clone(&native.receipt);
    let workflow = if matches!(source, FixtureSource::Workflow) {
        let workflow_dir = home.join("projects/-enc/subagents/workflows/wf_1");
        std::fs::create_dir_all(&workflow_dir).unwrap();
        let workflow_dir = std::fs::canonicalize(workflow_dir).unwrap();
        std::fs::write(workflow_dir.join("agent-a1.jsonl"), "").unwrap();
        std::fs::write(workflow_dir.join("journal.jsonl"),
                "{\"type\":\"started\",\"agentId\":\"a1\",\"label\":\"draft:one\",\"phase\":\"Draft\",\"key\":\"k1\"}\n").unwrap();
        native
            .tool(
                scope,
                "toolu_1",
                "Workflow",
                serde_json::json!({
                    "status":"async_launched","taskId":"t-1","runId":"wf_1",
                    "workflowName":"drafts","transcriptDir":workflow_dir
                }),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut parent, mut child) = (false, false);
            while !parent || !child {
                match native
                    .managed
                    .recv()
                    .await
                    .expect("original Native observer remains open")
                {
                    Event::BackgroundTaskStarted {
                        task_id,
                        tool_call_id: Some(tool),
                        workflow: Some(run),
                        ..
                    } if task_id == "t-1" && tool == "toolu_1" && run.run_id == "wf_1" => {
                        parent = true
                    }
                    Event::BackgroundAgentLaunched {
                        agent_id,
                        tool_call_id,
                        workflow: Some(run),
                        ..
                    } if agent_id == "a1" && tool_call_id == "toolu_1" && run.run_id == "wf_1" => {
                        child = true
                    }
                    Event::BackgroundTaskFinished { .. }
                    | Event::BackgroundAgentCompleted { .. } => {
                        panic!("bootstrap tracking ended before hydration")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("real workflow parent and child allocations are published");
        let launch = scope
            .state
            .acp_event_store
            .unresolved_background_task_launches(&native.managed.id)
            .unwrap()
            .into_iter()
            .find(|launch| {
                launch.task_id == "t-1" && launch.tool_call_id.as_deref() == Some("toolu_1")
            })
            .unwrap();
        let parent = launch.witness.as_ref().expect("actual parent allocation");
        let child = launch
            .workflow_agents
            .resources
            .get("a1")
            .expect("actual child allocation");
        assert!(matches!(child.selector.as_ref(),
                crate::acp::establishment::NativeResourceSelector::WorkflowChild {
                    parent_allocation, run_id, task_id, agent_id, output_file,
                    source: crate::acp::establishment::NativeResourceLocation::Host,
                } if *parent_allocation == parent.allocation && run_id == "wf_1" && task_id == "t-1"
                    && agent_id == "a1" && output_file == workflow_dir.join("agent-a1.jsonl").to_str().unwrap()));
        Some((launch.workflow.unwrap(), launch.workflow_agents))
    } else {
        for tool in prior_tool.into_iter().chain(std::iter::once("toolu_1")) {
            native
                .tool(
                    scope,
                    tool,
                    "Bash",
                    serde_json::json!({"backgroundTaskId":selected_task}),
                )
                .await;
            tokio::time::timeout(Duration::from_secs(10), async {
                    while !matches!(native.managed.recv().await,
                        Some(Event::BackgroundTaskStarted { task_id, tool_call_id: Some(actual), .. })
                            if task_id == selected_task && actual == tool)
                    {}
                }).await.expect("actual Native task allocation is published");
        }
        if matches!(source, FixtureSource::BashPair) {
            native
                .tool(
                    scope,
                    "toolu_2",
                    "Bash",
                    serde_json::json!({"backgroundTaskId":"t-2"}),
                )
                .await;
        }
        None
    };
    let mut witness = None;
    let mut prior_witness = None;
    let mut second_witness = None;
    for stored in scope
        .state
        .acp_event_store
        .replay_from(&native.managed.id, 0)
        .unwrap()
    {
        if let Event::BackgroundTaskStarted {
            task_id,
            tool_call_id: Some(tool),
            ..
        } = stored.event.as_ref()
        {
            if matches!(source, FixtureSource::BashPair) && task_id == "t-2" && tool == "toolu_2" {
                if let Some(allocated) = stored.metadata.resource_witness {
                    assert!(second_witness.replace(allocated).is_none());
                }
                continue;
            }
            if task_id != selected_task {
                continue;
            }
            let Some(allocated) = stored.metadata.resource_witness else {
                assert_eq!(
                    stored.metadata.scope,
                    crate::acp::event_sender::EventScope::HistoryOnly
                );
                assert!(stored.metadata.resource_ref.is_none());
                continue;
            };
            assert_eq!(stored.metadata.resource_ref, Some(allocated.allocation));
            if tool == "toolu_1" {
                assert!(witness.replace(allocated).is_none());
            } else if Some(tool.as_str()) == prior_tool {
                assert!(prior_witness.replace(allocated).is_none());
            }
        }
    }
    // Detach does not end a foreground turn. Complete the Native launch
    // prompt first so the persisted tasks are the only remaining work.
    native.finish_prompt(&prompt).await;
    native.quiesce(scope).await;
    let managed = native.managed;
    let peer = native.peer;
    let authority = NativeResourceAuthority::adopt(
        witness.expect("original allocated witness"),
        receipt.as_ref(),
    )
    .unwrap();
    let prior_authority = prior_witness
        .map(|witness| NativeResourceAuthority::adopt(witness, receipt.as_ref()).unwrap());
    assert_eq!(prior_authority.is_some(), prior_tool.is_some());
    let second_authority = second_witness
        .map(|witness| NativeResourceAuthority::adopt(witness, receipt.as_ref()).unwrap());
    if let Some(prior) = &prior_authority {
        assert!(matches!(prior.selector(),
                crate::acp::establishment::NativeResourceSelector::Task {
                    task_id, tool_call_id: Some(tool), session_id: native, claude_home, workflow: None,
                } if task_id == selected_task && Some(tool.as_str()) == prior_tool
                    && native == &session_id && claude_home == home.as_path()));
        assert_ne!(
            prior.witness().unwrap().allocation,
            authority.witness().unwrap().allocation
        );
    }
    assert!(matches!(authority.selector(),
            crate::acp::establishment::NativeResourceSelector::Task {
                task_id, tool_call_id: Some(tool), session_id: native, claude_home, workflow: selected,
            } if task_id == selected_task && tool == "toolu_1" && native == &session_id && claude_home == home.as_path()
                && selected.as_ref().map(|run| run.run_id.as_str()) == workflow.as_ref().map(|(run, _)| run.run_id.as_str())));
    std::fs::write(&transcript, initial).unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
    Fixture {
        task_id: selected_task.to_string(),
        home,
        _managed: managed,
        _peer: peer,
        authority,
        prior_authority,
        second_authority,
        workflow,
        session_id,
        transcript,
        active: Arc::default(),
        tx: Some(tx),
        rx,
        idle: Arc::new(move || {
            let _ = idle_tx.send(());
        }),
        idle_rx,
    }
}

impl Fixture {
    fn tailer(&self, watch: Arc<FileWatchService>, start: TailerStart) -> TaskTailer {
        TaskTailer {
            tool_call_id: Some("toolu_1".into()),
            monitor: None,
            claude_home: Some(self.home.clone()),
            watch: Arc::clone(&watch),
            task_id: self.task_id.clone(),
            session_id: self.session_id.clone(),
            active: self.active.clone(),
            event_tx: self.tx.as_ref().expect("sender kept").downgrade().into(),
            start,
            authority: Arc::clone(&self.authority),
            idle: self.idle.clone(),
            workflow: self
                .workflow
                .as_ref()
                .map(|(launch, known)| WorkflowJournal {
                    launch: launch.clone(),
                    known: known.clone(),
                    tool_call_id: "toolu_1".into(),
                    claude_home: self.home.clone(),
                    bg_agents: Arc::default(),
                    watch: Arc::clone(&watch),
                    event_tx: self.tx.as_ref().expect("sender kept").downgrade().into(),
                }),
        }
    }

    async fn spawn_with(&self, watch: Arc<FileWatchService>, start: TailerStart) {
        drop(
            tokio::time::timeout(
                Duration::from_secs(10),
                self.tailer(watch, start).spawn(None),
            )
            .await
            .expect("task registration finishes")
            .expect("task registers on the first launch"),
        );
    }

    async fn spawn(&self, start: TailerStart) {
        self.spawn_with(FileWatchService::new().unwrap(), start)
            .await;
    }

    /// Waits until a tailer has scanned everything written so far and is
    /// waiting for the next change. A later append can then only be found
    /// by a wake, never by the initial catch-up. The deadline only bounds
    /// a failure.
    async fn parked(&mut self) {
        tokio::time::timeout(Duration::from_secs(10), self.idle_rx.recv())
            .await
            .expect("the tailer reached its wait")
            .expect("hook alive");
    }

    fn append(&self, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// The next event. The deadline only bounds a failure, and sits well
    /// below the safety re-read, so an event here was a wake.
    async fn next(&mut self) -> AcpEventData {
        match tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
            .await
            .expect("an event within the deadline")
            .expect("channel open")
        {
            SdkEvent::Data(data) => data,
            other => panic!("unexpected control event: {other:?}"),
        }
    }

    /// Drops the connection's strong sender, as a lost worker does.
    fn drop_sender(&mut self) {
        self.tx = None;
    }

    async fn released_task(&self, task_id: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.active.contains(task_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the tailer released its slot");
    }

    async fn released(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.active.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the tailer released its slot");
    }
}

fn finished_id(data: &AcpEventData) -> &str {
    match data.event.as_ref() {
        Event::BackgroundTaskFinished { task_id, .. } => task_id,
        other => panic!("expected BackgroundTaskFinished, got {other:?}"),
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_change_after_the_initial_scan_wakes_the_tailer() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
            f.spawn(TailerStart::Live).await;
            f.parked().await;
            // Another task's end first: the tailer keeps following.
            f.append(&notification_line("t-9", Some("completed")));
            f.append(&notification_line("t-1", Some("completed")));
            assert_eq!(finished_id(&f.next().await), "t-1");
            f.released().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_single_task_launch_survives_registry_contention() {
    with_managed(|scope| {
        Box::pin(async move {
            use crate::process::worker_registry::{try_registry_lock, RegistryBusy};
            use std::future::Future;
            use std::task::{Context, Waker};

            let mut f = fixture(scope, "").await;
            let event = Event::BackgroundTaskStarted {
                task_id: f.task_id.clone(),
                tool_call_id: Some("toolu_1".into()),
                description: None,
                workflow: None,
                started_at: None,
            };
            let mut launch = std::pin::pin!(f
                .tailer(FileWatchService::noop(), TailerStart::Resumed)
                .spawn(Some(event)));
            {
                let exclusion = resource_test_support::retry_registry_busy(async || {
                    try_registry_lock(&f._managed.id)?.ok_or_else(|| RegistryBusy.into())
                })
                .await;
                assert!(launch
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
                assert!(f.active.is_empty());
                assert!(f.rx.try_recv().is_err());
                drop(exclusion);
            }

            let tailer = tokio::time::timeout(Duration::from_secs(10), launch)
                .await
                .expect("launch completes after the registry unlocks")
                .expect("the original launch registers a tailer");
            let start = f.next().await;
            assert!(matches!(
                start.event.as_ref(),
                Event::BackgroundTaskStarted { .. }
            ));
            f.parked().await;
            f.append(&notification_line("t-1", Some("completed")));
            assert_eq!(finished_id(&f.next().await), "t-1");
            resource_test_support::join(tailer).await;
            assert!(f.rx.try_recv().is_err());
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn without_a_watcher_a_later_append_is_found_by_the_fallback_poll() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
            f.spawn_with(FileWatchService::noop(), TailerStart::Live)
                .await;
            // A no-op watcher hands back a closed channel, so the tailer switches
            // to polling right after its first checkpoint, and rescans once on
            // the way. Only the second checkpoint is after that switch: an append
            // here can no longer be caught by the rescan, only by a poll.
            f.parked().await;
            f.parked().await;
            f.append(&notification_line("t-1", Some("failed")));
            assert_eq!(finished_id(&f.next().await), "t-1");
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_stopped_task_reports_one_end_and_releases_its_slot() {
    with_managed(|scope| {
            Box::pin(async move {
                let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
                f.spawn(TailerStart::Live).await;
                f.parked().await;
                f.active.stop("t-1");
                let finished = f.next().await;
                assert!(matches!(finished.event.as_ref(),
                Event::BackgroundTaskFinished { task_id, status:Some(BackgroundTaskStatus::Stopped), ended_at: Some(_), .. } if task_id == "t-1"));
                assert_eq!(
                    finished.metadata.resource_ref,
                    Some(f.authority.witness().unwrap().allocation)
                );
                f.released().await;
                f.active.stop("t-1");
                assert!(
                    f.active.take_early_stop("t-1"),
                    "a stop with no tailer is kept"
                );
                f.append(&notification_line("t-1", Some("completed")));
                f.drop_sender();
                assert!(f.rx.recv().await.is_none(), "no second end event");
            })
        })
        .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_new_launch_forgets_an_earlier_stop_of_its_id() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
            f.active.stop("t-1");
            f.spawn(TailerStart::Live).await;
            assert!(!f.active.take_early_stop("t-1"));
            f.drop_sender();
            f.released().await;
        })
    })
    .await;
}

/// A task still open in the persisted log whose `TaskStop` result arrives
/// before tailing resumes ends Idle.
#[tokio::test]
#[serial_test::serial]
async fn a_stop_before_resume_ends_the_persisted_task() {
    with_managed(|scope| {
        Box::pin(async move {
            use crate::session::Status;

            let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
            let store = &scope.state.acp_event_store;
            let id = &f._managed.id;
            let mut state = crate::acp::state::AcpState::new(
                crate::acp::state::AcpSessionId(id.clone()),
                crate::acp::state::AgentName("claude".into()),
                None,
            );
            let page = store.replay_page(id, 0, None).unwrap();
            for stored in page.events {
                state
                    .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                    .unwrap();
            }
            let seq = page.highest_seq + 1;
            assert_eq!(state.sidebar_phase, crate::acp::state::SidebarPhase::Idle);
            assert_eq!(
                state.sidebar_status(),
                Status::Running,
                "before resumed tailing: unavailable={:?}, phase={:?}",
                state.connection_unavailable,
                state.sidebar_phase,
            );
            f.active.stop("t-1");
            f.spawn(TailerStart::Resumed).await;
            let finished = f.next().await;
            assert_eq!(finished_id(&finished), "t-1");
            assert_eq!(
                finished.metadata.resource_ref,
                Some(f.authority.witness().unwrap().allocation)
            );
            state
                .apply_scoped_event(seq, finished.event.as_ref(), &finished.metadata)
                .unwrap();
            assert_eq!(state.sidebar_status(), Status::Idle);
            f.released().await;
        })
    })
    .await;
}

/// Stopping one of two tracked tasks leaves the other followed and the
/// session Running until it ends too.
#[tokio::test]
#[serial_test::serial]
async fn a_stop_leaves_the_other_tracked_task_running() {
    with_managed(|scope| {
        Box::pin(async move {
            use crate::session::Status;

            let mut f = fixture_for(scope, "{\"type\":\"user\"}\n", FixtureSource::BashPair).await;
            let second = f.second_authority.as_ref().unwrap().clone();
            let mut state = scope
                .state
                .session_service
                .fold_control_state(&f._managed.id)
                .await
                .unwrap();
            let seq = scope
                .state
                .acp_event_store
                .highest_seq(&f._managed.id)
                .unwrap()
                + 1;
            assert_eq!(state.sidebar_phase, crate::acp::state::SidebarPhase::Idle);
            assert_eq!(state.sidebar_status(), Status::Running);
            let watch = FileWatchService::new().unwrap();
            f.spawn_with(watch.clone(), TailerStart::Live).await;
            f.parked().await;
            let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel();
            let idle: IdleHook = Arc::new(move || {
                let _ = idle_tx.send(());
            });
            drop(
                resource_test_support::wait_for_tracking(async || {
                    let mut tailer = f.tailer(watch.clone(), TailerStart::Live);
                    tailer.task_id = "t-2".into();
                    tailer.tool_call_id = Some("toolu_2".into());
                    tailer.authority = second.clone();
                    tailer.idle = idle.clone();
                    tailer.spawn(None).await
                })
                .await,
            );
            tokio::time::timeout(Duration::from_secs(10), idle_rx.recv())
                .await
                .expect("second tailer reached its wait")
                .expect("second hook alive");
            f.active.stop("t-1");
            let finished = f.next().await;
            assert_eq!(finished_id(&finished), "t-1");
            state
                .apply_scoped_event(seq, finished.event.as_ref(), &finished.metadata)
                .unwrap();
            f.released_task("t-1").await;
            assert!(f.active.contains("t-2"), "t-2 is still followed");
            assert_eq!(state.sidebar_status(), Status::Running);
            f.append(&notification_line("t-2", Some("completed")).replace("toolu_1", "toolu_2"));
            let finished = f.next().await;
            assert_eq!(finished_id(&finished), "t-2");
            assert_eq!(
                finished.metadata.resource_ref,
                Some(second.witness().unwrap().allocation)
            );
            state
                .apply_scoped_event(seq + 1, finished.event.as_ref(), &finished.metadata)
                .unwrap();
            assert_eq!(state.sidebar_status(), Status::Idle);
            f.released().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_workflow_stopped_before_resume_settles_its_agents() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture_for(scope, "{\"type\":\"user\"}\n", FixtureSource::Workflow).await;
            f.active.stop("t-1");
            f.spawn_with(FileWatchService::noop(), TailerStart::Resumed)
                .await;
            assert_agent_settled_then_finished(&mut f).await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_stopped_workflow_settles_its_agents_before_it_finishes() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture_for(scope, "{\"type\":\"user\"}\n", FixtureSource::Workflow).await;
            f.spawn_with(FileWatchService::noop(), TailerStart::Resumed)
                .await;
            f.parked().await;
            f.active.stop("t-1");
            assert_agent_settled_then_finished(&mut f).await;
        })
    })
    .await;
}

async fn assert_agent_settled_then_finished(f: &mut Fixture) {
    let child_allocation = f.workflow.as_ref().unwrap().1.resources["a1"].allocation;
    let detached = f.next().await;
    assert!(matches!(detached.event.as_ref(),
            Event::BackgroundAgentCompleted { agent_id, status: crate::acp::state::BackgroundAgentStatus::Detached, .. }
                if agent_id == "a1"));
    assert_eq!(detached.metadata.resource_ref, Some(child_allocation));
    let finished = f.next().await;
    assert_eq!(finished_id(&finished), "t-1");
    assert_eq!(
        finished.metadata.resource_ref,
        Some(f.authority.witness().unwrap().allocation)
    );
    f.released().await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_notification_before_the_tailer_started_is_still_found() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, &notification_line("t-1", Some("failed"))).await;
            f.spawn(TailerStart::Live).await;
            assert_eq!(finished_id(&f.next().await), "t-1");
        })
    })
    .await;
}

// Recovered children settle before their parent, under original allocation IDs.
#[tokio::test]
#[serial_test::serial]
async fn a_workflow_run_settles_its_agents_before_it_finishes() {
    with_managed(|scope| Box::pin(async move {
            let mut f = fixture_for(scope, &notification_line("t-1", Some("completed")), FixtureSource::Workflow).await;
            let (launch, known) = f.workflow.as_ref().unwrap();
            let child_allocation = known.resources["a1"].allocation;
            std::fs::remove_dir_all(&launch.transcript_dir).unwrap();
            f.spawn_with(FileWatchService::noop(), TailerStart::Resumed).await;
            let detached = f.next().await;
            assert!(matches!(detached.event.as_ref(),
                Event::BackgroundAgentCompleted { agent_id, status: crate::acp::state::BackgroundAgentStatus::Detached, .. }
                    if agent_id == "a1"));
            assert_eq!(detached.metadata.resource_ref, Some(child_allocation));
            let finished = f.next().await;
            assert_eq!(finished_id(&finished), "t-1");
            assert_eq!(finished.metadata.resource_ref, Some(f.authority.witness().unwrap().allocation));
            f.released().await;
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_resumed_tailer_scans_the_whole_transcript() {
    with_managed(|scope| {
        Box::pin(async move {
            // The notification sits beyond the live lookback window and many
            // chunks in.
            let mut initial = "x".repeat(READ_CHUNK_BYTES * 3);
            initial.push('\n');
            initial.push_str(&notification_line("t-1", Some("killed")));
            let mut resumed = fixture(scope, &initial).await;
            resumed.spawn(TailerStart::Resumed).await;
            // It ended while the daemon was down: the finish keeps that time.
            match resumed.next().await.event.as_ref() {
                Event::BackgroundTaskFinished {
                    task_id,
                    status: Some(BackgroundTaskStatus::Killed),
                    ended_at,
                    ..
                } => {
                    assert_eq!(task_id, "t-1");
                    assert_eq!(
                        ended_at.map(|at| at.to_rfc3339()).as_deref(),
                        Some("2026-01-01T00:00:05+00:00")
                    );
                }
                other => panic!("expected BackgroundTaskFinished, got {other:?}"),
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_transcript_that_cannot_be_found_ends_tracking() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "").await;
            std::fs::remove_file(&f.transcript).unwrap();
            f.spawn_with(FileWatchService::noop(), TailerStart::Live)
                .await;
            let end = f.next().await;
            assert_eq!(finished_id(&end), "t-1");
            assert!(matches!(
                end.event.as_ref(),
                Event::BackgroundTaskFinished {
                    status: None,
                    exit_code: None,
                    ended_at: None,
                    ..
                }
            ));
            assert!(end.metadata.host_action);
            assert_eq!(
                end.metadata.resource_ref,
                Some(f.authority.witness().unwrap().allocation)
            );
            f.released().await;
            f.drop_sender();
            assert!(f.rx.recv().await.is_none());
        })
    })
    .await;
}
#[tokio::test]
#[serial_test::serial]
async fn a_poisoned_in_flight_set_does_not_strand_the_task() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, &notification_line("t-1", Some("completed"))).await;
            let active = f.active.clone();
            // A tailer that panicked while holding the set's lock.
            let _ = std::thread::spawn(move || {
                active.with_lock_for_test(|| panic!("poison the in-flight set"));
            })
            .join();
            assert!(f.active.is_poisoned_for_test());

            f.spawn(TailerStart::Live).await;
            assert_eq!(finished_id(&f.next().await), "t-1");
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_task_already_tracked_is_not_tailed_twice() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "").await;
            f.spawn(TailerStart::Live).await;
            f.parked().await;
            assert!(f
                .tailer(FileWatchService::new().unwrap(), TailerStart::Live)
                .spawn(None)
                .await
                .is_none());
            f.append(&notification_line("t-1", Some("completed")));
            assert_eq!(finished_id(&f.next().await), "t-1");
            f.released().await;
            // One tailer, one finish: nothing else is queued behind it.
            f.drop_sender();
            let rest = tokio::time::timeout(Duration::from_secs(5), f.rx.recv())
                .await
                .expect("channel closes once the tailers are gone");
            assert!(rest.is_none(), "a second finish was published: {rest:?}");
        })
    })
    .await;
}

/// A tailer waiting on a task that never reports must not keep the
/// worker's event channel open after the connection is gone, or the
/// drain never sees EOF and recovery never starts.
#[tokio::test]
#[serial_test::serial]
async fn a_pending_tailer_does_not_hold_the_event_channel_open() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "{\"type\":\"user\"}\n").await;
            f.spawn(TailerStart::Live).await;
            f.parked().await;

            f.drop_sender();
            let closed = tokio::time::timeout(Duration::from_secs(5), f.rx.recv())
                .await
                .expect("the channel closes with the connection, tailer or not");
            assert!(closed.is_none());

            // Its next wake finds no connection and ends it.
            f.append("{\"type\":\"user\"}\n");
            f.released().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_stop_after_tracking_gave_up_ends_the_task_as_stopped() {
    with_managed(|scope| Box::pin(async move {
        let mut f=fixture_for(scope,"",FixtureSource::Workflow).await;
        std::fs::remove_file(&f.transcript).unwrap();
        std::fs::remove_dir_all(&f.workflow.as_ref().unwrap().0.transcript_dir).unwrap();
        f.spawn_with(FileWatchService::noop(),TailerStart::Resumed).await;
        let active=f.active.clone();
        let publication=active.publication.lock().await;
        assert!(matches!(f.next().await.event.as_ref(),Event::BackgroundAgentCompleted {agent_id,..} if agent_id=="a1"));
        assert!(active.stop("t-1"));
        drop(publication);
        let end=f.next().await;
        assert!(matches!(end.event.as_ref(),Event::BackgroundTaskFinished {task_id,status:Some(BackgroundTaskStatus::Stopped),exit_code:None,ended_at:Some(_)} if task_id=="t-1"));
        assert_eq!(end.metadata.resource_ref,Some(f.authority.witness().unwrap().allocation));
    })).await;
}
#[tokio::test]
#[serial_test::serial]
async fn a_stop_while_the_end_waits_for_the_channel_is_not_lost() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = fixture(scope, "").await;
            std::fs::remove_file(&f.transcript).unwrap();
            let tx = f.tx.as_ref().unwrap();
            let events: crate::acp::event_sender::EventSender = tx.clone().into();
            for _ in 0..tx.capacity() {
                events.send(Event::ThinkingStarted).await.unwrap();
            }
            f.spawn_with(FileWatchService::noop(), TailerStart::Live)
                .await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while f.active.publication.try_lock().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the tailer is about to report");
            assert!(f.active.stop("t-1"));
            loop {
                let data = f.next().await;
                if matches!(data.event.as_ref(), Event::ThinkingStarted) {
                    continue;
                }
                assert!(matches!(
                    data.event.as_ref(),
                    Event::BackgroundTaskFinished {
                        status: Some(BackgroundTaskStatus::Stopped),
                        ..
                    }
                ));
                assert_eq!(
                    data.metadata.resource_ref,
                    Some(f.authority.witness().unwrap().allocation)
                );
                break;
            }
            assert!(!f.active.stop("t-1"));
        })
    })
    .await;
}
#[tokio::test]
#[serial_test::serial]
async fn a_reused_task_id_waits_for_its_captured_launch_completion() {
    with_managed(|scope| {
        Box::pin(async move {
            for start in [TailerStart::Live, TailerStart::Resumed] {
                let old =
                    notification_line("t-1", Some("completed")).replace("toolu_1", "toolu_old");
                let mut fixture = fixture(scope, &old).await;
                fixture.spawn(start).await;
                fixture.parked().await;
                assert!(fixture.rx.try_recv().is_err());
                fixture.append(&notification_line("t-1", Some("completed")));
                let finished = fixture.next().await;
                assert!(matches!(
                    finished.event.as_ref(),
                    Event::BackgroundTaskFinished {
                        task_id,
                        ended_at: Some(_), ..
                    } if task_id == "t-1"
                ));
                assert_eq!(
                    finished.metadata.resource_ref,
                    Some(fixture.authority.witness().unwrap().allocation)
                );
                fixture.released().await;
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_superseded_tailer_cannot_finish_or_release_the_new_launch() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut fixture = fixture_with_prior(scope, "", Some("toolu_old")).await;
            let tailer = |fixture: &Fixture, tool_call_id: &str| TaskTailer {
                claude_home: Some(fixture.home.clone()),
                watch: FileWatchService::new().unwrap(),
                task_id: "t-1".into(),
                tool_call_id: Some(tool_call_id.into()),
                monitor: None,
                session_id: fixture.session_id.clone(),
                active: fixture.active.clone(),
                event_tx: fixture.tx.as_ref().unwrap().downgrade().into(),
                start: TailerStart::Live,
                authority: Arc::clone(if tool_call_id == "toolu_1" {
                    &fixture.authority
                } else {
                    fixture
                        .prior_authority
                        .as_ref()
                        .expect("actual earlier allocation")
                }),
                idle: fixture.idle.clone(),
                workflow: None,
            };
            let old = resource_test_support::wait_for_tracking(async || {
                tailer(&fixture, "toolu_old").spawn(None).await
            })
            .await;
            fixture.parked().await;
            let new = resource_test_support::wait_for_tracking(async || {
                tailer(&fixture, "toolu_1").spawn(None).await
            })
            .await;
            tokio::time::timeout(Duration::from_secs(5), old)
                .await
                .unwrap()
                .unwrap();
            fixture.parked().await;
            fixture.append(
                &notification_line("t-1", Some("completed")).replace("toolu_1", "toolu_old"),
            );
            fixture.parked().await;
            assert!(fixture.rx.try_recv().is_err());
            fixture.append(&notification_line("t-1", Some("completed")));
            assert_eq!(finished_id(&fixture.next().await), "t-1");
            tokio::time::timeout(Duration::from_secs(5), new)
                .await
                .unwrap()
                .unwrap();
            fixture.released().await;
            fixture.drop_sender();
            assert!(fixture.rx.recv().await.is_none());
        })
    })
    .await;
}
pub(crate) mod resource_test_support {
    use crate::acp::background_agent::{ActiveAgents, TailerStart};
    use crate::acp::establishment::{NativeEstablishmentReceipt, NativeResourceAuthority};
    use crate::acp::event_sender::{AcpEventData, SdkEvent, WeakEventSender};
    use crate::acp::state::{BackgroundAgentStatus, Event, WorkflowAgents, WorkflowLaunch};
    use crate::acp::task_transcript::{shared_watch, ActiveTasks, TaskTailer};
    use crate::acp::workflow_journal::WorkflowJournal;
    use crate::file_watch::FileWatchService;
    use crate::process::worker_registry;
    use crate::server::managed::{ManagedClient, ManagedScope, NativePeer};
    use std::collections::HashSet;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;

    pub(crate) const STARTED_A1: &str = "{\"type\":\"started\",\"agentId\":\"a1\",\"label\":\"draft:one\",\"phase\":\"Draft\",\"key\":\"k1\"}\n";
    pub(crate) const STARTED_A2: &str = "{\"type\":\"started\",\"agentId\":\"a2\",\"label\":\"verify:one\",\"phase\":\"Verify\",\"key\":\"k2\"}\n";
    pub(crate) const RESULT_A1: &str = "{\"type\":\"result\",\"agentId\":\"a1\",\"key\":\"k1\",\"result\":{\"path\":\"/tmp/x.md\",\"summary\":\"drafted\"}}\n";

    pub(crate) fn append(path: &Path, bytes: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(bytes.as_bytes()).unwrap();
    }

    pub(crate) async fn next(rx: &mut mpsc::Receiver<SdkEvent>) -> AcpEventData {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("resource event deadline")
            .expect("resource channel remains open")
        {
            SdkEvent::Data(data) => data,
            other => panic!("unexpected private barrier: {other:?}"),
        }
    }

    pub(crate) async fn join(task: JoinHandle<()>) {
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("resource reader terminates")
            .unwrap();
    }

    pub(crate) async fn closed(rx: &mut mpsc::Receiver<SdkEvent>) -> Vec<AcpEventData> {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut data = Vec::new();
            while let Some(event) = rx.recv().await {
                match event {
                    SdkEvent::Data(event) => data.push(event),
                    other => panic!("unexpected private barrier: {other:?}"),
                }
            }
            data
        })
        .await
        .expect("weak followers release the resource channel")
    }

    pub(crate) async fn retry_registry_busy<T>(
        mut attempt: impl std::ops::AsyncFnMut() -> anyhow::Result<T>,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match attempt().await {
                    Err(error)
                        if error
                            .downcast_ref::<crate::process::worker_registry::RegistryBusy>()
                            .is_some() =>
                    {
                        tokio::task::yield_now().await;
                    }
                    result => return result.expect("captured resource operation"),
                }
            }
        })
        .await
        .expect("captured resource registry admission deadline")
    }

    pub(crate) async fn wait_for_tracking<T>(
        mut attempt: impl std::ops::AsyncFnMut() -> Option<T>,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(tracking) = attempt().await {
                    return tracking;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual captured tracking admission deadline")
    }

    pub(crate) struct NativeBootstrap {
        pub(crate) home: PathBuf,
        pub(crate) managed: ManagedClient,
        pub(crate) peer: NativePeer,
        pub(crate) receipt: Arc<NativeEstablishmentReceipt>,
        pub(crate) session_id: String,
        pub(crate) transcript: PathBuf,
        queue: Option<oneshot::Receiver<WeakEventSender>>,
        tracking: Option<oneshot::Receiver<crate::acp::acp_client::TrackingObservation>>,
        prompts: mpsc::UnboundedReceiver<serde_json::Value>,
    }

    impl NativeBootstrap {
        pub(crate) async fn new(scope: &mut ManagedScope, agent_key: &str) -> Self {
            let workdir = scope.tempdir();
            let (queue_tx, queue_rx) = oneshot::channel();
            let (tracking_tx, tracking_rx) = oneshot::channel();
            let (prompt_tx, prompts) = mpsc::unbounded_channel();
            scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
                queue: Some(queue_tx),
                tracking: Some(tracking_tx),
                ..Default::default()
            });
            // Multiple bootstraps in one scope share the Claude store.
            let native_id = format!("task-native-{}", uuid::Uuid::new_v4());
            let (config, peer) = scope.native_peer(
                workdir.path().to_path_buf(),
                agent_key,
                agent_key,
                move |request| {
                    let result = match request["method"].as_str()? {
                        "initialize" => {
                            serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                        }
                        "session/new" => serde_json::json!({"sessionId":native_id.as_str()}),
                        "session/prompt" => {
                            prompt_tx.send(request.clone()).unwrap();
                            return None;
                        }
                        _ => return None,
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                },
            );
            let managed = scope
                .spawn(config, format!("resource-fixture-{}", uuid::Uuid::new_v4()))
                .await
                .unwrap();
            managed.ready().await;
            let receipt = managed
                .actual()
                .establishment_projection()
                .unwrap()
                .receipt_snapshot()
                .unwrap();
            let session_id = receipt.session_id().unwrap().to_owned();
            let home = if agent_key == "claude" {
                managed
                    .actual()
                    .native_store
                    .as_ref()
                    .filter(|binding| binding.agent == agent_key && binding.filesystem == "host")
                    .and_then(|binding| binding.stores.first())
                    .expect("the actual original declares its host Claude store")
                    .clone()
            } else {
                workdir.path().to_path_buf()
            };
            if agent_key == "claude" {
                let isolated_home = PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"))
                    .canonicalize()
                    .expect("canonical isolated HOME");
                assert!(
                    home.starts_with(&isolated_home),
                    "Claude store {home:?} is outside isolated HOME {isolated_home:?}"
                );
            }
            let project = if agent_key == "claude" {
                let encoded = crate::session::capture::encode_claude_project_path(
                    &workdir.path().to_string_lossy(),
                );
                home.join("projects").join(encoded)
            } else {
                home.clone()
            };
            std::fs::create_dir_all(&project).unwrap();
            let transcript = project.join(format!("{session_id}.jsonl"));
            std::fs::write(&transcript, "").unwrap();
            Self {
                home,
                managed,
                peer,
                receipt,
                session_id,
                transcript,
                queue: Some(queue_rx),
                tracking: Some(tracking_rx),
                prompts,
            }
        }

        pub(super) async fn start_prompt(&mut self) -> serde_json::Value {
            self.managed
                .send_prompt("Launch a background task", &[])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), self.prompts.recv())
                .await
                .expect("actual Native launch prompt arrives")
                .expect("Native peer remains open")
        }

        pub(super) async fn finish_prompt(&mut self, prompt: &serde_json::Value) {
            self.peer
                .send(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": prompt["id"],
                    "result": {"stopReason": "end_turn"}
                }))
                .await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let event = self.managed.recv().await.expect("observer remains open");
                    if matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete")
                    {
                        break;
                    }
                }
            })
            .await
            .expect("the launch prompt's terminal event is published");
        }

        pub(crate) async fn take_tracking(
            &mut self,
        ) -> crate::acp::acp_client::TrackingObservation {
            self.tracking.take().unwrap().await.unwrap()
        }

        pub(crate) async fn tool(
            &self,
            scope: &ManagedScope,
            tool: &str,
            name: &str,
            response: serde_json::Value,
        ) {
            let frame = serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":self.session_id,"update":{
                        "sessionUpdate":"tool_call_update","toolCallId":tool,
                        "_meta":{"claudeCode":{"toolName":name,"toolResponse":response}}
                    }
                }
            });
            // A fresh Native frame may be history-only; never turn it into IO evidence.
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut seen = 0;
                loop {
                    self.peer.send(frame.clone()).await;
                    loop {
                        let mut count = 0;
                        for stored in scope
                            .state
                            .acp_event_store
                            .replay_from(&self.managed.id, 0)
                            .unwrap()
                        {
                            let matching = match stored.event.as_ref() {
                                Event::BackgroundAgentLaunched { tool_call_id, .. } => {
                                    name == "Agent" && tool_call_id == tool
                                }
                                Event::MonitorTaskStarted { tool_call_id, .. } => {
                                    name == "Monitor" && tool_call_id == tool
                                }
                                Event::BackgroundTaskStarted {
                                    tool_call_id: Some(actual),
                                    ..
                                } => !matches!(name, "Agent" | "Monitor") && actual == tool,
                                _ => false,
                            };
                            if matching {
                                count += 1;
                                if stored.metadata.resource_witness.is_some() {
                                    return;
                                }
                                assert_eq!(
                                    stored.metadata.scope,
                                    crate::acp::event_sender::EventScope::HistoryOnly
                                );
                                assert!(stored.metadata.resource_ref.is_none());
                            }
                        }
                        if count > seen {
                            seen = count;
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            })
            .await
            .expect("real Native frame reaches admitted first IO");
        }

        pub(crate) async fn quiesce(&mut self, scope: &mut ManagedScope) {
            let watcher = shared_watch();
            let tracking = self
                .tracking
                .take()
                .unwrap()
                .await
                .expect("actual SDK trackers observed");
            let queue = self
                .queue
                .take()
                .unwrap()
                .await
                .expect("actual SDK queue observed");
            tokio::time::timeout(
                Duration::from_secs(10),
                scope.state.acp_supervisor.detach_all(),
            )
            .await
            .expect("SDK cancellation releases its original resource drain");
            assert!(
                tracking.tasks.is_empty() && tracking.agents.is_empty(),
                "SDK owner cancellation releases its actual task and agent readers"
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                while queue.upgrade().is_some() || watcher.subscriber_count() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("detached bootstrap has no producer, watcher, or admitted reader");
            // SDK shutdown closes its socket before the runner commits detach.
            // That registry write can otherwise deny the adopted reader's IO.
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(registry) = worker_registry::try_registry_lock(&self.managed.id)
                        .expect("read original runner registry")
                    {
                        let record = registry.record().unwrap().expect("retained runner record");
                        assert!(self.receipt.owner.owns_record(&record));
                        if record.detached_at.is_some() {
                            break;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("original runner committed its detach");
        }
    }

    pub(crate) struct AgentFixture {
        _native: NativeBootstrap,
        pub(crate) path: PathBuf,
        pub(crate) authority: Arc<NativeResourceAuthority>,
    }

    impl AgentFixture {
        pub(crate) async fn new(scope: &mut ManagedScope) -> Self {
            // Gemini uses legacy Agent transcript tailing; Codex uses typed subagents.
            let mut native = NativeBootstrap::new(scope, "gemini").await;
            let path = native.home.join("agent.jsonl");
            std::fs::write(&path, "").unwrap();
            native
                .tool(
                    scope,
                    "toolu_1",
                    "Agent",
                    serde_json::json!({
                        "agentId":"dup","description":"fixture","prompt":"fixture",
                        "outputFile":path,"status":"async_launched"
                    }),
                )
                .await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match native
                        .managed
                        .recv()
                        .await
                        .expect("original Native observer remains open")
                    {
                        Event::BackgroundAgentLaunched {
                            agent_id,
                            tool_call_id,
                            ..
                        } if agent_id == "dup" && tool_call_id == "toolu_1" => break,
                        Event::BackgroundAgentCompleted { .. } => {
                            panic!("bootstrap Agent ended before hydration")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("Native Agent launch is published");
            let mut witness = None;
            for stored in scope
                .state
                .acp_event_store
                .replay_from(&native.managed.id, 0)
                .unwrap()
            {
                if matches!(stored.event.as_ref(), Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "dup")
                {
                    let Some(allocated) = stored.metadata.resource_witness else {
                        assert_eq!(
                            stored.metadata.scope,
                            crate::acp::event_sender::EventScope::HistoryOnly
                        );
                        assert!(stored.metadata.resource_ref.is_none());
                        continue;
                    };
                    assert_eq!(stored.metadata.resource_ref, Some(allocated.allocation));
                    assert!(witness.replace(allocated).is_none());
                }
            }
            native.quiesce(scope).await;
            let authority = NativeResourceAuthority::adopt(
                witness.expect("persisted Agent witness"),
                &native.receipt,
            )
            .unwrap();
            assert!(
                matches!(authority.selector(), crate::acp::establishment::NativeResourceSelector::Agent {
                agent_id, tool_call_id, output_file, source: crate::acp::establishment::NativeResourceLocation::Host,
            } if agent_id == "dup" && tool_call_id == "toolu_1" && output_file == path.to_str().unwrap())
            );
            Self {
                _native: native,
                path,
                authority,
            }
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) enum JournalPath {
        Inside,
        Outside,
        Escaping,
        Empty,
        Home,
    }

    pub(crate) struct WorkflowFixture {
        pub(crate) native: NativeBootstrap,
        pub(crate) dir: PathBuf,
        pub(crate) launch: WorkflowLaunch,
        pub(crate) known: WorkflowAgents,
        pub(crate) authority: Arc<NativeResourceAuthority>,
        pub(crate) active: Arc<ActiveTasks>,
        pub(crate) agents: Arc<ActiveAgents>,
        pub(crate) watch: Arc<FileWatchService>,
        pub(crate) tx: Option<mpsc::Sender<SdkEvent>>,
        pub(crate) rx: mpsc::Receiver<SdkEvent>,
    }

    impl WorkflowFixture {
        pub(crate) async fn new(
            scope: &mut ManagedScope,
            journal: &str,
            launched: &[&str],
            completed: &[&str],
            path: JournalPath,
        ) -> Self {
            let mut native = NativeBootstrap::new(scope, "claude").await;
            let inside = native.home.join("projects/-enc/subagents/workflows/wf_1");
            std::fs::create_dir_all(&inside).unwrap();
            let outside = match path {
                JournalPath::Outside | JournalPath::Escaping => Some(scope.tempdir()),
                _ => None,
            };
            let dir = match path {
                JournalPath::Inside => std::fs::canonicalize(&inside).unwrap(),
                JournalPath::Outside => outside.as_ref().unwrap().path().to_path_buf(),
                JournalPath::Escaping => {
                    let mut escaping = native.home.clone();
                    for _ in native.home.ancestors().skip(1) {
                        escaping.push("..");
                    }
                    escaping.push(outside.as_ref().unwrap().path().strip_prefix("/").unwrap());
                    assert_eq!(
                        std::fs::canonicalize(&escaping).unwrap(),
                        std::fs::canonicalize(outside.as_ref().unwrap().path()).unwrap()
                    );
                    escaping
                }
                JournalPath::Empty => PathBuf::new(),
                JournalPath::Home => native.home.clone(),
            };
            let writable = if dir.as_os_str().is_empty() {
                &inside
            } else {
                &dir
            };
            std::fs::write(writable.join("journal.jsonl"), journal).unwrap();
            for agent in ["a1", "a2"] {
                std::fs::write(writable.join(format!("agent-{agent}.jsonl")), "").unwrap();
            }
            native
                .tool(
                    scope,
                    "toolu_1",
                    "Workflow",
                    serde_json::json!({
                        "status":"async_launched","taskId":"t-1","runId":"wf_1",
                        "workflowName":"drafts","transcriptDir":dir
                    }),
                )
                .await;
            let expected_launched: HashSet<String> =
                launched.iter().map(|id| (*id).to_owned()).collect();
            let expected_completed: HashSet<String> =
                completed.iter().map(|id| (*id).to_owned()).collect();
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut parent = false;
                let mut seen_launched = HashSet::new();
                let mut seen_completed = HashSet::new();
                while !parent
                    || seen_launched != expected_launched
                    || seen_completed != expected_completed
                {
                    match native
                        .managed
                        .recv()
                        .await
                        .expect("original Native observer remains open")
                    {
                        Event::BackgroundTaskStarted {
                            task_id,
                            tool_call_id: Some(tool),
                            workflow: Some(run),
                            ..
                        } if task_id == "t-1" && tool == "toolu_1" && run.run_id == "wf_1" => {
                            parent = true
                        }
                        Event::BackgroundAgentLaunched { agent_id, .. } => {
                            assert!(expected_launched.contains(&agent_id));
                            seen_launched.insert(agent_id);
                        }
                        Event::BackgroundAgentCompleted {
                            agent_id, status, ..
                        } => {
                            assert!(expected_completed.contains(&agent_id));
                            assert_eq!(status, BackgroundAgentStatus::Completed);
                            seen_completed.insert(agent_id);
                        }
                        Event::BackgroundTaskFinished { .. } => {
                            panic!("bootstrap parent ended before hydration")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("real Workflow allocations/outcomes are published");
            let retained = scope
                .state
                .acp_event_store
                .unresolved_background_task_launches(&native.managed.id)
                .unwrap()
                .into_iter()
                .find(|launch| {
                    launch.task_id == "t-1" && launch.tool_call_id.as_deref() == Some("toolu_1")
                })
                .unwrap();
            let witness = retained.witness.expect("actual parent allocation");
            let launch = retained.workflow.unwrap();
            let known = retained.workflow_agents;
            assert_eq!(known.launched, expected_launched);
            assert_eq!(known.completed, expected_completed);
            for agent in launched {
                let child = known
                    .resources
                    .get(*agent)
                    .expect("persisted child allocation");
                assert!(
                    matches!(child.selector.as_ref(), crate::acp::establishment::NativeResourceSelector::WorkflowChild {
                    parent_allocation, run_id, task_id, agent_id, output_file,
                    source: crate::acp::establishment::NativeResourceLocation::Host,
                } if *parent_allocation == witness.allocation && run_id == "wf_1" && task_id == "t-1"
                    && agent_id == agent && output_file == dir.join(format!("agent-{agent}.jsonl")).to_str().unwrap())
                );
            }
            native.quiesce(scope).await;
            let authority = NativeResourceAuthority::adopt(witness, &native.receipt).unwrap();
            let (tx, rx) = mpsc::channel(64);
            Self {
                native,
                dir,
                launch,
                known,
                authority,
                active: Arc::default(),
                agents: Arc::default(),
                watch: FileWatchService::noop(),
                tx: Some(tx),
                rx,
            }
        }

        pub(crate) async fn start(&self) -> JoinHandle<()> {
            let tx = self.tx.as_ref().unwrap();
            wait_for_tracking(async || {
                TaskTailer {
                    claude_home: Some(self.native.home.clone()),
                    watch: Arc::clone(&self.watch),
                    task_id: "t-1".into(),
                    tool_call_id: Some("toolu_1".into()),
                    monitor: None,
                    session_id: self.native.session_id.clone(),
                    active: Arc::clone(&self.active),
                    event_tx: tx.downgrade().into(),
                    start: TailerStart::Resumed,
                    authority: Arc::clone(&self.authority),
                    idle: Arc::new(|| {}),
                    workflow: Some(WorkflowJournal {
                        launch: self.launch.clone(),
                        known: self.known.clone(),
                        tool_call_id: "toolu_1".into(),
                        claude_home: self.native.home.clone(),
                        bg_agents: Arc::clone(&self.agents),
                        watch: Arc::clone(&self.watch),
                        event_tx: tx.downgrade().into(),
                    }),
                }
                .spawn(None)
                .await
            })
            .await
        }

        pub(crate) fn append_journal(&self, lines: &str) {
            append(&self.dir.join("journal.jsonl"), lines);
        }

        pub(crate) async fn finish(&mut self, task: JoinHandle<()>) -> Vec<AcpEventData> {
            let text = "<task-notification>\n<task-id>t-1</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n</task-notification>";
            append(
                &self.native.transcript,
                &format!(
                    "{}\n",
                    serde_json::json!({
                        "type":"queue-operation","operation":"enqueue","timestamp":"2026-01-01T00:00:05Z","content":text
                    })
                ),
            );
            join(task).await;
            self.tx = None;
            let data = closed(&mut self.rx).await;
            self.released().await;
            let parent = data
                .last()
                .expect("parent completion published after journal settlement");
            assert!(
                matches!(parent.event.as_ref(), Event::BackgroundTaskFinished { task_id, .. } if task_id == "t-1")
            );
            assert_eq!(
                parent.metadata.resource_ref,
                Some(self.authority.witness().unwrap().allocation)
            );
            data
        }

        pub(crate) async fn released(&self) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !self.active.is_empty()
                    || !self.agents.is_empty()
                    || self.watch.subscriber_count() != 0
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("resource owners and watcher subscriptions released");
        }
    }
}

/// A script that exits says so only in the transcript.
#[tokio::test]
#[serial_test::serial]
async fn a_monitor_releases_its_wait_by_its_own_end_or_a_stop() {
    use crate::acp::state::BackgroundTaskStatus::{Completed, Stopped};
    use crate::server::managed::with_managed;
    use crate::server::task_transcript_server_tests::resource_test_support::NativeBootstrap;
    use serde_json::json;
    use std::time::Duration;

    with_managed(|scope| {
        Box::pin(async move {
            let end = json!({
                "type": "queue-operation", "operation": "enqueue",
                "content": "<task-notification><task-id>task-a</task-id><tool-use-id>call-a</tool-use-id><status>completed</status></task-notification>"
            });
            let other = json!({"type": "user"});
            for (name, timeout_ms, transcript, status, followed) in [
                ("persistent", None, Some(&end), Completed, false),
                ("bounded", Some(300_000), Some(&end), Completed, false),
                ("followed", None, Some(&other), Stopped, true),
                ("timed out", Some(1), Some(&other), Stopped, false),
                ("no transcript", None, None, Stopped, false),
            ] {
                let mut native = NativeBootstrap::new(scope, "claude").await;
                let tracking = native.take_tracking().await;
                if let Some(entry) = transcript {
                    std::fs::write(&native.transcript, format!("{entry}\n")).unwrap();
                } else {
                    std::fs::remove_file(&native.transcript).unwrap();
                }
                let persistent = timeout_ms.is_none();
                let frame = |update| {
                    json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": native.session_id, "update": update}
                    })
                };
                native.peer.send(frame(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "call-a", "title": "Monitor",
                    "rawInput": {"command": "tail -f log", "persistent": persistent}
                }))).await;
                native.tool(scope, "call-a", "Monitor", json!({
                    "taskId": "task-a", "timeoutMs": timeout_ms.unwrap_or(300_000),
                    "persistent": persistent
                })).await;
                let store = &scope.state.acp_event_store;
                let id = native.managed.id.clone();
                if status == Stopped {
                    if followed {
                        assert!(tracking.tasks.contains("task-a"), "{name}: followed");
                        assert!(!tracking.tasks.has_non_monitor(), "{name}: reset is allowed");
                        let launches = store.unresolved_background_task_launches(&id).unwrap();
                        assert!(launches.iter().any(|launch| {
                            launch.task_id == "task-a"
                                && launch.monitor.is_some()
                                && launch.witness.is_some()
                        }), "{name}: recoverable original allocation");
                    } else {
                        tokio::time::timeout(Duration::from_secs(10), async {
                            while tracking.tasks.contains("task-a") {
                                tokio::task::yield_now().await;
                            }
                        }).await.expect("following was given up");
                    }
                    assert_eq!(store.awaits_background_wake(&id, 0), Some(true), "{name}: before the stop");
                    native.peer.send(frame(json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": "call-stop",
                        "_meta": {"claudeCode": {"toolName": "TaskStop", "toolResponse": {
                            "message": "Successfully stopped task: task-a", "task_id": "task-a"
                        }}}
                    }))).await;
                }
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let event = native.managed.recv().await.expect("monitor stream open");
                        if let Event::BackgroundTaskFinished { task_id, status: actual, .. } = event {
                            if task_id == "task-a" {
                                assert_eq!(actual, Some(status), "{name}: known end");
                                break;
                            }
                        }
                    }
                }).await.expect("monitor task end");
                assert_eq!(store.awaits_background_wake(&id, 0), Some(false), "{name}: released");
                assert!(store.unresolved_background_task_launches(&id).unwrap().is_empty());
                let ends: Vec<_> = store.replay_from(&id, 0).unwrap().into_iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::BackgroundTaskFinished { task_id, status, .. } if task_id == "task-a" => Some(*status),
                        _ => None,
                    })
                    .collect();
                assert_eq!(ends, [Some(status)], "{name}: one known end");
            }
        })
    })
    .await;
}
