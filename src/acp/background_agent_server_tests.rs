use crate::acp::background_agent::{
    read_new_lines, spawn_tailer, ActiveAgents, Snapshot, TailerStart, TranscriptSource,
};
use crate::acp::event_sender::EventSender;
use crate::acp::event_sender::SdkEvent;
use crate::acp::state::{BackgroundAgentStatus, Event};
use crate::server::managed::with_managed;
use crate::server::task_transcript_server_tests::resource_test_support::{
    self as fixture, AgentFixture, JournalPath, WorkflowFixture, RESULT_A1, STARTED_A1,
};
#[cfg(debug_assertions)]
use std::future::Future;
use std::sync::Arc;

#[tokio::test]
#[serial_test::serial]
async fn spawn_tailer_is_a_noop_when_the_agent_id_is_already_active() {
    with_managed(|scope| {
        Box::pin(async move {
            let f = AgentFixture::new(scope).await;
            let active = Arc::<ActiveAgents>::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<SdkEvent>(8);
            let events: EventSender = tx.clone().into();
            spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events.clone(),
                Arc::clone(&active),
                TailerStart::Live,
                Arc::clone(&f.authority),
                None,
            )
            .await;
            let first = active.owner_for_test("dup").expect("first owner allocated");
            spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events.clone(),
                Arc::clone(&active),
                TailerStart::Live,
                Arc::clone(&f.authority),
                None,
            )
            .await;
            let second = active.owner_for_test("dup").expect("owner retained");
            assert!(
                Arc::ptr_eq(&first, &second),
                "same resource must not replace its active reader"
            );
            assert_eq!(
                first.authority.witness().unwrap().allocation,
                f.authority.witness().unwrap().allocation
            );
            active.clear();
            drop(events);
            drop(tx);
            assert!(
                fixture::closed(&mut rx).await.is_empty(),
                "duplicate must not publish progress or completion"
            );
            assert!(active.is_empty());
        })
    })
    .await;
}

#[cfg(debug_assertions)]
fn contend_at_tailer_phases<'a>(
    active: &'a ActiveAgents,
    session_id: &'a str,
) -> impl Future<Output = ()> + 'a {
    use crate::process::worker_registry::{try_registry_lock, RegistryBusy};
    use tokio::sync::oneshot;

    let gates = [
        ("registration", &active.test_registration),
        ("initial read", &active.test_initial_read),
        ("recurring read", &active.test_recurring_read),
    ]
    .map(|(phase, hook)| {
        let (ready, ready_wait) = oneshot::channel();
        let (release, release_wait) = oneshot::channel();
        *hook.lock().unwrap() = Some((ready, release_wait));
        (phase, ready_wait, release)
    });
    async move {
        for (phase, ready, release) in gates {
            ready
                .await
                .unwrap_or_else(|_| panic!("tailer never reached {phase}"));
            // Hold only the registry so the authority can reach its registry try-lock.
            let exclusion = fixture::retry_registry_busy(async || {
                try_registry_lock(session_id)?.ok_or_else(|| RegistryBusy.into())
            })
            .await;
            let (busy, observed_busy) = oneshot::channel();
            *active.test_registry_busy.lock().unwrap() = Some(busy);
            release.send(()).unwrap();
            observed_busy
                .await
                .unwrap_or_else(|_| panic!("{phase} never observed RegistryBusy"));
            if phase == "registration" {
                assert!(
                    active.is_empty(),
                    "busy registration cannot install an owner"
                );
            }
            drop(exclusion);
        }
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
#[serial_test::serial]
async fn tailer_completes_after_registration_and_read_registry_contention() {
    with_managed(|scope| {
        Box::pin(async move {
            use std::time::Duration;

            let f = AgentFixture::new(scope).await;
            let witness = f.authority.witness().unwrap();
            std::fs::write(
                &f.path,
                concat!(
                    r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"finished despite contention"}]}}"#,
                    "\n",
                ),
            )
            .unwrap();
            let active = Arc::<ActiveAgents>::default();
            let contend = contend_at_tailer_phases(&active, witness.session_id.as_str());
            let (tx, mut rx) = tokio::sync::mpsc::channel::<SdkEvent>(8);
            let events: EventSender = tx.into();
            let start = spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events,
                Arc::clone(&active),
                TailerStart::Resumed,
                Arc::clone(&f.authority),
                None,
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(start, contend);
            })
            .await
            .expect("one tailer spawn retries registration and both reads");
            let completion = fixture::next(&mut rx).await;
            assert!(matches!(
                completion.event.as_ref(),
                Event::BackgroundAgentCompleted {
                    agent_id,
                    status: BackgroundAgentStatus::Completed,
                    result: Some(result),
                    ..
                } if agent_id == "dup" && result == "finished despite contention"
            ));
            assert_eq!(completion.metadata.resource_ref, Some(witness.allocation));
            assert!(fixture::closed(&mut rx).await.is_empty());
            assert!(active.is_empty());
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn host_read_new_lines_reads_from_offset_and_buffers_partials() {
    with_managed(|scope| {
        Box::pin(async move {
            let f = AgentFixture::new(scope).await;
            let active = Arc::<ActiveAgents>::default();
            let tracking = fixture::retry_registry_busy(async || {
                active.allocate("dup".into(), Arc::clone(&f.authority), None)
            })
            .await
            .expect("actual resource tracking allocated");
            let path: Arc<str> = f.path.to_str().unwrap().into();
            let line =
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#;
            std::fs::write(&f.path, line).unwrap();
            let mut offset = 0;
            let mut carry = String::new();
            let mut snap = Snapshot::default();
            assert!(
                fixture::retry_registry_busy(async || {
                    read_new_lines(
                        &TranscriptSource::Host,
                        &path,
                        &mut offset,
                        &mut carry,
                        &mut snap,
                        &tracking.owner,
                    )
                    .await
                })
                .await
            );
            assert_eq!(snap.tool_count, 0, "partial line must not fold");
            assert_eq!(offset, line.len() as u64);
            std::fs::write(&f.path, format!("{line}\n{line}\n")).unwrap();
            assert!(
                fixture::retry_registry_busy(async || {
                    read_new_lines(
                        &TranscriptSource::Host,
                        &path,
                        &mut offset,
                        &mut carry,
                        &mut snap,
                        &tracking.owner,
                    )
                    .await
                })
                .await
            );
            assert_eq!(snap.tool_count, 2);
            assert!(carry.is_empty());
            let before = offset;
            assert!(
                !fixture::retry_registry_busy(async || {
                    read_new_lines(
                        &TranscriptSource::Host,
                        &path,
                        &mut offset,
                        &mut carry,
                        &mut snap,
                        &tracking.owner,
                    )
                    .await
                })
                .await
            );
            assert_eq!(offset, before);
            drop(tracking);
            assert!(active.is_empty());
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn progress_tailer_reports_progress_but_never_completes() {
    with_managed(|scope| Box::pin(async move {
            let mut f = WorkflowFixture::new(scope, "", &[], &[], JournalPath::Inside).await;
            std::fs::write(f.dir.join("agent-a1.jsonl"), concat!(
                "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\",\"input\":{\"command\":\"ls\"}}]}}\n",
                "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"is_error\":false}]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
            )).unwrap();
            f.append_journal(STARTED_A1);
            #[cfg(debug_assertions)]
            let task = {
                use crate::process::worker_registry::{try_registry_lock, RegistryBusy};
                use tokio::sync::oneshot;

                let witness = f.authority.witness().unwrap();
                let session_id = witness.session_id.as_str();
                let contend = contend_at_tailer_phases(&f.agents, session_id);
                let (ready, ready_wait) = oneshot::channel();
                let (release, release_wait) = oneshot::channel();
                *f.agents.test_journal_chunk.lock().unwrap() = Some((ready, release_wait));
                let (task, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    tokio::join!(f.start(), async {
                        contend.await;
                        ready_wait.await.expect("journal handled its launch chunk");
                        let exclusion = fixture::retry_registry_busy(async || {
                            try_registry_lock(session_id)?.ok_or_else(|| RegistryBusy.into())
                        })
                        .await;
                        let (busy, observed_busy) = oneshot::channel();
                        *f.agents.test_journal_registry_busy.lock().unwrap() = Some(busy);
                        release.send(()).unwrap();
                        observed_busy.await.expect("journal next chunk observed RegistryBusy");
                        drop(exclusion);
                    })
                })
                .await
                .expect("workflow registration, progress reads and journal chunk retry contention");
                task
            };
            #[cfg(not(debug_assertions))]
            let task = f.start().await;
            let launched = fixture::next(&mut f.rx).await;
            assert!(matches!(launched.event.as_ref(), Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "a1"));
            let allocation = launched.metadata.resource_witness.as_ref().expect("real child first-I/O witness").allocation;
            assert_eq!(launched.metadata.resource_ref, Some(allocation));
            let first = fixture::next(&mut f.rx).await;
            assert!(matches!(first.event.as_ref(), Event::BackgroundAgentProgress { tool_count: 1, .. }));
            assert_eq!(first.metadata.resource_ref, Some(allocation));
            fixture::append(&f.dir.join("agent-a1.jsonl"),
                "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"Read\"}]}}\n");
            f.append_journal(RESULT_A1);
            #[cfg(debug_assertions)]
            let settled = {
                use crate::process::worker_registry::{try_registry_lock, RegistryBusy};
                use tokio::sync::oneshot;

                let witness = f.authority.witness().unwrap();
                let agents = Arc::clone(&f.agents);
                let (ready, ready_wait) = oneshot::channel();
                let (release, release_wait) = oneshot::channel();
                *agents.test_final_progress_read.lock().unwrap() = Some((ready, release_wait));
                let (settled, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    tokio::join!(f.finish(task), async {
                        ready_wait.await.expect("journal requested final progress");
                        let exclusion = fixture::retry_registry_busy(async || {
                            try_registry_lock(witness.session_id.as_str())?.ok_or_else(|| RegistryBusy.into())
                        })
                        .await;
                        let (busy, observed_busy) = oneshot::channel();
                        *agents.test_registry_busy.lock().unwrap() = Some(busy);
                        release.send(()).unwrap();
                        observed_busy.await.expect("final progress read observed RegistryBusy");
                        drop(exclusion);
                    })
                })
                .await
                .expect("settlement retries final progress read contention");
                settled
            };
            #[cfg(not(debug_assertions))]
            let settled = f.finish(task).await;
            let mut data = vec![launched, first];
            data.extend(settled);
            let completed: Vec<_> = data.iter().enumerate().filter(|(_, d)|
                matches!(d.event.as_ref(), Event::BackgroundAgentCompleted { .. })).collect();
            assert_eq!(completed.len(), 1, "only journal publishes child completion");
            let (completed_at, completion) = completed[0];
            assert!(matches!(completion.event.as_ref(), Event::BackgroundAgentCompleted {
                agent_id, status: BackgroundAgentStatus::Completed, result: Some(result), ..
            } if agent_id == "a1" && result == "drafted"));
            assert_eq!(completion.metadata.resource_ref, Some(allocation));
            let final_progress = data[..completed_at].iter().rfind(|d|
                matches!(d.event.as_ref(), Event::BackgroundAgentProgress { .. })).unwrap();
            assert!(matches!(final_progress.event.as_ref(), Event::BackgroundAgentProgress { tool_count: 2, .. }));
            assert_eq!(final_progress.metadata.resource_ref, Some(allocation));
            let mut state = crate::acp::AcpState::default();
            for (seq, d) in data.iter().enumerate() {
                state.apply_scoped_event(seq as u64 + 1, d.event.as_ref(), &d.metadata).unwrap();
            }
            let agent = &state.background_agents[0];
            assert_eq!(agent.resource_ref, Some(allocation));
            assert_eq!(agent.status, BackgroundAgentStatus::Completed);
            assert_eq!(agent.tool_count, 2);
            assert_eq!(agent.tools.len(), 2);
            assert_eq!(agent.tools[0].name, "Bash");
            assert_eq!(agent.tools[0].ok, Some(true));
            assert_eq!(agent.tools[1].name, "Read");
            assert_eq!(agent.result.as_deref(), Some("drafted"));
        })).await;
}
