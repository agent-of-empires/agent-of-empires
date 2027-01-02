use crate::acp::control_protocol::ControlBody;
use crate::acp::establishment::{AcpEstablishment, EstablishmentTarget};
use crate::acp::state::Event;
use crate::process::runner::test_support::managed_runner::RunnerInspection;
use crate::server::managed::with_managed;
use serde_json::{json, Value};
use std::future::Future;
use std::time::Duration;
use tokio::sync::oneshot;

async fn control_deadline<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .expect("genuine managed control boundary before deadline")
}

fn control_test_name() -> String {
    std::thread::current()
        .name()
        .expect("managed libtest name")
        .to_owned()
}

fn durable_control_row(id: &str) -> crate::session::Instance {
    crate::session::Storage::open_unwatched("test")
        .unwrap()
        .load_instances_complete()
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .expect("factory-created durable row")
}

fn committed_control_frames(snapshot: &Value) -> Vec<ControlBody> {
    snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["stage"] == "committed")
        .filter_map(|event| event.get("body"))
        .map(|body| serde_json::from_value(body.clone()).unwrap())
        .collect()
}

async fn committed_control_until(
    inspection: &RunnerInspection,
    predicate: impl Fn(&[ControlBody]) -> bool,
) -> (Value, Vec<ControlBody>) {
    control_deadline(async {
        loop {
            let snapshot = inspection.query("producer-snapshot").await;
            let frames = committed_control_frames(&snapshot);
            if predicate(&frames) {
                return (snapshot, frames);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

#[tokio::test]
#[serial_test::serial]
async fn agent_request_during_session_new_does_not_deadlock_the_runner() {
    with_managed(|scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let setup = directory.path().join("setup");
            std::fs::write(&setup, "setup data").unwrap();
            let inspection = scope.inspect_next_runner(&control_test_name());
            let (new_seen, new_received) = oneshot::channel();
            let mut new_seen = Some(new_seen);
            let (config, mut native) =
                scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                    let id = request.get("id")?;
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(json!({"jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":1,"agentCapabilities":{}
                        }})),
                        "session/new" => {
                            new_seen.take().unwrap().send(id.clone()).unwrap();
                            None
                        }
                        other => panic!("unexpected native operation during original New: {other}"),
                    }
                });
            let client = scope.spawn(config, "new-callback").await.unwrap();
            let new_id = control_deadline(new_received).await.unwrap();
            assert_eq!(
                inspection.query("observe-producer").await,
                json!({"observing":true})
            );
            let pending = durable_control_row(&client.id);
            let attempt = match pending.acp_establishment {
                Some(AcpEstablishment::Pending { attempt, .. }) => attempt,
                other => panic!("actual Native New must remain Pending: {other:?}"),
            };
            assert_eq!(attempt.target, EstablishmentTarget::New);
            native
                .send(
                    json!({"jsonrpc":"2.0","id":"setup-read","method":"fs/read_text_file",
            "params":{"sessionId":"callback-native","path":setup}}),
                )
                .await;
            let reply = control_deadline(native.reply()).await;
            assert_eq!(reply["id"], "setup-read");
            assert_eq!(reply["result"]["content"], "setup data", "{reply}");
            assert!(
                reply.get("error").is_none(),
                "original pending New must authorize its own I/O: {reply}"
            );
            assert!(matches!(durable_control_row(&client.id).acp_establishment,
            Some(AcpEstablishment::Pending { attempt: current, .. }) if current == attempt));
            native
                .send(json!({"jsonrpc":"2.0","id":new_id,"result":{"sessionId":"callback-native"}}))
                .await;
            control_deadline(client.ready()).await;
            let (_, frames) = committed_control_until(&inspection, |frames| {
                frames
                    .iter()
                    .any(|frame| matches!(frame, ControlBody::SessionReady { .. }))
            })
            .await;
            let ready = frames
                .iter()
                .find(|frame| matches!(frame, ControlBody::SessionReady { .. }))
                .unwrap();
            let ControlBody::SessionReady {
                acp_session_id,
                receipt,
                original_delivery,
                ..
            } = ready
            else {
                unreachable!()
            };
            assert_eq!(acp_session_id, "callback-native");
            assert_eq!(receipt.attempt.as_ref(), attempt.as_ref());
            assert_eq!(Some(receipt.owner), client.actual().connected_runner());
            assert!(receipt.owner.birth_fingerprint.is_some());
            assert!(*original_delivery);
            assert!(receipt.replay.closed && !receipt.replay.lost);
            let record = control_deadline(async {
                loop {
                    match crate::process::worker_registry::load_strict(&client.id) {
                        Ok(record) => break record.expect("actual original registry record"),
                        Err(error)
                            if error.is::<crate::process::worker_registry::RegistryBusy>() =>
                        {
                            tokio::task::yield_now().await;
                        }
                        Err(error) => panic!("original registry observation failed: {error}"),
                    }
                }
            })
            .await;
            assert_eq!(
                record.stored_acp_session_id.as_deref(),
                Some("callback-native")
            );
            assert_eq!(
                durable_control_row(&client.id).acp_session_id.as_deref(),
                Some("callback-native")
            );
            assert_eq!(native.requests(), ["initialize", "session/new"]);
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn runner_owns_handshake_and_caches_across_attaches() {
    with_managed(|scope| Box::pin(async move {
        let directory = scope.tempdir();
        let inspection = scope.inspect_next_runner(&control_test_name());
        let (completion_gate, _release, completion_received) = scope.gate();
        scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
            prompt_completed: Some(completion_gate), ..Default::default()
        });
        let (prompt_seen, prompt_received) = oneshot::channel();
        let mut prompt_seen = Some(prompt_seen);
        let native_new = json!({"sessionId":"cache-native","_meta":{"nativeMarker":"original-New-response"}});
        let native_new_reply = native_new.clone();
        let (config, native) = scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
            let id = request.get("id")?;
            match request["method"].as_str().unwrap() {
                "initialize" => Some(json!({"jsonrpc":"2.0","id":id,"result":{
                    "protocolVersion":1,"agentCapabilities":{}
                }})),
                "session/new" => Some(json!({"jsonrpc":"2.0","id":id,"result":native_new_reply.clone()})),
                "session/prompt" => {
                    assert_eq!(request["params"]["sessionId"], "cache-native");
                    prompt_seen.take().unwrap().send(id.clone()).unwrap(); None
                }
                other => panic!("cached adoption must not contact Native again: {other}"),
            }
        });
        let original = scope.spawn(config, "successful-cached-completion").await.unwrap();
        original.ready().await;
        let before_receipt = original.actual().establishment_projection().unwrap().receipt_snapshot().unwrap();
        let store = original.app_state().acp_event_store.clone();
        let before = store.highest_seq(&original.id).unwrap();
        assert_eq!(
            inspection.query("observe-producer").await,
            json!({"observing":true})
        );
        original.send_prompt("complete before replacement attaches", &[]).await.unwrap();
        let prompt_id = control_deadline(prompt_received).await.unwrap();
        native.send(json!({"jsonrpc":"2.0","id":prompt_id,"result":{"stopReason":"end_turn"}})).await;
        control_deadline(completion_received).await.unwrap();
        let (_, original_frames) = committed_control_until(&inspection, |frames| frames.iter().any(|frame|
            matches!(frame, ControlBody::PromptCompleted { prompt_req_id, .. }
                if Some(*prompt_req_id) == prompt_id.as_i64()))).await;
        let original_completion = original_frames.iter().find_map(|frame| match frame {
            ControlBody::PromptCompleted { prompt_req_id, outcome, .. }
                if Some(*prompt_req_id) == prompt_id.as_i64() => Some(outcome),
            _ => None,
        }).unwrap();
        assert!(matches!(original_completion,
            crate::acp::control_protocol::PromptOutcome::Completed { stop_reason:Some(reason), .. }
                if reason == "end_turn"));
        let mut client = scope.adopt(original, true).await;
        client.ready().await;
        let (_, replayed_frames) = committed_control_until(&inspection, |frames| frames.iter()
            .any(|frame| matches!(frame, ControlBody::SessionReady { original_delivery:false, .. }))).await;
        let cached = replayed_frames.iter().rev().find_map(|frame| match frame {
            ControlBody::SessionReady { acp_session_id, result, receipt, original_delivery:false, .. } =>
                Some((acp_session_id, result, receipt)),
            _ => None,
        }).unwrap();
        assert_eq!(cached.0, "cache-native");
        assert_eq!(cached.1.as_ref(), &native_new);
        assert_eq!(cached.2.as_ref(), before_receipt.as_ref());
        control_deadline(async {
            let (mut assigned, mut stopped) = (false, false);
            while !assigned || !stopped {
                match client.next_event().await.expect("actual successful cached replay publication") {
                    Event::AcpSessionAssigned { acp_session_id, .. } => {
                        assert_eq!(acp_session_id, "cache-native"); assigned = true;
                    }
                    Event::Stopped { reason, .. } => {
                        assert_eq!(reason, "prompt_complete");
                        assert!(!stopped, "one cached Native result settles one original prompt");
                        stopped = true;
                    }
                    Event::SessionContextReset { .. } => panic!("cached owner retains its conversation"),
                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                    Event::AcpConnectionUnavailable { .. } => panic!("cached original owner remains live"),
                    _ => {}
                }
            }
        }).await;
        let stored = store.replay_from(&client.id, before).unwrap();
        let terminals: Vec<_> = stored.iter().filter(|stored|
            matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "prompt_complete")
        ).collect();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0].metadata.native_prompt_id, prompt_id.as_i64());
        assert!(terminals[0].metadata.operation.is_some_and(|operation| operation.outcome.is_some()));
        assert_eq!(native.requests().iter().filter(|method| *method == "initialize").count(), 1);
        assert_eq!(native.requests().iter().filter(|method| *method == "session/new").count(), 1);
        assert_eq!(native.requests().iter().filter(|method| *method == "session/prompt").count(), 1);
        assert_eq!(native.requests().iter().filter(|method| *method == "session/load").count(), 0);
        client.shutdown().await.unwrap();
    })).await;
}
