//! Live control loss and resume-idle behavior across real managed attachments.

use super::{assert_healthy, assert_native_stop, bounded, stopped};
use crate::acp::acp_client::CancelClaim;
use crate::acp::state::{AcpConnectionCause, AcpConnectionSource, Event};
use crate::server::managed::{with_managed, ManagedClient, ManagedScope, NativePeer};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::mpsc;

async fn start(
    scope: &mut ManagedScope,
) -> (ManagedClient, NativePeer, mpsc::UnboundedReceiver<Value>) {
    let (seen, prompts) = mpsc::unbounded_channel();
    let directory = scope.tempdir();
    let (config, native) =
        scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
            let id = request.get("id")?;
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":1, "agentCapabilities":{}}),
                "session/new" => json!({"sessionId":"control-session"}),
                "session/prompt" => {
                    seen.send(request.clone()).unwrap();
                    return None;
                }
                method => panic!("unexpected native method {method}"),
            };
            Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
        });
    let client = bounded(scope.spawn(config, "control-loss")).await.unwrap();
    bounded(client.ready()).await;
    (client, native, prompts)
}

#[tokio::test]
#[serial_test::serial]
async fn control_connection_loss_reattaches_the_live_runner_mid_command() {
    with_managed(|scope| {
        Box::pin(async move {
            let name = std::thread::current().name().unwrap().to_owned();
            let inspection = scope.inspect_next_runner(&name);
            let (mut client, native, mut prompts) = start(scope).await;
            let owner = client.connected_runner().unwrap();
            let store = client.app_state().acp_event_store.clone();
            let before = store.highest_seq(&client.id).unwrap();
            bounded(client.send_prompt("held prompt", &[]))
                .await
                .unwrap();
            let request = bounded(prompts.recv()).await.unwrap();
            let closed = bounded(inspection.query("close-control")).await;
            assert!(closed["closed_attachment"].is_u64());
            bounded(async {
                loop {
                    let event = client.next_event().await.expect("original observer");
                    match event {
                        Event::AcpConnectionUnavailable {
                            source: AcpConnectionSource::Control,
                            cause: AcpConnectionCause::IncomingEnded,
                            native_subject: Some(subject),
                            ..
                        } => {
                            assert_eq!(subject.owner, Some(owner));
                            break;
                        }
                        Event::Stopped { .. } => panic!("control EOF settled the native prompt"),
                        event => assert_healthy(&event),
                    }
                }
            })
            .await;
            bounded(client.refresh_after_control_loss()).await;
            assert_eq!(client.connected_runner(), Some(owner));
            bounded(native.send(
                json!({"jsonrpc":"2.0", "id":request["id"], "result":{"stopReason":"end_turn"}}),
            ))
            .await;
            stopped(&mut client, "prompt_complete").await;
            assert_native_stop(&client, before, &request, "prompt_complete");
            assert_eq!(
                native.requests(),
                ["initialize", "session/new", "session/prompt"]
            );
            let record = crate::process::worker_registry::load(&client.id)
                .unwrap()
                .unwrap();
            assert_eq!(
                crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record),
                owner
            );
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

async fn adopt(scope: &mut ManagedScope, grace: &str) -> (ManagedClient, NativePeer, Value, u64) {
    scope.save_environment(&[
        "AOE_RESUME_IDLE_GRACE_MS",
        "AOE_RESUME_IDLE_CHECK_INTERVAL_MS",
    ]);
    std::env::set_var("AOE_RESUME_IDLE_GRACE_MS", grace);
    std::env::set_var("AOE_RESUME_IDLE_CHECK_INTERVAL_MS", "50");
    let (original, native, mut prompts) = start(scope).await;
    let before = original
        .app_state()
        .acp_event_store
        .highest_seq(&original.id)
        .unwrap();
    bounded(original.send_prompt("original before adoption", &[]))
        .await
        .unwrap();
    let request = bounded(prompts.recv()).await.unwrap();
    let client = bounded(scope.adopt(original, true)).await;
    bounded(client.ready()).await;
    (client, native, request, before)
}

#[tokio::test]
#[serial_test::serial]
async fn attach_in_flight_waits_for_the_original_after_idle_grace() {
    with_managed(|scope| {
        Box::pin(async move {
            let (mut client, native, request, before) = adopt(scope, "200").await;
            let identity = client.turns().current().expect("adopted turn started");
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            while let Ok(event) = tokio::time::timeout_at(deadline, client.next_event()).await {
                let event = event.expect("adopted stream");
                assert_healthy(&event);
                assert!(!matches!(event, Event::Stopped { .. }), "{event:?}");
            }
            bounded(native.send(
                json!({"jsonrpc":"2.0", "id":request["id"], "result":{"stopReason":"end_turn"}}),
            ))
            .await;
            stopped(&mut client, "prompt_complete").await;
            assert_native_stop(&client, before, &request, "prompt_complete");
            assert_eq!(
                native.requests(),
                ["initialize", "session/new", "session/prompt"]
            );
            bounded(async {
                while client.turns().current() == Some(identity) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let (claim, _) = client.turns().claim_stop(identity);
            assert_eq!(claim, CancelClaim::Stale);
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn attach_in_flight_delivers_updates_before_the_original_result() {
    with_managed(|scope| Box::pin(async move {
        let (mut client, native, request, before) = adopt(scope, "800").await;
        bounded(native.send(json!({"jsonrpc":"2.0", "method":"session/update", "params":{
            "sessionId":"control-session", "update":{"sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"adopted chunk"}}
        }}))).await;
        bounded(async {
            loop {
                let event = client.next_event().await.expect("adopted stream");
                assert_healthy(&event);
                match event {
                    Event::AgentMessageChunk { text, .. } if text == "adopted chunk" => break,
                    Event::Stopped { reason, .. } => panic!("stopped before notification: {reason}"),
                    _ => {}
                }
            }
        }).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
        while let Ok(event) = tokio::time::timeout_at(deadline, client.next_event()).await {
            let event = event.expect("adopted stream");
            assert_healthy(&event);
            assert!(!matches!(event, Event::Stopped { .. }), "activity cannot settle the native prompt: {event:?}");
        }
        bounded(native.send(
            json!({"jsonrpc":"2.0", "id":request["id"], "result":{"stopReason":"end_turn"}}),
        )).await;
        stopped(&mut client, "prompt_complete").await;
        assert_native_stop(&client, before, &request, "prompt_complete");
        assert_eq!(native.requests(), ["initialize", "session/new", "session/prompt"]);
        client.shutdown().await.unwrap();
    })).await;
}
