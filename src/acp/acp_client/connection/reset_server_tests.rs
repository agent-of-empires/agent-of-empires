use crate::acp::{acp_client::reset::ResetSessionOutcome, state::Event};
use crate::server::managed::with_managed;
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
