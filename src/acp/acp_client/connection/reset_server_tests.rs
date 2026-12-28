use crate::acp::acp_client::session_identity::RequestPolicy;
use crate::acp::{acp_client::reset::ResetSessionOutcome, state::Event};
use crate::server::managed::with_managed;
use agent_client_protocol::v1::schema::SessionId;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

#[tokio::test]
#[serial_test::serial]
async fn expiry_after_live_fresh_arm_keeps_the_old_native_prompt_route() {
    with_managed(|scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let (prompt_seen, prompt_received) = oneshot::channel();
            let mut prompt_seen = Some(prompt_seen);
            let mut new_seen = false;
            let (config, native) = scope.native_peer(
                directory.path().into(),
                "gemini",
                "gemini",
                move |request| {
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => {
                            serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                        }
                        "session/new" => {
                            assert!(!new_seen, "expired Clear must never send another New");
                            new_seen = true;
                            serde_json::json!({"sessionId":"old-after-unsent-clear"})
                        }
                        "session/prompt" => {
                            assert_eq!(request["params"]["sessionId"], "old-after-unsent-clear");
                            assert_eq!(
                                request["params"]["prompt"][0]["text"],
                                "after unsent Clear"
                            );
                            prompt_seen.take().unwrap().send(()).unwrap();
                            serde_json::json!({"stopReason":"end_turn"})
                        }
                        other => panic!("unexpected Native request: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                },
            );
            let mut client = scope
                .spawn(config, "unsent-clear-old-prompt")
                .await
                .unwrap();
            client.ready().await;
            let actual = client.actual();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let proposal = client.prepare_reset(deadline).await;
            let (entered, armed) = oneshot::channel();
            let (_hold, release) = oneshot::channel();
            *actual
                .test_connection_state()
                .test_fresh_before_issue
                .lock()
                .unwrap() = Some((entered, release));
            let reset = actual.reset_session(
                "/clear",
                proposal,
                deadline,
                deadline + Duration::from_secs(5),
            );
            tokio::pin!(reset);
            tokio::select! {
                entered = armed => entered.expect("reset reaches the post-arm issue gate"),
                result = &mut reset => panic!("reset finished before arming: {result:?}"),
            }
            let outcome = reset.await.unwrap();
            assert!(!matches!(outcome, ResetSessionOutcome::Reset { .. }));
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match client
                        .next_event()
                        .await
                        .expect("original reset event stream")
                    {
                        Event::Stopped { reason, .. } if reason == "session_reset_failed" => break,
                        Event::SessionCleared | Event::AcpConnectionUnavailable { .. } => {
                            panic!("an unsent Clear must keep the original conversation")
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("unsent Clear settles before the next prompt");
            tokio::time::timeout(Duration::from_secs(5), actual.wait_until_usable())
                .await
                .expect("sealed unsent Clear restores the old connection")
                .unwrap();
            actual.send_prompt("after unsent Clear", &[]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), prompt_received)
                .await
                .expect("next prompt reaches the same runner")
                .unwrap();
            assert_eq!(
                native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/new")
                    .count(),
                1
            );
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn reset_write_fence_releases_or_expires_with_an_actual_read_admission() {
    for expire in [false, true] {
        with_managed(|scope| Box::pin(async move {
                let directory = scope.tempdir();
                let received = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
                let observed = Arc::clone(&received);
                let mut new_sessions = 0;
                let (config, native) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                    observed.lock().unwrap().push(request.clone());
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => {
                            let id = if new_sessions == 0 { "s-fence-reset" } else { "s-fence-reset-reset-1" };
                            new_sessions += 1;
                            serde_json::json!({"sessionId":id})
                        }
                        other => panic!("unexpected Native request while testing the read fence: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
                let mut client = scope.spawn(config, "actual-reset-read-admission").await.unwrap();
                client.ready().await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if matches!(client.next_event().await, Some(Event::AcpSessionAssigned {
                            acp_session_id, connection_ready: true, native_subject: Some(_),
                        }) if acp_session_id == "s-fence-reset") { break; }
                    }
                }).await.expect("the initial real assignment precedes the measured reset interval");
                let actual = client.actual();
                let ingress = Arc::clone(&actual.test_control().ingress);
                let old = SessionId::new("s-fence-reset");
                assert_eq!(ingress.current(), Some(old.clone()));
                let original = ingress.capture_request();
                drop(ingress.request(&original, &old, RequestPolicy::ParentOnly).await.unwrap());
                let bound = if expire { Duration::from_millis(100) } else { Duration::from_secs(10) };
                let deadline = tokio::time::Instant::now() + bound;
                let proposal = client.prepare_reset(deadline).await;
                let state = actual.test_connection_state();
                let mut held = Some(state.test_hold_native_duration());
                assert!(!ingress.has_parked());
                let (waiting, entered) = oneshot::channel();
                assert!(state.test_fresh_write_pending.lock().unwrap().replace(waiting).is_none());
                let reset = actual.reset_session("/clear", proposal, deadline, deadline + Duration::from_secs(5));
                tokio::pin!(reset);
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::select! {
                        entered = entered => entered.unwrap(),
                        result = reset.as_mut() => panic!("reset settled before the write fence: {result:?}"),
                    }
                }).await.expect("reset reaches the write fence");
                assert_eq!(ingress.current(), Some(old.clone()));
                assert_eq!(received.lock().unwrap().iter().filter(|request| request["method"] == "session/new").count(), 1);
                let later = state.test_read_callback_duration();
                tokio::pin!(later);
                assert!(futures_util::poll!(later.as_mut()).is_pending());
                if expire {
                    let outcome = reset.as_mut().await.unwrap();
                    match outcome {
                        ResetSessionOutcome::Failed { message } => {
                            assert_eq!(message, "reset deadline expired while callbacks were in flight");
                        }
                        ResetSessionOutcome::Unknown { message } => {
                            assert_eq!(message, "agent did not settle session/new before the reset deadline");
                        }
                        other => panic!("a fenced reset cannot succeed at the caller deadline: {other:?}"),
                    }
                    assert!(held.is_some());
                    drop(later.as_mut().await);
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"s-fence-reset","update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"non-parked progress after expiry"}}
                    }})).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let mut original_expiry = false;
                        let mut original_stopped = false;
                        let mut progress = false;
                        while !original_stopped || !progress {
                            match client.next_event().await {
                                Some(Event::PromptRuntimeError { message, .. }) => {
                                    assert_eq!(
                                        message,
                                        "reset deadline expired while callbacks were in flight"
                                    );
                                    original_expiry = true;
                                }
                                Some(Event::Stopped {reason,..})
                                    if reason == "session_reset_failed" =>
                                {
                                    assert!(original_expiry);
                                    original_stopped = true;
                                }
                                Some(Event::AgentMessageChunk { text, .. })
                                    if text == "non-parked progress after expiry" =>
                                {
                                    progress = true;
                                }
                                Some(Event::AgentStartupError { .. }
                                    | Event::AcpConnectionUnavailable { .. }) =>
                                {
                                    panic!("callback-fence expiry must preserve its original Native");
                                }
                                Some(_) => {}
                                None => panic!("original ingress ended after fence expiry"),
                            }
                        }
                        assert!(original_expiry);
                    }).await.expect("expiry releases original SDK progress while its non-parked admission remains held");
                    assert_eq!(ingress.current(), Some(old.clone()));
                    assert_eq!(received.lock().unwrap().iter().filter(|request| request["method"] == "session/new").count(), 1);
                    drop(held.take());
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                    let proposal = client.prepare_reset(deadline).await;
                    assert!(matches!(actual.reset_session("/clear", proposal, deadline, deadline + Duration::from_secs(5)).await.unwrap(),
                        ResetSessionOutcome::Reset { new_acp_session_id } if new_acp_session_id == "s-fence-reset-reset-1"));
                } else {
                    drop(held.take());
                    let (outcome, later_guard) = futures_util::join!(reset.as_mut(), later.as_mut());
                    assert!(matches!(outcome.unwrap(), ResetSessionOutcome::Reset { new_acp_session_id }
                        if new_acp_session_id == "s-fence-reset-reset-1"));
                    drop(later_guard);
                }
                let fresh = SessionId::new("s-fence-reset-reset-1");
                assert_eq!(ingress.current(), Some(fresh.clone()));
                assert!(ingress.request(&original, &old, RequestPolicy::ParentOnly).await.is_err());
                let current = ingress.capture_request();
                drop(ingress.request(&current, &fresh, RequestPolicy::ParentOnly).await.unwrap());
                let mut interval = Vec::new();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let event = client.next_event().await.expect("the actual reset's event stream remains live");
                        let complete = matches!(&event, Event::Stopped {reason,..} if reason == "session_reset");
                        assert!(!matches!(event, Event::AgentStartupError { .. } | Event::AcpConnectionUnavailable { .. }));
                        interval.push(event);
                        if complete { break; }
                    }
                }).await.expect("actual Fresh completion reaches its durable session_reset boundary");
                let transitions: Vec<_> = interval.iter().filter(|event| matches!(event,
                    Event::SessionCleared | Event::SessionContextReset { .. }
                    | Event::AcpSessionAssigned { connection_ready: true, native_subject: Some(_), .. }
                    | Event::Stopped { .. })).collect();
                assert!(matches!(transitions.as_slice(), [Event::SessionCleared,
                    Event::SessionContextReset { .. }, Event::AcpSessionAssigned { acp_session_id, connection_ready: true, .. },
                    Event::Stopped {reason,..}] if acp_session_id == "s-fence-reset-reset-1" && reason == "session_reset"), "{interval:?}");
                let received = received.lock().unwrap();
                let new: Vec<_> = received.iter().filter(|request| request["method"] == "session/new").collect();
                assert_eq!(new.len(), 2);
                assert_ne!(new[0]["id"], new[1]["id"]);
                assert!(received.iter().all(|request| matches!(request["method"].as_str(), Some("initialize" | "session/new"))));
            })).await;
    }
}
