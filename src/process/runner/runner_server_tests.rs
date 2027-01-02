use crate::acp::control_protocol::{
    ControlBody, NativeChannelLossCause, PromptCompletedMarker, PromptOutcome, SessionReplayed,
};
use crate::process::runner::test_support::managed_runner;
use crate::server::managed::{self, with_managed};
use agent_client_protocol::JsonRpcMessage;
use std::time::Duration;

const PROMPT_METHOD: &str = "session/prompt";

struct RealRunnerOrdering {
    client: managed::ManagedClient,
    native: managed::NativePeer,
    prompts: tokio::sync::mpsc::Receiver<serde_json::Value>,
    inspection: managed_runner::RunnerInspection,
    session_id: String,
}

async fn ordering_deadline<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .expect("actual runner ordering observation completes")
}

fn producer_frames(snapshot: &serde_json::Value, stage: &str) -> Vec<ControlBody> {
    snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["stage"] == stage)
        .filter_map(|event| event.get("body"))
        .map(|body| serde_json::from_value(body.clone()).unwrap())
        .collect()
}

fn producer_has(snapshot: &serde_json::Value, stage: &str, id: i64) -> bool {
    snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["stage"] == stage && event["id"] == id)
}

async fn producer_until(
    inspection: &managed_runner::RunnerInspection,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    ordering_deadline(async {
        loop {
            let snapshot = inspection.query("producer-snapshot").await;
            if predicate(&snapshot) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

impl RealRunnerOrdering {
    async fn new(
        scope: &mut managed::ManagedScope,
        test_name: &str,
        replay_prefix: bool,
        close_stdin: bool,
    ) -> Self {
        let inspection = scope.inspect_next_runner(test_name);
        let directory = scope.tempdir();
        let session_id = format!("ordering-native-{}", uuid::Uuid::new_v4());
        let native_session = session_id.clone();
        let (session_seen, mut sessions) = tokio::sync::mpsc::channel(1);
        let (prompt_seen, prompts) = tokio::sync::mpsc::channel(2);
        let respond = move |request: &serde_json::Value| {
            let id = request.get("id")?;
            match request["method"].as_str().unwrap() {
                "initialize" => Some(serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result":{"protocolVersion":1,"agentCapabilities":{}}
                })),
                "session/new" => {
                    session_seen.try_send(request.clone()).unwrap();
                    None
                }
                "session/prompt" => {
                    assert_eq!(request["params"]["sessionId"], native_session);
                    prompt_seen.try_send(request.clone()).unwrap();
                    None
                }
                method => panic!("unexpected original native request: {method}"),
            }
        };
        let (config, native) = if close_stdin {
            scope.native_peer_with_stdin_close(directory.path().into(), "codex", "codex", respond)
        } else {
            scope.native_peer(directory.path().into(), "codex", "codex", respond)
        };
        // Drive the real spawn while withholding only its genuine native response.
        // No fake establishment, terminal.begin, receipt, live head or Applied row.
        let client = {
            // Bound debug fixture stack use across the nested launch and join.
            let spawn = Box::pin(scope.spawn(config, "runner-ordering"));
            let establish = async {
                let original_session = ordering_deadline(sessions.recv())
                    .await
                    .expect("actual original session/new");
                assert_eq!(original_session["method"], "session/new");
                inspection.query("observe-producer").await;
                if replay_prefix {
                    native
                        .send(serde_json::json!({
                            "jsonrpc":"2.0", "method":"session/update", "params":{
                                "sessionId": session_id,
                                "update":{"sessionUpdate":"agent_message_chunk",
                                    "content":{"type":"text","text":"original replay prefix"}}
                            }
                        }))
                        .await;
                    native
                        .send(serde_json::json!({
                            "jsonrpc":"2.0", "method":"_aoe/session_replayed", "params":{}
                        }))
                        .await;
                }
                native
                    .send(serde_json::json!({
                        "jsonrpc":"2.0", "id": original_session["id"],
                        "result":{"sessionId":session_id}
                    }))
                    .await;
            };
            let (client, ()) = ordering_deadline(async { tokio::join!(spawn, establish) }).await;
            client.unwrap()
        };
        ordering_deadline(client.ready()).await;
        let receipt = client
            .actual()
            .establishment_projection()
            .unwrap()
            .receipt_snapshot()
            .expect("actual original receipt after managed readiness");
        assert_eq!(receipt.session_id(), Some(session_id.as_str()));
        assert_eq!(receipt.owner, client.lease.spawned_runner().unwrap());
        let row = crate::session::Storage::open_unwatched("test")
            .unwrap()
            .load_instances_complete()
            .unwrap()
            .into_iter()
            .find(|row| row.id == client.id)
            .unwrap();
        assert_eq!(
            row.acp_establishment,
            Some(crate::acp::establishment::AcpEstablishment::Applied {
                attempt_id: receipt.attempt.id,
            })
        );
        Self {
            client,
            native,
            prompts,
            inspection,
            session_id,
        }
    }

    async fn next_original_prompt(&mut self) -> serde_json::Value {
        ordering_deadline(self.prompts.recv())
            .await
            .expect("actual original Native request")
    }

    async fn start_prompt(&mut self) -> serde_json::Value {
        self.client
            .send_prompt("actual original for runner ordering", &[])
            .await
            .unwrap();
        self.next_original_prompt().await
    }

    async fn complete(&self, request: &serde_json::Value, result: serde_json::Value) {
        self.native
            .send(serde_json::json!({
                "jsonrpc":"2.0", "id": request["id"],
                "result": result
            }))
            .await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn post_new_command_catalog_keeps_original_scope_until_application() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::acp::event_sender::EventScope;
    use crate::acp::state::{AcpSessionId, AcpState, AgentName, Event};

    const NAME: &str = "server::runner_server_tests::post_new_command_catalog_keeps_original_scope_until_application";
    if managed_runner::child_if_requested(NAME).await {
        return;
    }
    with_managed(|scope| {
        Box::pin(async move {
            let inspection = scope.inspect_next_runner(NAME);
            let (gate, release, gate_seen) = scope.gate();
            scope.configure_sdk(SdkTestOptions {
                fresh_response_application: Some(gate),
                ..Default::default()
            });
            let directory = scope.tempdir();
            let (seen, mut requests) = tokio::sync::mpsc::channel(1);
            let (config, native) =
                scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                    let id = request.get("id")?;
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({
                            "jsonrpc":"2.0", "id":id,
                            "result":{"protocolVersion":1,"agentCapabilities":{}}
                        })),
                        "session/new" => {
                            seen.try_send(request.clone()).unwrap();
                            None
                        }
                        method => panic!("unexpected Native request: {method}"),
                    }
                });
            let catalog = |sid: &str, name: &str| {
                serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/update", "params":{
                        "sessionId":sid, "update":{
                            "sessionUpdate":"available_commands_update",
                            "availableCommands":[{"name":name,"description":name}]
                        }
                    }
                })
            };
            let spawn = Box::pin(scope.spawn(config, "post-new-catalog"));
            let observe = async {
                let request = ordering_deadline(requests.recv()).await.unwrap();
                inspection.query("observe-producer").await;
                native
                    .send(catalog("catalog-native", "before-result"))
                    .await;
                native
                    .send(serde_json::json!({
                        "jsonrpc":"2.0", "id":request["id"],
                        "result":{"sessionId":"catalog-native"}
                    }))
                    .await;
                ordering_deadline(gate_seen).await.unwrap();
                native.send(catalog("foreign-native", "foreign")).await;
                native.send(catalog("catalog-native", "help")).await;
                let captured = producer_until(&inspection, |snapshot| {
                    producer_frames(snapshot, "committed").iter().any(|frame| {
                        matches!(frame, ControlBody::Notify { params, .. }
                        if params.pointer("/update/availableCommands/0/name")
                            == Some(&serde_json::json!("help")))
                    })
                })
                .await;
                let mut catalogs = Vec::new();
                for frame in producer_frames(&captured, "committed") {
                    if let ControlBody::Notify {
                        params, evidence, ..
                    } = frame
                    {
                        if let Some(name) = params.pointer("/update/availableCommands/0/name") {
                            catalogs.push(name.as_str().unwrap().to_owned());
                            assert!(evidence.session_stamp.is_none());
                            assert_eq!(evidence.original_request_stamp.is_some(), name == "help");
                            assert!(evidence.resource_start_stamp.is_none());
                        }
                    }
                }
                assert_eq!(catalogs, ["before-result", "foreign", "help"]);
                assert!(release.release());
            };
            let (client, ()) = ordering_deadline(async { tokio::join!(spawn, observe) }).await;
            let mut client = client.unwrap();
            ordering_deadline(client.ready()).await;
            loop {
                if matches!(ordering_deadline(client.recv()).await.expect("Native metadata event"),
                Event::AvailableCommandsUpdated { commands }
                    if commands.iter().any(|command| command.name == "help"))
                {
                    break;
                }
            }
            let stored = scope
                .state
                .acp_event_store
                .replay_from(&client.id, 0)
                .unwrap();
            let mut projected = AcpState::new(
                AcpSessionId(client.id.clone()),
                AgentName("codex".into()),
                None,
            );
            for event in stored {
                if let Event::AvailableCommandsUpdated { commands } = event.event.as_ref() {
                    let expected = if commands[0].name == "help" {
                        EventScope::SessionCurrent
                    } else {
                        EventScope::HistoryOnly
                    };
                    assert_eq!(event.metadata.scope, expected);
                }
                projected
                    .apply_scoped_event(event.seq, &event.event, &event.metadata)
                    .unwrap();
            }
            assert_eq!(projected.available_commands.len(), 1);
            assert_eq!(projected.available_commands[0].name, "help");
            assert_eq!(
                native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/new")
                    .count(),
                1
            );
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn prompt_write_failure_does_not_own_a_pending_original() {
    const NAME: &str =
        "server::runner_server_tests::prompt_write_failure_does_not_own_a_pending_original";
    if managed_runner::child_if_requested(NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
            let fixture = Box::pin(RealRunnerOrdering::new(scope, NAME, false, true)).await;
            fixture.native.send(serde_json::json!({"__managed_close_stdin":true})).await;
            let closed = producer_until(&fixture.inspection, |snapshot| {
                producer_frames(snapshot, "committed").iter().any(|frame|
                    matches!(frame, ControlBody::Notify { method, .. } if method == "__managed/stdin_closed"))
            }).await;
            assert!(closed["loss"].is_null(), "stdout and native process stay live after closing only fd 0");
            assert!(closed["pending"].as_array().unwrap().is_empty());
            fixture.client.send_prompt("real write must hit closed native stdin", &[]).await.unwrap();
            let failed = producer_until(&fixture.inspection, |snapshot| {
                let events = snapshot["events"].as_array().unwrap();
                events.iter().any(|event| event["stage"] == "prompt-returned" && event["id"].is_null())
                    && events.iter().any(|event| event["stage"] == "committed"
                        && event["body"]["kind"] == "native_channel_lost")
            }).await;
            let frames = producer_frames(&failed, "queued");
            let starts: Vec<_> = frames.iter().filter_map(|frame| match frame {
                ControlBody::PromptStarted { prompt_req_id, .. } => Some(*prompt_req_id),
                _ => None,
            }).collect();
            let [id] = starts.as_slice() else { panic!("one actual attempted original: {starts:?}"); };
            assert!(producer_has(&failed, "write-failed", *id));
            assert!(!producer_has(&failed, "written", *id));
            let write_failure = failed["events"].as_array().unwrap().iter()
                .find(|event| event["stage"] == "write-failed" && event["id"] == *id).unwrap();
            assert_eq!(write_failure["accepted_bytes"], 0);
            assert!(failed["pending"].as_array().unwrap().is_empty());
            assert_eq!(failed["loss"], serde_json::to_value(NativeChannelLossCause::WriteFailed).unwrap());
            for stage in ["queued", "committed"] {
                assert!(!producer_frames(&failed, stage).iter().any(|frame|
                    matches!(frame, ControlBody::PromptCompleted { .. } | ControlBody::AgentError { .. })));
            }
            let losses: Vec<_> = producer_frames(&failed, "committed").into_iter().filter(|frame|
                matches!(frame, ControlBody::NativeChannelLost { .. })).collect();
            assert!(matches!(losses.as_slice(), [ControlBody::NativeChannelLost {
                cause: NativeChannelLossCause::WriteFailed, cached_session: true,
            }]));
            assert_eq!(fixture.native.requests().iter().filter(|method| method.as_str() == PROMPT_METHOD).count(), 0);
            assert_eq!(fixture.native.requests().iter().filter(|method| method.as_str() == "session/cancel").count(), 0);
            let proof = fixture.inspection.native_spawn_proof(&fixture.client.lease).unwrap().unwrap();
            assert!(crate::process::process_birth_identity(proof.pid).unwrap()
                .is_some_and(|birth| birth == proof.birth));
            fixture.client.shutdown().await.unwrap();
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn prompt_completion_follows_usage_update_and_rejects_agent_marker() {
    const NAME: &str = "server::runner_server_tests::prompt_completion_follows_usage_update_and_rejects_agent_marker";
    if managed_runner::child_if_requested(NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
            use crate::acp::state::Event;
            let mut fixture = Box::pin(RealRunnerOrdering::new(scope, NAME, false, false)).await;
            let request = fixture.start_prompt().await;
            let id = request["id"].as_i64().unwrap();
            let written = producer_until(&fixture.inspection,
                |snapshot| producer_has(snapshot, "written", id)).await;
            assert!(written["pending"].as_array().unwrap().iter()
                .any(|call| call["id"] == id && call["progress"] == "complete"));
            fixture.native.send(serde_json::json!({
                "jsonrpc":"2.0", "method":"_aoe/prompt_completed", "params":{}
            })).await;
            let usage = serde_json::json!({
                "sessionId":fixture.session_id,
                "update":{
                    "sessionUpdate":"usage_update", "used":100, "size":200,
                    "_meta":{"_claude/rateLimit":{
                        "status":"rejected", "rateLimitType":"five_hour",
                        "resetsAt":4_102_444_800_i64
                    }}
                }
            });
            fixture.native.send(serde_json::json!({
                "jsonrpc":"2.0", "method":"session/update", "params":usage
            })).await;
            let result = serde_json::json!({
                "stopReason":"end_turn",
                "usage":{
                    "totalTokens":2500, "inputTokens":1500, "cachedReadTokens":500,
                    "cachedWriteTokens":0, "outputTokens":450, "thoughtTokens":50
                },
                "_meta":{"quota":{
                    "token_count":{
                        "totalTokens":2500, "inputTokens":1500, "cachedInputTokens":500,
                        "cacheWriteInputTokens":0, "outputTokens":450, "reasoningOutputTokens":50
                    },
                    "model_usage":[{"model":"model-id", "token_count":{
                        "totalTokens":2500, "inputTokens":1500, "cachedInputTokens":500,
                        "cacheWriteInputTokens":0, "outputTokens":450, "reasoningOutputTokens":50
                    }}]
                }}
            });
            fixture.complete(&request, result.clone()).await;
            let snapshot = producer_until(&fixture.inspection, |snapshot| {
                producer_frames(snapshot, "committed").iter().any(|frame|
                    matches!(frame, ControlBody::PromptCompleted { prompt_req_id, .. } if *prompt_req_id == id))
            }).await;
            for stage in ["queued", "committed"] {
                let relevant: Vec<_> = producer_frames(&snapshot, stage).into_iter().filter(|frame| {
                    matches!(frame, ControlBody::PromptStarted { .. } | ControlBody::PromptCompleted { .. })
                        || matches!(frame, ControlBody::Notify { method, .. } if method == "session/update")
                        || matches!(frame, ControlBody::Notify { method, .. } if PromptCompletedMarker::matches_method(method))
                }).collect();
                let [ControlBody::PromptStarted { prompt_req_id, correlation, window_id },
                    ControlBody::Notify { method, params, replay, .. },
                    ControlBody::PromptCompleted { prompt_req_id: completed, outcome, evidence: Some(evidence) }]
                    = relevant.as_slice() else { panic!("producer {stage} order: {relevant:?}"); };
                assert_eq!((*prompt_req_id, *completed), (id, id));
                assert_eq!(method, "session/update");
                assert_eq!(params["sessionId"], usage["sessionId"]);
                assert_eq!(params["update"], usage["update"]);
                assert!(params["_meta"][crate::acp::aoe_meta::RECEIVED_AT_META].is_i64());
                assert_eq!(*replay, None);
                assert_eq!(
                    outcome,
                    &PromptOutcome::Completed {
                        stop_reason: Some("end_turn".into()),
                        usage: result.get("usage").cloned(),
                        meta: result.get("_meta").cloned(),
                    }
                );
                assert_eq!(evidence.prompt_req_id, id);
                assert_eq!(&evidence.window_id, window_id);
                assert_eq!(evidence.scope.correlation(), *correlation);
                assert_eq!(evidence.scope.origin(Some(&evidence.receipt)), Some(evidence.origin));
                let admitted = snapshot["events"].as_array().unwrap().iter()
                    .find(|event| event["stage"] == "admitted").unwrap();
                assert_eq!(serde_json::to_value(&evidence.scope).unwrap(), admitted["scope"]);
                let receipt = fixture.client.actual().establishment_projection().unwrap()
                    .receipt_snapshot().unwrap();
                assert_eq!(evidence.receipt.as_ref(), receipt.as_ref());
            }
            assert!(snapshot["pending"].as_array().unwrap().iter().all(|call| call["id"] != id));
            assert!(snapshot["loss"].is_null());
            let usage = ordering_deadline(async {
                loop {
                    if let Event::UsageUpdated { usage } =
                        fixture.client.next_event().await.expect("end-of-turn usage event")
                    {
                        if usage.tokens_are_turn {
                            break usage;
                        }
                    }
                }
            })
            .await;
            assert_eq!(usage.model.as_deref(), Some("model-id"));
            let tokens = usage.tokens.expect("prompt response tokens");
            assert_eq!(tokens.input, Some(1500));
            assert_eq!(tokens.reasoning, Some(50));
            fixture.client.shutdown().await.unwrap();
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn prompt_start_precedes_agent_write_and_is_not_replayed() {
    const NAME: &str =
        "server::runner_server_tests::prompt_start_precedes_agent_write_and_is_not_replayed";
    if managed_runner::child_if_requested(NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
            let mut fixture = Box::pin(RealRunnerOrdering::new(scope, NAME, false, false)).await;
            fixture.inspection.query("hold-native-stdin").await;
            fixture.client.send_prompt("block the actual producer write", &[]).await.unwrap();
            let blocked = producer_until(&fixture.inspection, |snapshot| {
                snapshot["events"].as_array().unwrap().iter().any(|event|
                    event["stage"] == "write-lock" && event["method"] == PROMPT_METHOD)
            }).await;
            let starts: Vec<_> = producer_frames(&blocked, "queued").into_iter()
                .filter(|frame| matches!(frame, ControlBody::PromptStarted { .. })).collect();
            let [ControlBody::PromptStarted { prompt_req_id: id, .. }] = starts.as_slice()
                else { panic!("original start must queue while stdin is held: {starts:?}"); };
            let id = *id;
            let admitted = blocked["events"].as_array().unwrap().iter()
                .find(|event| event["stage"] == "admitted").unwrap();
            let old_attachment = admitted["attachment"].as_u64().unwrap();
            assert_eq!(admitted["params"]["sessionId"], fixture.session_id);
            assert!(!producer_has(&blocked, "written", id));
            assert!(blocked["pending"].as_array().unwrap().iter()
                .any(|call| call["id"] == id && call["progress"] == "pending"));
            assert!(matches!(fixture.prompts.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
            fixture.inspection.query("release-native-stdin").await;
            let request = fixture.next_original_prompt().await;
            assert_eq!(request["id"], id);
            assert_eq!(request["method"], PROMPT_METHOD);
            producer_until(&fixture.inspection,
                |snapshot| producer_has(snapshot, "prompt-returned", id)).await;

            let signal_key = "original-turn-error";
            fixture.native.send(serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": fixture.session_id, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "old attachment content"},
                    "_meta": {"aoe": {
                        "v": 4,
                        "key": signal_key,
                        "ephemeral": true,
                        "turn_error": {"kind": "other"}
                    }}
                }}
            })).await;
            let is_turn_signal = |event: &serde_json::Value| {
                event["stage"] == "committed"
                    && event["body"]["params"]["update"]["_meta"]["aoe"]["key"] == signal_key
            };
            let original_signal = producer_until(&fixture.inspection, |snapshot| {
                snapshot["events"].as_array().unwrap().iter().any(|event| {
                    event["attachment"] == old_attachment && is_turn_signal(event)
                })
            }).await;
            let original_signal = &original_signal["events"].as_array().unwrap().iter()
                .find(|event| event["attachment"] == old_attachment && is_turn_signal(event))
                .unwrap()["body"];

            fixture.client = scope.adopt(fixture.client, true).await;
            ordering_deadline(fixture.client.ready()).await;
            let adopted = fixture.inspection.query("producer-snapshot").await;
            let replacement = adopted["attachment"].as_u64().unwrap();
            assert_ne!(old_attachment, replacement);
            assert_eq!(fixture.inspection.query("retry-original-from-detached-attachment").await["result"], serde_json::Value::Null);
            let rejected = fixture.inspection.query("producer-snapshot").await;
            assert_eq!(producer_frames(&adopted, "queued").iter()
                    .filter(|frame| matches!(frame, ControlBody::PromptStarted { .. })).count(),
                producer_frames(&rejected, "queued").iter()
                    .filter(|frame| matches!(frame, ControlBody::PromptStarted { .. })).count());
            assert_eq!(adopted["events"].as_array().unwrap().iter()
                    .filter(|event| event["stage"] == "written" && event["method"] == PROMPT_METHOD).count(),
                rejected["events"].as_array().unwrap().iter()
                    .filter(|event| event["stage"] == "written" && event["method"] == PROMPT_METHOD).count(),
                "detached original cannot write even before the Native callback runs");
            assert_eq!(fixture.native.requests().iter().filter(|method| method.as_str() == PROMPT_METHOD).count(), 1);
            assert_eq!(fixture.native.requests().iter().filter(|method| method.as_str() == "session/cancel").count(), 0);
            fixture
                .complete(&request, serde_json::json!({"stopReason":"end_turn"}))
                .await;
            let completed = producer_until(&fixture.inspection, |snapshot| {
                snapshot["events"].as_array().unwrap().iter().any(|event|
                    event["stage"] == "committed" && event["attachment"] == replacement
                        && event["body"]["kind"] == "prompt_completed"
                        && event["body"]["prompt_req_id"] == id)
            }).await;
            let replacement_prompt_frames: Vec<_> = completed["events"].as_array().unwrap().iter()
                .filter(|event| event["stage"] == "committed" && event["attachment"] == replacement)
                .map(|event| serde_json::from_value::<ControlBody>(event["body"].clone()).unwrap())
                .filter(|frame| matches!(frame, ControlBody::PromptStarted { .. } | ControlBody::PromptCompleted { .. }))
                .collect();
            let [ControlBody::PromptCompleted { prompt_req_id, outcome, evidence: Some(evidence) }]
                = replacement_prompt_frames.as_slice()
                else { panic!("only actual durable original completion reaches replacement: {replacement_prompt_frames:?}"); };
            assert_eq!(*prompt_req_id, id);
            assert_eq!(
                outcome,
                &PromptOutcome::Completed {
                    stop_reason: Some("end_turn".into()),
                    usage: None,
                    meta: None,
                }
            );
            assert_eq!(serde_json::to_value(&evidence.scope).unwrap(), admitted["scope"]);
            let committed = completed["events"].as_array().unwrap();
            let signals: Vec<_> = committed.iter().enumerate().filter(|(_, event)| {
                event["attachment"] == replacement && is_turn_signal(event)
            }).collect();
            let [(signal_at, signal)] = signals.as_slice()
                else { panic!("replacement must receive exactly one retained turn signal: {signals:?}"); };
            let completion_at = committed.iter().position(|event| {
                event["stage"] == "committed" && event["attachment"] == replacement
                    && event["body"]["kind"] == "prompt_completed"
                    && event["body"]["prompt_req_id"] == id
            }).unwrap();
            assert!(*signal_at < completion_at);
            let mut retained_signal = original_signal.clone();
            assert_eq!(retained_signal["params"]["update"]["content"]["text"], "old attachment content");
            retained_signal["params"]["update"]["content"]["text"] = "".into();
            let ControlBody::Notify { evidence: original_evidence, .. } =
                serde_json::from_value::<ControlBody>(retained_signal.clone()).unwrap()
                else { panic!("original turn signal must be a notification"); };
            retained_signal["evidence"] = serde_json::to_value(crate::acp::control_protocol::NativeNotifyEvidence {
                physical_source: original_evidence.physical_source,
                prompt_observation: original_evidence.prompt_observation,
                ..Default::default()
            }).unwrap();
            assert_eq!(signal["body"], retained_signal);
            assert_eq!(fixture.native.requests().iter().filter(|method| method.as_str() == PROMPT_METHOD).count(), 1);
            assert!(completed["pending"].as_array().unwrap().iter().all(|call| call["id"] != id));
            assert!(completed["loss"].is_null());
            fixture.client.shutdown().await.unwrap();
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn retained_large_completion_and_later_backlog_fit_the_actual_consumer() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::acp::Event;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const TEST_NAME: &str = "server::runner_server_tests::retained_large_completion_and_later_backlog_fit_the_actual_consumer";
    if managed_runner::child_if_requested(TEST_NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
        let inspection = scope.inspect_next_runner(TEST_NAME);
        let (completion_gate, _release, completion_received) = scope.gate();
        scope.configure_sdk(SdkTestOptions { prompt_completed: Some(completion_gate), ..Default::default() });
        let directory = scope.tempdir();
        let (daemon_write, agent_read) = tokio::io::duplex(128 * 1024);
        let (mut agent_write, daemon_read) = tokio::io::duplex(128 * 1024);
        let config = scope.bridge_config_as(directory.path().into(), daemon_write, daemon_read, "codex", "codex");
        scope.spawn_helper(async move {
            let mut lines = BufReader::new(agent_read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let Some(id) = request.get("id") else { continue; };
                let response = match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                    "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"same-native"}}),
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "same-native");
                        serde_json::json!({"jsonrpc":"2.0","id":id,"error":{
                            "code":-32603,"message":"cached request failed",
                            "data":{"privateTokenMarker":"x".repeat(64 * 1024)}
                        }})
                    }
                    method => panic!("no implicit native operation during retained replay: {method}"),
                };
                agent_write.write_all(&serde_json::to_vec(&response).unwrap()).await.unwrap();
                agent_write.write_all(b"\n").await.unwrap();
            }
        });
        let original = scope.spawn(config, "retained-bytes").await.unwrap();
        original.ready().await;
        let owner = original.lease.spawned_runner().expect("actual original child owner");
        assert_ne!(owner.pid, std::process::id(), "SystemProcessControl must never own this test process");
        original.send_prompt("retain the real native failure", &[]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), completion_received).await.unwrap().unwrap();
        let mut budget = None;
        let mut client = scope.adopt_with(original, true, || async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let snapshot = inspection.query("snapshot").await;
                    if snapshot["attached"] == false && snapshot["queued_frames"] == 0 { break; }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.expect("the actual old control writer disconnects after committing its completion");
            budget = Some(inspection.query("fill-retained-backlog").await);
        }).await;
        let budget = budget.unwrap();
        assert_eq!(budget["queued_frames"], 127);
        let retained = budget["retained_bytes"].as_u64().unwrap();
        assert!(retained > 16 * 1024);
        assert!(budget["queued_bytes"].as_u64().unwrap() + retained
            + budget["loss_reserve"].as_u64().unwrap() <= budget["byte_limit"].as_u64().unwrap());
        let expected_updates = budget["queued_frames"].as_u64().unwrap() as usize;
        tokio::time::timeout(Duration::from_secs(120), async {
            let mut updates = 0;
            let mut diagnostics = 0;
            let mut stopped = 0;
            while updates < expected_updates || diagnostics == 0 || stopped == 0 {
                let event = client.next_event().await.expect("retained runner remains attached");
                assert!(!serde_json::to_string(&event).unwrap().contains("privateTokenMarker"));
                match event {
                    Event::ToolCallStarted { .. } => updates += 1,
                    Event::PromptRuntimeError { .. } => diagnostics += 1,
                        Event::Stopped { reason, .. } => {
                        assert_eq!(reason, "prompt_failed");
                        stopped += 1;
                    }
                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                    Event::AcpConnectionUnavailable { .. } => panic!("bounded replay lost the native channel"),
                    _ => {}
                }
            }
            assert_eq!((diagnostics, stopped), (1, 1));
            client.shutdown().await.unwrap();
        }).await.expect("retained replay consumer completes");
    })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn established_session_barrier_follows_its_replay() {
    const NAME: &str =
        "server::runner_server_tests::established_session_barrier_follows_its_replay";
    if managed_runner::child_if_requested(NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
            let fixture = Box::pin(RealRunnerOrdering::new(scope, NAME, true, false)).await;
            let snapshot = producer_until(&fixture.inspection, |snapshot| {
                producer_frames(snapshot, "committed").iter().any(|frame|
                    matches!(frame, ControlBody::Notify { method, .. } if SessionReplayed::matches_method(method)))
            }).await;
            let relevant: Vec<_> = producer_frames(&snapshot, "committed").into_iter()
                .filter(|frame| matches!(frame, ControlBody::SessionReady { .. })
                    || matches!(frame, ControlBody::Notify { method, .. }
                        if method == "session/update" || SessionReplayed::matches_method(method)))
                .collect();
            let [ControlBody::SessionReady { acp_session_id, receipt, delivery, postimage: Some(postimage), .. },
                ControlBody::Notify { method, params, replay: Some(prefix), .. },
                ControlBody::Notify { method: marker_method, params: marker_params, replay: None, .. }]
                = relevant.as_slice()
                else { panic!("actual producer flush order must be ready, original replay, genuine barrier: {relevant:?}"); };
            assert_eq!(acp_session_id, &fixture.session_id);
            assert_eq!(method, "session/update");
            assert_eq!(params["sessionId"], fixture.session_id);
            assert_eq!(params["update"], serde_json::json!({
                "sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"original replay prefix"}
            }));
            assert!(params["_meta"][crate::acp::aoe_meta::RECEIVED_AT_META].is_i64());
            assert_eq!(prefix.attempt_id, receipt.attempt.id);
            assert_eq!(prefix.ordinal, 1);
            assert_eq!(receipt.replay.notifications, 1);
            assert!(receipt.replay.closed && !receipt.replay.lost);
            assert!(delivery.matches(receipt.replay));
            assert!(SessionReplayed::matches_method(marker_method));
            let marker: SessionReplayed = serde_json::from_value(marker_params.clone()).unwrap();
            assert_eq!(marker.attempt_id, receipt.attempt.id);
            assert_eq!(marker.closure, receipt.replay);
            assert_eq!(marker.delivery, *delivery);
            assert_eq!(postimage.attempt_id, receipt.attempt.id);
            assert_eq!(receipt.as_ref(), fixture.client.actual().establishment_projection().unwrap()
                .receipt_snapshot().unwrap().as_ref());
            assert!(snapshot["loss"].is_null());
            fixture.client.shutdown().await.unwrap();
        })).await;
}
