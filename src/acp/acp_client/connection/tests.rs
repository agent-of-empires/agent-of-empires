use super::*;
use crate::acp::{
    acp_client::ProxyFailurePolicy, agent_compat::ProxyCompat, state::StartupErrorDetail,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
type SharedWrite = Arc<Mutex<tokio::io::DuplexStream>>;
async fn write_line(w: &SharedWrite, line: &str) {
    let mut guard = w.lock().await;
    guard.write_all(line.as_bytes()).await.unwrap();
    guard.write_all(b"\n").await.unwrap();
    guard.flush().await.unwrap();
}
const GOOD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":3,"handles":[]}}}"#;
const BAD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":9,"primitive_schema_version":3,"handles":[]}}}"#;
#[tokio::test]
async fn carried_prompts_stay_ordered_and_owned_until_dispatch() {
    use crate::acp::acp_client::{
        commands::{ClientCmd, PromptInput},
        pre_assignment::{CarriedPrompts, PreAssignment},
    };
    use agent_client_protocol::v1::schema::{ContentBlock, TextContent};

    let text = |value: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(value))]);
    let command = |command| QueuedClientCmd {
        command,
        scope: None,
        correlation: None,
    };
    for adopted in [false, true] {
        let old = PreAssignment::new(false);
        old.register(text("first"));
        old.register(text("second"));
        let carried = CarriedPrompts::default();
        carried.extend(old.take_for_handoff().0);
        let replacement = Arc::new(PreAssignment::new(false));
        let dropped = replacement.register(text("dropped"));
        replacement.discard_unassigned();
        let mut actor = local_actor(Arc::default(), adopted, adopted, |shared| {
            shared.pre_assignment = replacement;
            shared.carried_prompts = carried.clone();
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            actor
                .commands
                .send(command(ClientCmd::Prompt(dropped)))
                .await
                .unwrap();
            if adopted {
                actor
                    .commands
                    .send(command(ClientCmd::Prompt(text("third"))))
                    .await
                    .unwrap();
                let (done, flushed) = oneshot::channel();
                actor
                    .commands
                    .send(command(ClientCmd::FlushForTest(done)))
                    .await
                    .unwrap();
                flushed.await.unwrap();
                let held: Vec<_> = carried.take().iter().map(PromptInput::text).collect();
                assert_eq!(held, ["first", "second", "third"]);
            } else {
                let mut frame = String::new();
                BufReader::new(&mut actor.peer)
                    .read_line(&mut frame)
                    .await
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(request["method"], "session/prompt");
                assert_eq!(request["params"]["prompt"][0]["text"], "first");
                let held: Vec<_> = carried.take().iter().map(PromptInput::text).collect();
                assert_eq!(held, ["second"]);
            }
        })
        .await
        .expect("prompt dispatch or adopted-turn queue barrier");
        actor.task.abort();
        assert_completed_or_cancelled(actor.task.await);
    }
}

fn assert_completed_or_cancelled<T>(result: Result<T, tokio::task::JoinError>) {
    if let Err(error) = result {
        assert!(error.is_cancelled(), "{error}");
    }
}

#[test]
fn admission_keeps_known_loss_after_foreground_completion_without_issuing_work() {
    for (stopping, finished, lost) in [
        (true, true, true),
        (false, true, true),
        (false, true, false),
        (false, false, false),
    ] {
        let state = ConnectionState::default();
        state.record_usable();
        if lost {
            state.observe(
                AcpConnectionSource::Control,
                AcpConnectionCause::IncomingEnded,
            );
        }
        let original_loss = state.loss();
        state.foreground_finished.store(finished, Ordering::Release);
        if stopping {
            state.mark_stopping();
        }
        let mut issued = false;
        let result = state.admit(|| issued = true);
        if stopping || (finished && !lost) {
            assert!(matches!(result, Err(AcpError::NotRunning)));
            assert!(!issued);
        } else if lost {
            assert!(
                matches!(result, Err(AcpError::ConnectionUnavailable(observation)) if Some(observation) == original_loss)
            );
            assert!(!issued);
        } else {
            assert!(result.is_ok());
            assert!(issued);
        }
        assert_eq!(
            state.loss(),
            original_loss,
            "foreground settlement cannot erase the original cause"
        );
    }
}

struct DirectConnection {
    _events: mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    connection: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
    _commands: mpsc::Sender<super::super::commands::QueuedClientCmd>,
    _cwd: tempfile::TempDir,
}

async fn spawn_direct_connection(
    session_id: &'static str,
    init_extra: &'static str,
    proxy: Option<ProxySpec>,
    close_after_init: bool,
) -> (Result<(), AcpError>, DirectConnection) {
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write = Arc::new(Mutex::new(agent_write));
    let replies = Arc::clone(&agent_write);
    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(agent_read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &message["id"];
            let response = match message["method"].as_str().unwrap() {
                "initialize" => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}{init_extra}}}}}"#
                ),
                "session/new" => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"{session_id}"}}}}"#
                ),
                method => panic!("unexpected direct fixture method: {method}"),
            };
            write_line(&replies, &response).await;
        }
    });
    let cwd = tempfile::tempdir().unwrap();
    let resources = SessionResources::new(
        cwd.path().into(),
        vec![],
        session_id.into(),
        None,
        &SessionState::default(),
    );
    let connection_state = Arc::new(ConnectionState::default());
    let close_gate = close_after_init.then(|| {
        let (entered, initialized) = oneshot::channel();
        let (allow, release) = oneshot::channel();
        *connection_state
            .test_initialize_response_application
            .lock()
            .unwrap() = Some((entered, release));
        (initialized, allow)
    });
    let (event_tx, events) = mpsc::channel(64);
    let (commands, cmd_rx) = mpsc::channel(1);
    let (ready_tx, ready_rx) = oneshot::channel();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let params = ConnectionParams {
        pre_assignment: Arc::new(super::super::pre_assignment::PreAssignment::new(false)),
        carried_prompts: Default::default(),
        logged_subagents: Default::default(),
        state: Arc::default(),
        event_tx: event_tx.into(),
        connection_state: Arc::clone(&connection_state),
        cmd_rx,
        child: None,
        pending_responders: Arc::default(),
        resources,
        mode: ConnectMode::Fresh,
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        adapter_compat: proxy.as_ref().and_then(|proxy| proxy.adapter.clone()),
        proxy,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        claude_home: None,
        runner: None,
        cancellation: tokio_util::sync::CancellationToken::new(),
        shutdown: shutdown.clone(),
        tracking_observer: None,
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    if let Some((initialized, allow)) = close_gate {
        tokio::time::timeout(Duration::from_secs(5), async {
            initialized.await.expect("proxy hello validated before EOF");
            agent_write.lock().await.shutdown().await.unwrap();
            connection_state.wait_unavailable().await;
            _ = allow.send(());
        })
        .await
        .expect("validated proxy reaches the closed transport");
    }
    let ready = ready_rx.await.expect("initialize handoff resolves");
    (
        ready,
        DirectConnection {
            _events: events,
            connection,
            agent,
            _commands: commands,
            _cwd: cwd,
        },
    )
}

const HELLO_WITH_INFO: &str = r#","agentInfo":{"name":"claude-x","version":"1.2.0"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":[]}}}"#;

fn proxy_spec(compat: ProxyCompat) -> ProxySpec {
    ProxySpec {
        plugin_id: "p".into(),
        command: "proxy".into(),
        args: vec![],
        failure_policy: ProxyFailurePolicy::Refuse,
        display_name: "P".into(),
        compat,
        adapter: Default::default(),
        bundled: None,
    }
}

/// A launched proxy must send a hello naming itself, in front of an adapter
/// its compat accepts; each breach is an `InvalidProxyHello`. Without a launched
/// proxy a hello is accepted as announced.
#[tokio::test]
async fn launched_proxy_hello_is_held_to_its_spec() {
    let other_plugin = r#","_meta":{"aoe":{"proxy":{"plugin_id":"q","protocol_version":2,"primitive_schema_version":4,"handles":[]}}}"#;
    let compat = |names: &[&str], req: Option<&str>| ProxyCompat {
        agent_names: names.iter().map(|n| n.to_string()).collect(),
        min_version: req.map(|r| r.parse().unwrap()),
    };
    let cases: [(&str, &str, Option<ProxySpec>, Option<&str>); 9] = [
        ("invalid version", BAD_HELLO, None, Some("version")),
        (
            "no hello",
            "",
            Some(proxy_spec(ProxyCompat::default())),
            Some("sent no hello"),
        ),
        (
            "other plugin",
            other_plugin,
            Some(proxy_spec(ProxyCompat::default())),
            Some("names plugin `q`"),
        ),
        (
            "any adapter",
            GOOD_HELLO,
            Some(proxy_spec(ProxyCompat::default())),
            None,
        ),
        (
            "compat met",
            HELLO_WITH_INFO,
            Some(proxy_spec(compat(&["claude-x"], Some("1.2.0")))),
            None,
        ),
        (
            "wrong name",
            HELLO_WITH_INFO,
            Some(proxy_spec(compat(&["other"], None))),
            Some("`claude-x` is not supported"),
        ),
        (
            "version too old",
            HELLO_WITH_INFO,
            Some(proxy_spec(compat(&[], Some("2.0.0")))),
            Some("does not satisfy"),
        ),
        (
            "no agent_info",
            GOOD_HELLO,
            Some(proxy_spec(compat(&["claude-x"], None))),
            Some("no agent_info"),
        ),
        ("hello without a launched proxy", GOOD_HELLO, None, None),
    ];
    for (name, init_extra, proxy, refusal) in cases {
        let (ready, fake) = spawn_direct_connection("s-v", init_extra, proxy, false).await;
        match refusal {
            None => assert!(ready.is_ok(), "{name}: {ready:?}"),
            Some(needle) => assert!(
                matches!(&ready, Err(AcpError::IncompatibleAgent(e))
                    if matches!(&e.detail, StartupErrorDetail::InvalidProxyHello { reason } if reason.contains(needle))),
                "{name}: {ready:?}"
            ),
        }
        fake.agent.abort();
        fake.connection.abort();
    }
}

/// An unknown reset still parks the agent-initiated turn past a wakeup-only lease.
#[tokio::test]
async fn rejected_window_parks_without_waiting_for_a_wakeup() {
    use crate::acp::{aoe_meta::Primitive, event_sender::SdkEvent};

    // Test the live watchdog, not the initialize-only direct connection.
    // Fresh establishment now requires an owned runner.
    let mut actor = local_actor(Arc::default(), false, false, |shared| {
        shared.aoe.begin_connection(
            true,
            [Primitive::Wakeup, Primitive::RateLimit]
                .into_iter()
                .collect(),
        );
    })
    .await;

    let update = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": "local-orphan", "update": {
            "sessionUpdate": "usage_update", "used": 10, "size": 100,
            "cost": {"amount": 0.1, "currency": "USD"},
            "_meta": {"aoe": {
                "v": 4, "key": "quota-on-wakeup",
                "lease": {"id": "l", "kind": "task", "op": "acquire", "ttl_ms": 600_000},
                "wakeup": {"at": "2099-01-01T00:00:00Z"},
                "rate_limit": {"status": "rejected", "window": "five_hour"}
            }}
        }}
    });
    actor
        .peer
        .write_all(format!("{update}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_wakeup = false;
        let mut saw_limit = false;
        while let Some(event) = actor.events.recv().await {
            let SdkEvent::Data(data) = event else {
                panic!("unexpected control event from local actor");
            };
            match &*data.event {
                Event::WakeupScheduled { .. } => saw_wakeup = true,
                Event::RateLimit { info } => {
                    assert_eq!(info.kind, "five_hour");
                    assert_eq!(info.resets_at, None);
                    saw_limit = true;
                }
                Event::Stopped { reason, .. } => {
                    assert!(saw_wakeup && saw_limit);
                    assert_eq!(reason, "rate_limited");
                    return;
                }
                _ => {}
            }
        }
        panic!("connection closed without reporting rate-limited stop");
    })
    .await
    .expect("park before the wakeup lease expires");
    actor.task.abort();
}

/// OMP can hold a later prompt open for a job started by an earlier turn (#8459).
#[tokio::test(start_paused = true)]
async fn a_running_background_job_holds_later_turns_until_it_ends() {
    use crate::acp::{
        acp_client::commands::ClientCmd,
        aoe_meta::{Primitive, RECEIVED_AT_META},
        event_sender::SdkEvent,
    };
    use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
    use serde_json::{json, Value};

    async fn send(peer: &mut tokio::io::DuplexStream, message: Value) {
        peer.write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn prompt(actor: &mut LocalActor) -> Value {
        actor
            .commands
            .send(QueuedClientCmd {
                command: ClientCmd::Prompt(vec![ContentBlock::Text(TextContent::new("hi"))].into()),
                scope: None,
                correlation: None,
            })
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            BufReader::new(&mut actor.peer).read_line(&mut line),
        )
        .await
        .expect("prompt reaches the peer")
        .unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], "session/prompt");
        request["id"].clone()
    }

    async fn event(events: &mut mpsc::Receiver<SdkEvent>) -> Arc<Event> {
        let SdkEvent::Data(data) = events.recv().await.expect("connection must stay open") else {
            panic!("unexpected control event from local actor");
        };
        data.event
    }

    async fn progress(actor: &mut LocalActor, text: &str) {
        send(
            &mut actor.peer,
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "local-orphan", "update": {
                    "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}
                }
            }}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match event(&mut actor.events).await.as_ref() {
                    Event::AgentMessageChunk { text: got, .. } if got == text => break,
                    Event::Stopped { reason, .. } => {
                        panic!("turn stopped before progress: {reason}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("turn shows progress");
    }

    async fn stopped(events: &mut mpsc::Receiver<SdkEvent>) -> String {
        loop {
            if let Event::Stopped { reason, .. } = event(events).await.as_ref() {
                return reason.clone();
            }
        }
    }

    let _app = crate::session::test_support::isolate_app_dir();
    let job = |state: &str, age_minutes: i64| {
        let at = crate::time::Timestamp::now().as_millis() - age_minutes * 60_000;
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "local-orphan",
            "update": {"sessionUpdate": "tool_call_update", "toolCallId": "c1",
                "rawOutput": {"details": {"async": {"state": state, "jobId": "j"}}}},
            "_meta": {RECEIVED_AT_META: at}
        }})
    };
    // A local command ends its turn without usage. Only the end of a run reports usage.
    for (case, age, usage, idle_minutes, proxy_owns_tasks, holds) in [
        ("live job", 0, false, 0, false, true),
        ("run ended with costless usage", 0, true, 0, false, false),
        ("expired between turns", 0, false, 31, false, false),
        ("queued while daemon was away", 31, false, 0, false, false),
        ("proxy owns background tasks", 0, false, 0, true, false),
    ] {
        let mut actor = local_actor(Arc::default(), false, false, |shared| {
            shared.profile = &crate::acp::agent_profiles::OMP;
            if proxy_owns_tasks {
                shared
                    .aoe
                    .begin_connection(true, [Primitive::BackgroundTask].into_iter().collect());
            }
        })
        .await;
        let id = prompt(&mut actor).await;
        send(&mut actor.peer, job("running", age)).await;
        if usage {
            send(
                &mut actor.peer,
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "local-orphan",
                    "update": {"sessionUpdate": "usage_update", "used": 1, "size": 2}
                }}),
            )
            .await;
        }
        progress(&mut actor, "first turn").await;
        send(
            &mut actor.peer,
            json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
        )
        .await;
        let first = tokio::time::timeout(Duration::from_secs(10), stopped(&mut actor.events))
            .await
            .expect("the first prompt response settles the turn");
        assert_eq!(first, "prompt_complete", "{case}");

        if idle_minutes > 0 {
            tokio::time::sleep(Duration::from_secs(idle_minutes * 60)).await;
        }
        prompt(&mut actor).await;
        progress(&mut actor, "waiting").await;
        let early =
            tokio::time::timeout(Duration::from_secs(20 * 60), stopped(&mut actor.events)).await;
        if holds {
            assert!(early.is_err(), "{case}: stopped with {early:?}");
            send(&mut actor.peer, job("completed", 0)).await;
            // Still under the hold's floor, so only the completion makes the watchdog fire.
            let reason =
                tokio::time::timeout(Duration::from_secs(8 * 60), stopped(&mut actor.events))
                    .await
                    .expect("the finished job no longer holds the turn");
            assert_eq!(reason, "prompt_orphaned", "{case}");
        } else {
            assert_eq!(early.expect(case), "prompt_orphaned", "{case}");
        }
        actor.task.abort();
        assert_completed_or_cancelled(actor.task.await);
    }
}

fn proxy_update() -> (
    Arc<Shared>,
    mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
) {
    let (events, rx) = mpsc::channel(16);
    let (lifecycle, _) = mpsc::channel(16);
    let shared = Shared::new(
        events.into(),
        "proxy-test".into(),
        &crate::acp::agent_profiles::CLAUDE,
        lifecycle,
        Arc::default(),
        Arc::default(),
        None,
        Arc::new(SessionIngress::new(Some(SessionId::from("native")))),
        None,
        Arc::default(),
        None,
        Arc::default(),
    );
    (Arc::new(shared), rx)
}

async fn apply_tool_update(shared: &Shared, update: serde_json::Value) {
    let (update, _) = SessionIngressNotification::decode_update(
        serde_json::json!({"sessionId": "native", "update": update}),
        false,
    )
    .unwrap();
    shared.handle_notification(update, true).await;
}

#[tokio::test]
async fn claimed_primitives_are_not_parsed_twice() {
    use crate::acp::{aoe_meta::Primitive, event_sender::SdkEvent};
    use serde_json::json;

    let (shared, mut events) = proxy_update();
    shared.aoe.begin_connection(
        true,
        [Primitive::ParentToolCall, Primitive::Wakeup]
            .into_iter()
            .collect(),
    );
    apply_tool_update(&shared, json!({"sessionUpdate":"tool_call","toolCallId":"w1","title":"ScheduleWakeup","rawInput":{"delaySeconds":60},"_meta":{"aoe":{"v":3,"key":"k1","wakeup":{"at":"2099-01-01T00:00:00Z"}}}})).await;
    apply_tool_update(&shared, json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"Read","_meta":{"aoe":{"v":3,"key":"k2"},"claudeCode":{"parentToolUseId":"w1"}}})).await;
    let (mut started, mut wakes) = (Vec::new(), 0);
    while let Ok(SdkEvent::Data(data)) = events.try_recv() {
        match &*data.event {
            Event::ToolCallStarted { tool_call } => {
                started.push((tool_call.id.clone(), tool_call.parent_tool_call_id.clone()))
            }
            Event::WakeupScheduled { .. } => wakes += 1,
            _ => {}
        }
    }
    assert_eq!(started, [("w1".into(), None), ("c1".into(), None)]);
    assert_eq!(wakes, 1, "only the proxy's wakeup arms");
}

#[tokio::test]
async fn permission_preserves_claimed_parent_and_only_restarts_unproxied_tools() {
    use crate::acp::{
        aoe_meta::{Handled, Primitive},
        event_sender::SdkEvent,
    };
    use serde_json::json;

    for (proxied, claim, parent, counts, authored, late_name) in [
        (
            true,
            Some(Primitive::ParentToolCall),
            "proxy-parent",
            (1, 1),
            None,
            None,
        ),
        (
            true,
            Some(Primitive::Wakeup),
            "request-parent",
            (1, 1),
            None,
            None,
        ),
        (false, None, "request-parent", (2, 0), None, None),
        (true, None, "request-parent", (1, 2), None, None),
        (true, None, "request-parent", (1, 2), Some("Custom"), None),
        (
            false,
            None,
            "request-parent",
            (2, 1),
            None,
            Some("CronDelete"),
        ),
        (false, None, "request-parent", (2, 1), None, Some("Monitor")),
    ] {
        let late_input = proxied && claim.is_none();
        let (shared, mut events) = proxy_update();
        let handled: Handled = claim.into_iter().collect();
        shared.aoe.begin_connection(proxied, handled);
        let mut update = json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"Run"});
        if handled.contains(Primitive::ParentToolCall) {
            update["title"] = json!("CronList");
            update["_meta"] = json!({"aoe":{"v":3,"key":"k1","parent_tool_call":"proxy-parent"}});
        } else if proxied {
            update["name"] = json!("CronDelete");
        }
        if late_name == Some("Monitor") {
            update["rawInput"] =
                json!({"description":"CI", "persistent":true, "command":"echo launch"});
        }
        if let Some(label) = authored {
            update["_meta"] = json!({"aoe":{"v":4,"key":"k1","tool_presentation":{"label":label}}});
        }
        apply_tool_update(&shared, update).await;
        let mut ask = json!({
            "sessionId":"native",
            "toolCall":{"toolCallId":"c1","kind":"execute","rawInput":{"command":"ls"},"_meta":{"claudeCode":{"parentToolUseId":"request-parent"}}},
            "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}],
        });
        if handled.contains(Primitive::ParentToolCall) {
            ask["toolCall"]["name"] = json!("CronDelete");
        } else if proxied || late_name == Some("CronDelete") {
            ask["toolCall"]["rawInput"]["id"] = json!("nightly");
        }
        if late_input {
            ask["toolCall"]["title"] = json!("CronList");
        }
        let ask = serde_json::from_value(ask).unwrap();
        let request = tokio::spawn({
            let shared = Arc::clone(&shared);
            async move {
                handle_permission_request(
                    ask,
                    shared.event_tx.clone(),
                    Arc::default(),
                    shared.profile,
                    shared.aoe.handled(),
                    shared.aoe.is_proxied(),
                    &shared.tool_presentations,
                    Some(Arc::clone(&shared.tool_context_cache)),
                    None,
                )
                .await
            }
        });
        let mut transcript = crate::acp::transcript::TranscriptModel::new();
        let (mut starts, mut updates) = (0, 0);
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut waiting_for_update = false;
            for seq in 1.. {
                let Some(SdkEvent::Data(data)) = events.recv().await else {
                    panic!("expected a public event");
                };
                let event = data.event.as_ref();
                starts += usize::from(matches!(event, Event::ToolCallStarted { .. }));
                updates += usize::from(matches!(event, Event::ToolCallUpdated { .. }));
                transcript.apply_event(seq, event);
                if waiting_for_update {
                    if let Some(name) = late_name {
                        assert!(matches!(event, Event::ToolCallUpdated { tool_name, args_preview: None, .. }
                            if tool_name.as_deref() == Some(name)));
                    }
                    break;
                }
                if matches!(event, Event::ApprovalRequested { .. }) {
                    let mut late = json!({"sessionUpdate":"tool_call_update","toolCallId":"c1"});
                    if let Some(name) = late_name {
                        late["name"] = json!(name);
                    } else if late_input {
                        late["rawInput"] = json!({"command":"ls","id":"later"});
                    } else {
                        break;
                    }
                    waiting_for_update = true;
                    apply_tool_update(&shared, late).await;
                }
            }
        })
        .await
        .expect("approval requested");
        request.abort();
        assert_completed_or_cancelled(request.await);
        let tool = transcript
            .rows()
            .iter()
            .find_map(|row| row.tool.as_ref())
            .expect("tool in transcript");
        assert_eq!(tool.parent_tool_call_id.as_deref(), Some(parent));
        assert!(tool.args_preview.contains("ls"));
        assert_eq!((starts, updates), counts);
        if proxied || late_name.is_some() {
            assert_eq!(tool.tool_name.as_deref(), late_name.or(Some("CronDelete")));
            let header = tool.tool_presentation.as_ref().expect("header");
            if late_name == Some("Monitor") {
                assert_eq!(header.primary.as_deref(), Some("CI"));
                assert_eq!(header.chips, ["persistent"]);
                assert_eq!(
                    super::super::tool_context::shell_command(&shared.tool_context_cache, "c1")
                        .as_deref(),
                    Some("echo launch")
                );
            } else if late_input {
                assert!(tool.args_preview.contains("later"));
                assert_eq!(header.label.as_deref(), authored.or(Some("cron schedules")));
            } else if handled.contains(Primitive::ParentToolCall) {
                // The start's title takes precedence over the request's name.
                assert_eq!(header.label.as_deref(), Some("cron schedules"));
            } else {
                // Only the request supplied input, before or after the name.
                assert_eq!(header.primary.as_deref(), Some("nightly"));
            }
        } else {
            assert_eq!(tool.kind, "execute");
        }
    }
}
