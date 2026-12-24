use crate::acp::event_sender::EventMetadata;
use crate::acp::event_store::{test_support::*, ControlKnowledge, RecordDisposition};
use crate::acp::state::Event;
use std::sync::Arc;
#[tokio::test]
#[serial_test::serial]
async fn native_autonomous_fact_survives_pruning_and_refuses_conflicting_replay() {
    use crate::acp::event_store::ControlKnowledge::Known;
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(scope, "retained-autonomous-fact", "claude", None).await;
            let id = live.id().to_owned();
            let run = uuid::Uuid::new_v4();
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc"}})).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !matches!(live.client.next_event().await, Some(Event::ThinkingStarted)) {}
            }).await.expect("the genuine original start reaches its publication consumer");
            let store = Arc::clone(&live.state.acp_event_store);
            let start = store.replay_from(&id, 0).unwrap().into_iter().find(|stored|
                stored.metadata.native_autonomous.as_ref().is_some_and(|autonomous|
                    autonomous.identity.run_id == run)).expect("actual committed original start");
            assert!(start.metadata.operation.is_none() && start.metadata.native_prompt_id.is_none());
            let frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
                id.clone(), start.seq, Arc::clone(&start.event), &start.metadata, None, None, None);
            let public = serde_json::to_value(&frame).unwrap();
            assert!(public.get("native_autonomous").is_none());
            assert!(public.get("native_origin").is_none());
            assert!(!serde_json::to_string(&public).unwrap().contains(&run.to_string()));
            assert!(frame.native_subject.is_none());
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":live.sid,"update":{"sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":"past the original start"}}}})).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !matches!(live.client.next_event().await,
                    Some(Event::AgentMessageChunk { text, .. }) if text == "past the original start") {}
            }).await.expect("real Native progress provides the retention cutoff");
            {
                store.test_prune(&id,1);
            }
            assert!(!store.replay_from(&id, 0).unwrap().iter().any(|stored| stored.seq == start.seq));
            store.control_cache().forget(&id);
            assert_eq!(store.holds_live_work(&id).unwrap(), Known(true),
                "cold control hydration must retain the actual admitted original");
            let page = store.replay_page(&id, 0, None).unwrap();
            let mut projected = crate::acp::state::AcpState::new(
                crate::acp::state::AcpSessionId(id.clone()),
                crate::acp::state::AgentName("claude".into()), None);
            page.autonomous.as_ref().expect("same-snapshot retained fact").restore_state(&mut projected);
            assert!(projected.native_autonomous_active && !projected.turn_active);
            let frontier = store.highest_seq(&id).unwrap();
            assert_eq!(page.highest_seq, frontier);
            assert_eq!(store.record(&id, frontier + 1, &start.event, &start.metadata).unwrap(),
                RecordDisposition::Existing { seq: start.seq });
            assert_eq!(store.highest_seq(&id).unwrap(), frontier);
            let mut conflicting = start.metadata.clone();
            let autonomous = Arc::make_mut(conflicting.native_autonomous.as_mut().unwrap());
            Arc::make_mut(&mut autonomous.identity).run_id = uuid::Uuid::new_v4();
            assert!(store.record(&id, frontier + 1, &start.event, &conflicting).is_err());
            assert_eq!(store.highest_seq(&id).unwrap(), frontier);
            assert_eq!(store.holds_live_work(&id).unwrap(), Known(true));
            let retained: String = store.test_conn().query_row(
                "SELECT autonomous_commit_json FROM acp_establishment_commit WHERE session_id=?1",
                [&id], |row| row.get(0)).unwrap();
            store.test_conn().execute(
                "UPDATE acp_establishment_commit SET autonomous_commit_json='{' WHERE session_id=?1",
                [&id]).unwrap();
            let refused = (
                store.highest_seq(&id).is_err(),
                store.replay_page(&id, 0, None).is_err(),
                store.all_session_seqs().is_err(),
                store.holds_live_work(&id).is_err(),
            );
            store.test_conn().execute(
                "UPDATE acp_establishment_commit SET autonomous_commit_json=?1 WHERE session_id=?2",
                rusqlite::params![retained, id]).unwrap();
            assert_eq!(refused, (true, true, true, true),
                "malformed retained metadata cannot certify an empty or low-water view");
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/end",
                "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc","stopReason":"end_turn"}})).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !matches!(live.client.next_event().await,
                    Some(Event::Stopped { reason, .. }) if reason == "agent_idle") {}
            }).await.expect("only the actual matching terminal closes the retained original");
            let terminal = store.replay_from(&id, 0).unwrap().into_iter().find(|stored|
                stored.metadata.native_autonomous.as_ref().is_some_and(|autonomous|
                    autonomous.phase == crate::acp::control_protocol::NativeAutonomousPhase::Ended))
                .expect("real original terminal");
            let completed = store.replay_page(&id, 0, None).unwrap();
            assert_eq!(completed.autonomous.as_ref().unwrap().activity(), Known(false));
            let unrelated_main = store.holds_live_work(&id).unwrap();
            assert_eq!(unrelated_main, crate::acp::event_store::ControlKnowledge::Indeterminate,
                "an autonomous terminal cannot manufacture main-idle knowledge after retention");
            let frontier = store.highest_seq(&id).unwrap();
            assert_eq!(store.record(&id, frontier + 1, &terminal.event, &terminal.metadata).unwrap(),
                RecordDisposition::Existing { seq: terminal.seq });
            assert_eq!(store.record(&id, frontier + 1, &start.event, &start.metadata).unwrap(),
                RecordDisposition::Existing { seq: start.seq });
            assert_eq!(store.highest_seq(&id).unwrap(), frontier);
            store.control_cache().forget(&id);
            let completed = store.replay_page(&id, 0, None).unwrap();
            assert_eq!(completed.autonomous.as_ref().unwrap().activity(), Known(false),
                "neither a retained start nor a duplicate terminal may reopen completed work");
            assert_eq!(store.holds_live_work(&id).unwrap(), unrelated_main,
                "duplicate autonomous phases must preserve independently unknown main knowledge");
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn native_autonomous_terminal_keeps_an_independent_written_main_turn_open() {
    use crate::acp::event_store::ControlKnowledge::Known;
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(scope, "independent-native-turns", "claude", None).await;
            let id = live.id().to_owned();
            let run = uuid::Uuid::new_v4();
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc"}})).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !matches!(live.client.next_event().await, Some(Event::ThinkingStarted)) {}
            }).await.expect("the actual original's autonomous admission is committed");
            let main_request = live.start_prompt("an independently written main input").await;
            let store = Arc::clone(&live.state.acp_event_store);
            let fold = || {
                let mut state = crate::acp::state::AcpState::new(
                    crate::acp::state::AcpSessionId(id.clone()),
                    crate::acp::state::AgentName("claude".into()), None);
                for stored in store.replay_from(&id, 0).unwrap() {
                    state.apply_scoped_event(stored.seq, &stored.event, &stored.metadata).unwrap();
                }
                state
            };
            let both = fold();
            assert!(both.turn_active && both.native_autonomous_active,
                "the actual Native request and autonomous run have independent live holds");
            assert!(store.replay_from(&id, 0).unwrap().iter().any(|stored|
                matches!(stored.event.as_ref(), Event::ThinkingStarted) && stored.metadata.operation.is_some()));
            let mut historical = both.clone();
            historical.apply_scoped_event(historical.last_seq + 1,
                &Event::SessionCleared, &EventMetadata::history()).unwrap();
            assert!(historical.turn_active && historical.native_autonomous_active,
                "raw historical clear cannot retire either authenticated current owner");
            live.native.send(serde_json::json!({"jsonrpc":"2.0","method":"_omp/autonomous_turn/end",
                "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc","stopReason":"end_turn"}})).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !matches!(live.client.next_event().await,
                    Some(Event::Stopped { reason, .. }) if reason == "agent_idle") {}
            }).await.expect("the actual autonomous terminal is independently consumed");
            let ended = fold();
            assert!(ended.turn_active && !ended.native_autonomous_active,
                "the autonomous terminal cannot complete the genuinely written main request");
            assert_eq!(store.holds_live_work(&id).unwrap(), Known(true));
            let terminal = store.replay_from(&id, 0).unwrap().into_iter().find(|stored|
                stored.metadata.native_autonomous.as_ref().is_some_and(|autonomous|
                    autonomous.phase == crate::acp::control_protocol::NativeAutonomousPhase::Ended))
                .expect("actual private original terminal");
            assert!(terminal.metadata.operation.is_none() && terminal.metadata.native_prompt_id.is_none());
            let mut unmatched = crate::acp::operation_effect::OperationEffects::default();
            assert_eq!(unmatched.apply(crate::acp::operation_effect::ControlKind::Stopped("agent_idle"),
                &terminal.metadata), crate::acp::operation_effect::ControlEffect::Indeterminate);
            assert!(!unmatched.autonomous_open(), "a terminal alone is never positive admission");
            live.finish_prompt(&main_request, None).await;
            let settled = fold();
            assert!(!settled.turn_active && !settled.native_autonomous_active);
            assert_eq!(store.holds_live_work(&id).unwrap(), Known(false));
            let methods = live.native.requests();
            assert_eq!(methods.iter().filter(|method| method.as_str() == "session/new").count(), 1);
            assert_eq!(methods.iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
            assert!(!methods.iter().any(|method| method == "session/load" || method == "session/cancel"));
        })).await;
}

#[tokio::test]
async fn fixture_event_store_survives_app_state_drop() {
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let store = std::sync::Arc::clone(&state.acp_event_store);
    store
        .record(
            "retained",
            1,
            &agent_chunk("retained needle"),
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    drop(state);
    store
        .record(
            "retained",
            2,
            &Event::ThinkingEnded,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let (page, _) = store
        .retained_page("retained", 0, None, 8, None)
        .unwrap()
        .unwrap();
    assert_eq!(seqs(&page.events), [1, 2]);
    assert_eq!((page.highest_seq, page.lowest_seq), (2, Some(1)));
    let hits = store.search_content("needle", 1);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "retained");
}

#[tokio::test]
async fn retained_snapshot_reads_do_not_block_publication_or_other_readers() {
    use crate::acp::supervisor::{BroadcastSink, ChannelSink};
    use axum::{body::Body, http::Request, routing::get, Router};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use tower::ServiceExt;

    for stage in [RetainedReadStage::Snapshot, RetainedReadStage::BeforeDecode] {
        let instance = crate::session::Instance::new("concurrent retained snapshot", "/tmp");
        let id = instance.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![instance]);
        let store = Arc::clone(&state.acp_event_store);
        store
            .record(
                &id,
                1,
                &user_prompt("original snapshot"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let (_, initial_identity) = store.retained_page(&id, 0, None, 8, None).unwrap().unwrap();
        let (entered, release) = gate_retained_read(&store, &id, stage);
        let reader_store = Arc::clone(&store);
        let reader_id = id.clone();
        let reader = std::thread::spawn(move || {
            reader_store.retained_page(&reader_id, 0, None, 8, Some(&initial_identity))
        });
        let deadline = Duration::from_secs(5);
        entered
            .recv_timeout(deadline)
            .expect("retained reader must reach its gate");

        let (tx, mut broadcasts) = tokio::sync::broadcast::channel(4);
        let sink = ChannelSink::new(tx, Arc::clone(&store));
        let (done, completed) = mpsc::channel();
        let writer_id = id.clone();
        let writer = std::thread::spawn(move || {
            let persisted = sink.publish_persisted(
                "unrelated",
                1,
                &crate::acp::event_sender::AcpEventData::from_history(Event::ThinkingStarted),
            ) && sink.publish_persisted(
                &writer_id,
                2,
                &crate::acp::event_sender::AcpEventData::from_history(Event::ThinkingEnded),
            );
            done.send(persisted).unwrap();
        });
        let publication = completed.recv_timeout(deadline);
        let second = (stage == RetainedReadStage::BeforeDecode).then(|| {
            let store = Arc::clone(&store);
            let id = id.clone();
            let (done, completed) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                let page = store.retained_page(&id, 0, None, 8, None);
                done.send(()).unwrap();
                page
            });
            let completion = completed.recv_timeout(deadline);
            (reader, completion)
        });
        release.send(()).unwrap();
        let (page, identity) = reader.join().unwrap().unwrap().unwrap();
        writer.join().unwrap();
        assert!(publication.expect("publication must finish before the reader is released"));
        assert_eq!(broadcasts.try_recv().unwrap().session_id, "unrelated");
        let published = broadcasts.try_recv().unwrap();
        assert_eq!(
            (published.session_id.as_str(), published.seq),
            (id.as_str(), 2)
        );
        assert!(matches!(published.event.as_ref(), Event::ThinkingEnded));
        assert_eq!(seqs(&store.replay_from("unrelated", 0).unwrap()), [1]);
        assert_eq!(seqs(&page.events), [1]);
        assert!(matches!(
            page.events[0].event.as_ref(),
            Event::UserPromptSent { .. }
        ));
        assert_eq!(
            (page.highest_seq, page.lowest_seq, page.last_scanned_seq),
            (1, Some(1), Some(1))
        );
        assert!(!page.has_more);
        if let Some((reader, completion)) = second {
            let (latest, latest_identity) = reader.join().unwrap().unwrap().unwrap();
            completion.expect("another retained read must finish before decoding resumes");
            assert_eq!(seqs(&latest.events), [1, 2]);
            assert_ne!(latest_identity, identity);
        }
        let app = Router::new()
            .route(
                "/api/sessions/{id}/acp/replay",
                get(crate::server::api::acp_replay),
            )
            .with_state(state);
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/sessions/{id}/acp/replay?view=retained&history_identity={identity}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn an_agent_initiated_turn_without_a_stop_is_open_work() {
    use crate::server::managed::with_managed;
    for (work, closed, open) in [
        ("none", false, false),
        ("tool", false, true),
        ("thought", false, true),
        ("tool", true, false),
        ("unadmitted", false, false),
    ] {
        with_managed(|scope| Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope, "agent-initiated-work", "claude", None,
                ).await;
                let id = live.id().to_owned();
                let store = live.state.acp_event_store.clone();
                let prompt = live.start_prompt("go").await;
                live.finish_prompt(&prompt, None).await;
                let run = matches!(work, "tool" | "thought").then(uuid::Uuid::new_v4);
                if let Some(run) = run {
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"_omp/autonomous_turn/start",
                        "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc"}
                    })).await;
                }
                if work == "tool" {
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update","params":{"sessionId":live.sid,
                            "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"woken"}}}
                    })).await;
                }
                let update = match work {
                    "tool" => Some(serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"t",
                        "title":"Bash","kind":"execute","status":"in_progress","rawInput":{}})),
                    "thought" => Some(serde_json::json!({"sessionUpdate":"agent_thought_chunk",
                        "content":{"type":"text","text":"hmm"}})),
                    "unadmitted" => Some(serde_json::json!({"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"unadmitted operation"}})),
                    _ => None,
                };
                if let Some(update) = update {
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update","params":{"sessionId":live.sid,"update":update}
                    })).await;
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        loop {
                            let event = live.client.next_event().await.expect("actual original publication");
                            if match event {
                                Event::ToolCallStarted { tool_call } => work == "tool" && tool_call.id == "t",
                                Event::AgentThoughtChunk { text, .. } => work == "thought" && text == "hmm",
                                Event::AgentMessageChunk { text, .. } => work == "unadmitted" && text == "unadmitted operation",
                                _ => false,
                            } { break; }
                        }
                    }).await.expect("the actual body closes the observation interval");
                }
                if closed {
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"_omp/autonomous_turn/end",
                        "params":{"version":1,"sessionId":live.sid,"runId":run.unwrap(),"source":"irc","stopReason":"end_turn"}
                    })).await;
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while !matches!(live.client.next_event().await.expect("own terminal"),
                            Event::Stopped { reason, .. } if reason == "agent_idle") {}
                    }).await.unwrap();
                }
                assert_eq!(store.has_in_flight_main_turn(&id).unwrap(), ControlKnowledge::Known(false), "{work}, closed={closed}");
                assert_eq!(store.holds_live_work(&id).unwrap(), ControlKnowledge::Known(open), "{work}, closed={closed}");
                if let Some(run) = run.filter(|_| !closed) {
                    live.native.send(serde_json::json!({
                        "jsonrpc":"2.0","method":"_omp/autonomous_turn/end",
                        "params":{"version":1,"sessionId":live.sid,"runId":run,"source":"irc","stopReason":"end_turn"}
                    })).await;
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while !matches!(live.client.next_event().await.expect("cleanup own terminal"),
                            Event::Stopped { reason, .. } if reason == "agent_idle") {}
                    }).await.unwrap();
                }
            })).await;
    }
    let (_tmp, store) = open_store(1000);
    record_projection(
        &store,
        "unmatched-operation",
        1,
        [
            user_prompt("go"),
            stopped("prompt_complete"),
            agent_chunk("unadmitted operation"),
        ],
    );
    assert_eq!(
        store
            .has_in_flight_main_turn("unmatched-operation")
            .unwrap(),
        ControlKnowledge::Known(false)
    );
    assert_eq!(
        store.holds_live_work("unmatched-operation").unwrap(),
        ControlKnowledge::Known(false)
    );
}
