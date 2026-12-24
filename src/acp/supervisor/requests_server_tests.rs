use crate::acp::acp_client::AcpError;
use crate::acp::state::Event;
use crate::acp::supervisor::{launch, SupervisorError};
use crate::server::managed;
use std::time::Duration;
#[cfg(unix)]
#[tokio::test]
async fn reset_session_context_resets_then_reasserts_mode_without_clearing_on_failure() {
    managed::with_managed(|scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let (prompt_seen, prompt_received) = tokio::sync::oneshot::channel();
            let mut prompt_seen = Some(prompt_seen);
            let mut generation = 0;
            let (config, native) =
                scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({
                            "protocolVersion":1,"agentCapabilities":{}
                        }),
                        "session/new" => {
                            generation += 1;
                            serde_json::json!({
                                "sessionId":format!("reset-native-{generation}"),
                                "modes":{
                                    "currentModeId":"code",
                                    "availableModes":[
                                        {"id":"code","name":"Code"},
                                        {"id":"plan","name":"Plan"}
                                    ]
                                }
                            })
                        }
                        "session/set_mode" => {
                            assert_eq!(request["params"]["modeId"], "plan");
                            serde_json::json!({})
                        }
                        "session/prompt" => {
                            prompt_seen.take().unwrap().send(()).unwrap();
                            return None;
                        }
                        "session/cancel" => return None,
                        other => panic!("unexpected reset operation: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                });
            let client = scope.spawn(config, "reset-mode").await.unwrap();
            client.ready().await;
            let state = client.app_state();
            let supervisor = &state.acp_supervisor;
            let (prepared, preparation) = tokio::sync::oneshot::channel();
            let (validate, validation) = tokio::sync::oneshot::channel();
            assert!(launch::LIVE_FRESH_VALIDATION_GATE
                .lock()
                .unwrap()
                .replace(launch::LiveFreshValidationGate {
                    session_id: client.id.clone(),
                    prepared,
                    validate: validation,
                })
                .is_none());
            let reset = supervisor.reset_session_context(&client.id, "/new", None, false);
            tokio::pin!(reset);
            tokio::select! {
                result = reset.as_mut() => panic!("reset settled before validation: {result:?}"),
                signal = preparation => signal.unwrap(),
            }
            let workers = supervisor.workers.lock().await;
            validate.send(()).unwrap();
            assert!(futures_util::poll!(reset.as_mut()).is_pending());
            drop(workers);
            reset
                .await
                .expect("genuine reset after worker-table contention");
            assert_eq!(
                native.requests(),
                ["initialize", "session/new", "session/new"],
                "the clear alias issues New, never Prompt"
            );
            supervisor
                .reset_session_context(&client.id, "/new", Some("plan"), false)
                .await
                .expect("genuine reset with mode");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !native
                    .requests()
                    .iter()
                    .any(|method| method == "session/set_mode")
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("explicit persisted mode reaches the actual Native after New");
            assert_eq!(
                native.requests(),
                [
                    "initialize",
                    "session/new",
                    "session/new",
                    "session/new",
                    "session/set_mode"
                ]
            );
            client
                .send_prompt("keep this turn pending", &[])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), prompt_received)
                .await
                .unwrap()
                .unwrap();
            let before = state.acp_event_store.highest_seq(&client.id).unwrap();
            let error = supervisor
                .reset_session_context(&client.id, "/new", None, false)
                .await
                .expect_err("busy reset must be rejected");
            assert!(
                matches!(
                    &error,
                    SupervisorError::Acp(AcpError::ResetFailed(message))
                        if message.contains("turn is in flight")
                ),
                "busy classification must remain visible: {error:?}"
            );
            assert!(!state
                .acp_event_store
                .replay_from(&client.id, before)
                .unwrap()
                .iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::SessionCleared)));
            assert_eq!(
                native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/new")
                    .count(),
                3,
                "busy reset cannot issue another New"
            );
            client.shutdown().await.unwrap();
        })
    })
    .await;
}
