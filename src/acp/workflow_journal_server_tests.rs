use crate::acp::event_sender::AcpEventData;
use crate::acp::state::{BackgroundAgentStatus, Event};
use crate::server::managed::with_managed;
use crate::server::task_transcript_server_tests::resource_test_support::{
    self as fixture, JournalPath, WorkflowFixture, RESULT_A1, STARTED_A1, STARTED_A2,
};

fn child_events(data: &[AcpEventData]) -> Vec<&AcpEventData> {
    data.iter()
        .filter(|d| {
            matches!(
                d.event.as_ref(),
                Event::BackgroundAgentLaunched { .. }
                    | Event::BackgroundAgentProgress { .. }
                    | Event::BackgroundAgentCompleted { .. }
            )
        })
        .collect()
}

#[tokio::test]
#[serial_test::serial]
async fn journal_entries_launch_and_complete_agents() {
    with_managed(|scope| Box::pin(async move {
            let mut f = WorkflowFixture::new(scope, "", &[], &[], JournalPath::Inside).await;
            f.append_journal(&format!("{{\"type\":\"launched\"}}\n{STARTED_A1}{STARTED_A2}{RESULT_A1}{RESULT_A1}{}{}",
                "{\"type\":\"started\",\"agentId\":\"../escape\",\"label\":\"x\",\"phase\":\"Draft\"}\n",
                "{\"type\":\"progress\",\"agentId\":\"a1\"}\n"));
            let task = f.start().await;
            let data = f.finish(task).await;
            let events = child_events(&data);
            assert_eq!(events.len(), 4);
            let mut allocations = std::collections::HashMap::new();
            for (d, id, description, phase) in [
                (events[0], "a1", "draft:one", "Draft"),
                (events[1], "a2", "verify:one", "Verify"),
            ] {
                assert!(matches!(d.event.as_ref(), Event::BackgroundAgentLaunched {
                    agent_id, tool_call_id, description: actual, output_file, workflow: Some(run), ..
                } if agent_id == id && tool_call_id == "toolu_1" && actual == description
                    && output_file.ends_with(&format!("agent-{id}.jsonl"))
                    && run.run_id == "wf_1" && run.name == "drafts" && run.phase == phase));
                let witness = d.metadata.resource_witness.as_ref().expect("actual child allocation");
                assert_eq!(d.metadata.resource_ref, Some(witness.allocation));
                allocations.insert(id, witness.allocation);
            }
            assert!(matches!(events[2].event.as_ref(), Event::BackgroundAgentCompleted {
                agent_id, status: BackgroundAgentStatus::Completed, result: Some(result), ..
            } if agent_id == "a1" && result == "drafted"));
            assert!(matches!(events[3].event.as_ref(), Event::BackgroundAgentCompleted {
                agent_id, status: BackgroundAgentStatus::Detached, result: None, ..
            } if agent_id == "a2"));
            assert_eq!(events[2].metadata.resource_ref, Some(allocations["a1"]));
            assert_eq!(events[3].metadata.resource_ref, Some(allocations["a2"]));
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_resumed_read_skips_what_the_log_already_has() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = WorkflowFixture::new(
                scope,
                &format!("{STARTED_A1}{STARTED_A2}{RESULT_A1}"),
                &["a1", "a2"],
                &["a1"],
                JournalPath::Inside,
            )
            .await;
            let a1 = f.known.resources["a1"].allocation;
            let a2 = f.known.resources["a2"].allocation;
            assert_ne!(a1, a2);
            let task = f.start().await;
            let data = f.finish(task).await;
            let events = child_events(&data);
            assert_eq!(
                events.len(),
                1,
                "no replayed launch or repeated completed result"
            );
            assert!(
                matches!(events[0].event.as_ref(), Event::BackgroundAgentCompleted {
                agent_id, status: BackgroundAgentStatus::Detached, result: None, ..
            } if agent_id == "a2")
            );
            assert_eq!(events[0].metadata.resource_ref, Some(a2));
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_result_written_as_the_run_ends_is_not_lost() {
    with_managed(|scope| Box::pin(async move {
            let mut f = WorkflowFixture::new(scope, "", &[], &[], JournalPath::Inside).await;
            f.append_journal(STARTED_A1);
            let task = f.start().await;
            let launched = fixture::next(&mut f.rx).await;
            assert!(matches!(launched.event.as_ref(), Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "a1"));
            let allocation = launched.metadata.resource_ref.expect("actual child allocation");
            f.append_journal(RESULT_A1);
            let data = f.finish(task).await;
            let events = child_events(&data);
            assert_eq!(events.len(), 1);
            assert!(matches!(events[0].event.as_ref(), Event::BackgroundAgentCompleted {
                agent_id, status: BackgroundAgentStatus::Completed, result: Some(result), ..
            } if agent_id == "a1" && result == "drafted"));
            assert_eq!(events[0].metadata.resource_ref, Some(allocation));
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_dead_connection_is_not_kept_open_by_workflow_agents() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut f = WorkflowFixture::new(scope, "", &[], &[], JournalPath::Inside).await;
            f.append_journal(STARTED_A1);
            let task = f.start().await;
            let launched = fixture::next(&mut f.rx).await;
            assert!(matches!(
                launched.event.as_ref(),
                Event::BackgroundAgentLaunched { .. }
            ));
            f.tx = None;
            assert!(fixture::closed(&mut f.rx).await.is_empty());
            fixture::join(task).await;
            f.released().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_run_without_its_journal_settles_recorded_agents() {
    with_managed(|scope| {
        Box::pin(async move {
            for reject in [false, true] {
                let mut f = WorkflowFixture::new(
                    scope,
                    &format!("{STARTED_A1}{STARTED_A2}{RESULT_A1}"),
                    &["a1", "a2"],
                    &["a1"],
                    JournalPath::Inside,
                )
                .await;
                let allocation = f.known.resources["a2"].allocation;
                std::fs::remove_dir_all(&f.dir).unwrap();
                if reject {
                    let outside = scope.tempdir();
                    std::fs::write(outside.path().join("journal.jsonl"), STARTED_A1).unwrap();
                    // Same originally admitted selector; only its filesystem target changes.
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(outside.path(), &f.dir).unwrap();
                    #[cfg(not(unix))]
                    panic!("managed native resource fixture requires Unix symlink support");
                }
                let task = f.start().await;
                let data = f.finish(task).await;
                let events = child_events(&data);
                assert_eq!(events.len(), 1);
                assert!(
                    matches!(events[0].event.as_ref(), Event::BackgroundAgentCompleted {
                    agent_id, status: BackgroundAgentStatus::Detached, result: None, ..
                } if agent_id == "a2")
                );
                assert_eq!(events[0].metadata.resource_ref, Some(allocation));
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_directory_outside_the_claude_home_is_not_followed() {
    with_managed(|scope| {
        Box::pin(async move {
            for path in [
                JournalPath::Outside,
                JournalPath::Escaping,
                JournalPath::Empty,
                JournalPath::Home,
            ] {
                // The rejected path is the actual RPC's original transcriptDir, not a modified selector.
                let mut f = WorkflowFixture::new(scope, STARTED_A1, &[], &[], path).await;
                let task = f.start().await;
                let data = f.finish(task).await;
                assert!(
                    child_events(&data).is_empty(),
                    "rejected directory must not launch/read an agent"
                );
                assert!(
                    f.known.resources.is_empty(),
                    "bootstrap did not manufacture child custody"
                );
            }
        })
    })
    .await;
}
