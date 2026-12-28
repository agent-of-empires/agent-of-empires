use super::{notifications::now_ms, *};
use crate::acp::{
    acp_client::ProxyFailurePolicy,
    agent_compat::ProxyCompat,
    state::{IntegrationLostReason, StartupErrorDetail},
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
        let _ = actor.task.await;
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

/// A terminal ends the turn that owned it, not whichever turn is live when it
/// is published.
#[tokio::test]
async fn a_late_terminal_never_ends_a_newer_turn() {
    let state = Arc::new(SessionState::default());
    let (event_tx, _events) = mpsc::channel(16);
    let (lifecycle_tx, _lifecycle) = mpsc::channel(16);
    let shared = Shared::new(
        event_tx.into(),
        "late-terminal".into(),
        &crate::acp::agent_profiles::CLAUDE,
        lifecycle_tx,
        state.clone(),
        Arc::new(AtomicBool::new(false)),
        None,
        Arc::new(
            crate::acp::acp_client::session_identity::SessionIngress::new(Some(
                "root".to_string().into(),
            )),
        ),
        None,
        Arc::new(ConnectionState::default()),
        None,
        Default::default(),
    );
    let old = shared.start_turn(now_ms()).await;
    let newer = shared.start_turn(now_ms()).await;
    assert!(shared.terminal_claim.claim());

    state.turns.end(Some(old));
    assert_eq!(state.turns.current(), Some(newer));

    state.turns.end(Some(newer));
    assert_eq!(state.turns.current(), None);
}

/// A turn adopted while a cancel grace is armed stays cancelling, so a repeat
/// named cancel does not resend `session/cancel`.
#[tokio::test]
async fn an_adopted_turn_keeps_the_armed_cancel_grace() {
    let (event_tx, _events) = tokio::sync::mpsc::channel(16);
    let (lifecycle_tx, _lifecycle) = tokio::sync::mpsc::channel(16);
    let state = Arc::<SessionState>::default();
    let shared = Shared::new(
        event_tx.into(),
        "adopted".into(),
        &crate::acp::agent_profiles::CLAUDE,
        lifecycle_tx,
        state.clone(),
        Arc::new(AtomicBool::new(false)),
        None,
        Arc::new(
            crate::acp::acp_client::session_identity::SessionIngress::new(Some(
                "root".to_string().into(),
            )),
        ),
        None,
        Arc::new(ConnectionState::default()),
        None,
        Default::default(),
    );
    *shared.cancel_deadline.lock().unwrap() = Some(crate::acp::acp_client::CancelGrace {
        deadline: tokio::time::Instant::now(),
        turn: shared.terminal_claim.current_turn(),
        scope: None,
    });
    let adopted = shared.start_turn(now_ms()).await;
    assert_eq!(
        state.turns.begin_cancel(Some(adopted)),
        crate::acp::acp_client::CancelClaim::InProgress
    );
    *shared.cancel_deadline.lock().unwrap() = None;
    let fresh = shared.start_turn(now_ms()).await;
    assert_eq!(
        state.turns.begin_cancel(Some(fresh)),
        crate::acp::acp_client::CancelClaim::Proceed
    );
}

struct DirectConnection {
    events: mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    connection: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
    agent_write: SharedWrite,
    _commands: mpsc::Sender<super::super::commands::QueuedClientCmd>,
    _cwd: tempfile::TempDir,
}

impl DirectConnection {
    async fn next_event(&mut self) -> Option<Event> {
        use crate::acp::event_sender::SdkEvent;
        loop {
            match self.events.recv().await? {
                SdkEvent::Data(data) => return Some(Arc::unwrap_or_clone(data.event)),
                SdkEvent::ControlPlaneLoss(loss) => {
                    return Some(Event::AcpConnectionUnavailable {
                        source: loss.observation.source,
                        cause: loss.observation.cause,
                        phase: loss.observation.phase,
                        native_subject: None,
                    });
                }
                SdkEvent::EstablishmentClosed { .. } => {}
            }
        }
    }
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
            let _ = allow.send(());
        })
        .await
        .expect("validated proxy reaches the closed transport");
    }
    let ready = ready_rx.await.expect("initialize handoff resolves");
    (
        ready,
        DirectConnection {
            events,
            connection,
            agent,
            agent_write,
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
    let (ready, mut fake) = spawn_direct_connection("s-limit", "", None, false).await;
    ready.unwrap();

    let update = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": "s-limit", "update": {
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
    write_line(&fake.agent_write, &update.to_string()).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_limit = false;
        while let Some(event) = fake.next_event().await {
            match event {
                Event::RateLimit { info } => {
                    assert_eq!(info.kind, "five_hour");
                    assert_eq!(info.resets_at, None);
                    saw_limit = true;
                }
                Event::Stopped { reason, .. } => {
                    assert!(saw_limit);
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
    fake.agent.abort();
    fake.connection.abort();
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

    for (proxied, claim, parent, counts) in [
        (
            true,
            Some(Primitive::ParentToolCall),
            "proxy-parent",
            (1, 1),
        ),
        (true, Some(Primitive::Wakeup), "request-parent", (1, 1)),
        (false, None, "request-parent", (2, 0)),
    ] {
        let (shared, mut events) = proxy_update();
        let handled: Handled = claim.into_iter().collect();
        shared.aoe.begin_connection(proxied, handled);
        let mut update = json!({"sessionUpdate":"tool_call","toolCallId":"c1","title":"Run"});
        if handled.contains(Primitive::ParentToolCall) {
            update["_meta"] = json!({"aoe":{"v":3,"key":"k1","parent_tool_call":"proxy-parent"}});
        }
        apply_tool_update(&shared, update).await;
        let ask = serde_json::from_value(json!({
            "sessionId":"native",
            "toolCall":{"toolCallId":"c1","kind":"execute","rawInput":{"command":"ls"},"_meta":{"claudeCode":{"parentToolUseId":"request-parent"}}},
            "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}],
        })).unwrap();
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
            for seq in 1.. {
                let Some(SdkEvent::Data(data)) = events.recv().await else {
                    panic!("expected a public event");
                };
                let event = data.event.as_ref();
                let done = matches!(event, Event::ApprovalRequested { .. });
                starts += usize::from(matches!(event, Event::ToolCallStarted { .. }));
                updates += usize::from(matches!(event, Event::ToolCallUpdated { .. }));
                transcript.apply_event(seq, event);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("approval requested");
        request.abort();
        let _ = request.await;
        let tool = transcript
            .rows()
            .iter()
            .find_map(|row| row.tool.as_ref())
            .expect("tool in transcript");
        assert_eq!(tool.parent_tool_call_id.as_deref(), Some(parent));
        assert!(tool.args_preview.contains("ls"));
        assert_eq!((starts, updates), counts);
        if !proxied {
            assert_eq!(tool.kind, "execute");
        }
    }
}

/// A proxy that exits after a valid hello but before the connection is ready
/// is a lost integration; reporting it as a spawn failure would make the
/// supervisor relaunch the session without the proxy.
#[tokio::test]
async fn proxy_lost_between_hello_and_ready_is_integration_lost() {
    let (ready, mut fake) = spawn_direct_connection("s-w", GOOD_HELLO, None, true).await;
    ready.expect("a proxy that passed its hello is not a launch failure");
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = fake.next_event().await {
            events.push(event);
        }
    })
    .await
    .expect("connection ends once the agent closes");
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::IntegrationLost {
                reason: IntegrationLostReason::ProxyExited
            }
        )),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::AcpConnectionUnavailable { .. } | Event::AgentStartupError { .. }
        )),
        "{events:?}"
    );
    fake.connection.await.unwrap();
    fake.agent.abort();
}
