//! The connection task driven against a fake agent over in-memory pipes.

use super::super::pending::{ApprovalResolutionMessage, PendingResolver, PendingResponder};
use super::prompt::{SelectProbe, SELECT_PROBE};
use super::*;
use crate::acp::acp_client::commands::PromptInput;
use crate::acp::acp_client::reset::ResetSessionOutcome;
use crate::acp::acp_client::CancelOutcome;
use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec};
use crate::acp::agent_compat::ProxyCompat;
use crate::acp::approvals::ApprovalDecision;
use crate::acp::approvals::Nonce;
use crate::acp::fs_handler::FsPolicy;
use crate::acp::state::{IntegrationLostReason, StartupErrorDetail, SubagentState, TurnIdentity};
use crate::acp::terminal_handler::TerminalManager;
use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

type SharedWrite = Arc<Mutex<tokio::io::DuplexStream>>;

fn unconditional_cancel() -> (
    ClientCmd,
    oneshot::Receiver<Result<CancelOutcome, AcpError>>,
) {
    cancel_cmd(None)
}

fn cancel_cmd(
    expect: Option<TurnIdentity>,
) -> (
    ClientCmd,
    oneshot::Receiver<Result<CancelOutcome, AcpError>>,
) {
    let (respond_to, outcome) = oneshot::channel();
    (ClientCmd::Cancel { expect, respond_to }, outcome)
}

async fn write_line(w: &SharedWrite, line: &str) {
    let mut guard = w.lock().await;
    guard.write_all(line.as_bytes()).await.unwrap();
    guard.write_all(b"\n").await.unwrap();
    guard.flush().await.unwrap();
}

/// Fairness of the in-flight-prompt select: Cancel must not sit behind the
/// lifecycle arm, which a sustained update stream keeps permanently ready.
/// A fake agent floods updates until `session/cancel` arrives.
#[tokio::test]
async fn cancel_reaches_the_agent_while_notifications_remain_queued() {
    // Repeated contested polls make unbiased selection observable; this is
    // probabilistic mutation coverage, not a guarantee about Tokio's RNG.
    for _ in 0..32 {
        tokio::join!(cancel_under_flood(), cancel_under_flood());
    }
}

/// Fake agent: handshake, then flood updates while the turn runs; end the
/// turn only on `session/cancel`.
async fn fake_agent(
    agent_read: tokio::io::DuplexStream,
    agent_write: SharedWrite,
    flooded: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(agent_read);
    let mut line = String::new();
    let mut prompt_id: Option<serde_json::Value> = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            break;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let id = &msg["id"];
        let reply = match msg.get("method").and_then(|m| m.as_str()) {
            Some("initialize") => Some(format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
            )),
            Some("session/new") => Some(format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-fair"}}}}"#
            )),
            Some("session/prompt") => {
                prompt_id = Some(id.clone());
                flooded.store(true, Ordering::SeqCst);
                None
            }
            Some("session/cancel") => {
                cancelled.store(true, Ordering::SeqCst);
                prompt_id.take().map(|id| {
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"cancelled"}}}}"#
                    )
                })
            }
            _ => None,
        };
        if let Some(reply) = reply {
            write_line(&agent_write, &reply).await;
        }
    }
}

async fn cancel_under_flood() {
    let (daemon_write, agent_read) = tokio::io::duplex(1024 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(1024 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let cancelled = Arc::new(AtomicBool::new(false));
    let flooded = Arc::new(AtomicBool::new(false));

    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let resources = SessionResources {
        fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
        terminals: TerminalManager::new(),
        cwd,
        label: "s-fair".to_string(),
        sandbox: None,
    };
    let (paused_tx, mut paused_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let (winner_tx, winner_rx) = oneshot::channel();
    let probe = std::cell::RefCell::new(SelectProbe {
        gate: Some((paused_tx, resume_rx)),
        armed: false,
        winner: Some(winner_tx),
    });
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: Default::default(),
        claude_home: None,
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources,
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: Arc::default(),
    };
    let connection =
        tokio::spawn(SELECT_PROBE.scope(probe, run_connection_task(transport, params)));
    let agent = tokio::spawn(fake_agent(
        agent_read,
        agent_write.clone(),
        flooded.clone(),
        cancelled.clone(),
    ));
    // The flood runs beside the reader so the agent keeps reading cancel.
    let flood_stop = cancelled.clone();
    let flood = tokio::spawn(async move {
        while !flooded.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let update = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-fair","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"flood"}}}}"#;
        while !flood_stop.load(Ordering::SeqCst) {
            write_line(&agent_write, update).await;
        }
    });

    ready_rx
        .await
        .expect("handshake completes")
        .expect("handshake ok");
    cmd_tx
        .send(ClientCmd::Prompt(PromptInput::from(vec![
            ContentBlock::Text(TextContent::new("hi")),
        ])))
        .await
        .unwrap();

    // Pause with a notification queued, then enqueue Cancel before the next
    // select can poll either receiver.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                ready = &mut paused_rx => { ready.unwrap(); break; }
                event = event_rx.recv() => { event.expect("connection remains open"); }
            }
        }
    })
    .await
    .expect("connection reaches the selection barrier");
    cmd_tx.send(unconditional_cancel().0).await.unwrap();
    resume_tx.send(()).unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let stopped = loop {
        let event = tokio::time::timeout_at(deadline, event_rx.recv())
            .await
            .expect("cancel must be processed under sustained notifications")
            .expect("event channel open");
        if let Event::Stopped { .. } = event {
            break event;
        }
    };
    assert!(
        cancelled.load(Ordering::SeqCst),
        "session/cancel must reach the agent while notifications are queued: {stopped:?}"
    );
    assert!(
        winner_rx.await.unwrap(),
        "Cancel must beat the queued lifecycle notification"
    );

    flood.abort();
    agent.abort();
    connection.abort();
    let _ = tokio::join!(flood, agent, connection);
}

/// A reattach that adopts a turn already running on the runner settles it
/// before the carried prompt behind it is sent, which would supersede it. A
/// new prompt sent meanwhile queues behind the carried one.
#[tokio::test]
async fn a_carried_prompt_waits_for_the_adopted_turn_to_settle() {
    adopted_turn_with_carried_prompt(Scenario::Settle).await;
}

/// A prompt queued behind the adopted turn lives on the shared carrier, so a
/// second restart that takes it leaves nothing for this worker to send.
#[tokio::test]
async fn a_prompt_deferred_during_an_adopted_turn_is_taken_by_a_second_restart() {
    adopted_turn_with_carried_prompt(Scenario::SecondRestart).await;
}

/// `send_prompt` puts a prompt behind the adopted turn on the carrier at
/// acceptance, so a second restart that takes it before the command loop reads
/// the channel still carries it.
#[tokio::test]
async fn a_prompt_accepted_during_an_adopted_turn_is_on_the_carrier_before_the_loop_runs() {
    adopted_turn_with_carried_prompt(Scenario::AcceptedBeforeLoop).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Settle,
    SecondRestart,
    AcceptedBeforeLoop,
}

async fn adopted_turn_with_carried_prompt(scenario: Scenario) {
    let second_restart = scenario != Scenario::Settle;
    use super::super::lifecycle::TerminalClaim;
    use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};

    let tmp = tempfile::tempdir().unwrap();
    let socket = crate::process::worker::control_socket_sibling(&tmp.path().join("s.sock"));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let hello = ControlBody::Hello {
        control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
        session_id: "s-adopted".into(),
    };
    let log = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let (peer_tx, peer_rx) = oneshot::channel();
    let peer = tokio::spawn({
        let log = Arc::clone(&log);
        async move {
            let (peer, _) = listener.accept().await.unwrap();
            let (mut read, write) = tokio::io::split(peer);
            let write = Arc::new(tokio::sync::Mutex::new(write));
            control_protocol::write_frame(&mut *write.lock().await, &hello)
                .await
                .unwrap();
            let _ = peer_tx.send(Arc::clone(&write));
            let mut started = 0;
            while let Some(frame) = control_protocol::read_frame(&mut read).await.unwrap() {
                let reply = match frame {
                    ControlBody::Initialize { .. } => ControlBody::Initialized {
                        result: serde_json::json!({
                            "protocolVersion": 1,
                            "agentCapabilities": {},
                            "_meta": {"aoe": {"proxy": {
                                "plugin_id": "p", "protocol_version": 1, "primitive_schema_version": 3
                            }}},
                        }),
                    },
                    ControlBody::ResumeSession => ControlBody::SessionReady {
                        acp_session_id: "native".into(),
                        result: serde_json::json!({}),
                        adapter_frames: 0,
                    },
                    ControlBody::Prompt { request } => {
                        let text = request["prompt"][0]["text"].as_str().unwrap().to_owned();
                        log.lock().unwrap().push(format!("{text} sent"));
                        let _ = sent_tx.send(());
                        started += 1;
                        ControlBody::PromptStarted {
                            prompt_req_id: started,
                        }
                    }
                    _ => continue,
                };
                control_protocol::write_frame(&mut *write.lock().await, &reply)
                    .await
                    .unwrap();
            }
            let _ = done_rx.await;
        }
    });
    // The runner is mid-turn on the adopted prompt.
    let prompt_in_flight = Arc::new(AtomicBool::new(true));
    let (control, crate_side) = super::super::control::connect_runner_control_v3(
        &socket,
        "s-adopted".into(),
        Arc::new(TerminalClaim::new()),
        prompt_in_flight.clone(),
    )
    .await
    .unwrap();
    let carried = CarriedPrompts::for_test(&["b"]);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(4);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let cwd = tmp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(true)),
        carried_prompts: carried.clone(),
        claude_home: None,
        state: Arc::default(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-adopted".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Resume {
            acp_session_id: "native".into(),
            in_flight_turn: true,
            live_recovery: Some(tokio::time::Instant::now() + Duration::from_secs(30)),
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: Some(proxy_spec(ProxyCompat::default())),
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: Some(RunnerLink {
            control,
            prompt_in_flight,
        }),
        cancellation: tokio_util::sync::CancellationToken::new(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let (read, write) = tokio::io::split(crate_side);
    let transport = ByteStreams::new(write.compat_write(), read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    ready_rx.await.unwrap().expect("handshake ok");
    let write = peer_rx.await.unwrap();
    // The loop has parked on the adopted turn once it serves a command.
    let (flushed_tx, flushed_rx) = oneshot::channel();
    cmd_tx
        .send(ClientCmd::FlushForTest(flushed_tx))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), flushed_rx)
        .await
        .expect("the loop waits for the adopted turn instead of sending the carried prompt")
        .unwrap();
    assert!(log.lock().unwrap().is_empty());
    if scenario == Scenario::AcceptedBeforeLoop {
        // No flush: the command loop has not seen the prompt.
        let (mut client, _events) = crate::acp::acp_client::AcpClient::fake(
            crate::acp::state::AcpSessionId("s-adopted".into()),
            Some(cmd_tx.clone()),
        );
        client.carried_prompts = carried.clone();
        client.send_prompt("c", &[]).await.unwrap();
    } else {
        let queued = CarriedPrompts::for_test(&["c"]);
        let queued = queued.pop_front().unwrap();
        cmd_tx.send(ClientCmd::Prompt(queued)).await.unwrap();
        let (flushed_tx, flushed_rx) = oneshot::channel();
        cmd_tx
            .send(ClientCmd::FlushForTest(flushed_tx))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), flushed_rx)
            .await
            .expect("the loop keeps serving commands")
            .unwrap();
        assert!(
            log.lock().unwrap().is_empty(),
            "a new prompt must not supersede the adopted turn"
        );
    }
    let held = carried.take();
    assert_eq!(
        held.iter().map(PromptInput::text).collect::<Vec<_>>(),
        ["b", "c"]
    );
    assert_eq!(held[1].token, 0);
    if !second_restart {
        carried.extend(held);
    }
    let complete = |id| ControlBody::PromptCompleted {
        prompt_req_id: id,
        outcome: PromptOutcome::Completed {
            stop_reason: Some("end_turn".into()),
        },
    };
    log.lock().unwrap().push("adopted turn completed".into());
    control_protocol::write_frame(&mut *write.lock().await, &complete(7))
        .await
        .unwrap();
    if second_restart {
        let stopped = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Event::Stopped { .. } =
                    event_rx.recv().await.expect("the connection is alive")
                {
                    break;
                }
            }
        })
        .await;
        stopped.expect("the adopted turn ends");
        let (flushed_tx, flushed_rx) = oneshot::channel();
        cmd_tx
            .send(ClientCmd::FlushForTest(flushed_tx))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), flushed_rx)
            .await
            .expect("the loop keeps serving commands")
            .unwrap();
        cmd_tx.send(ClientCmd::Shutdown).await.unwrap();
        connection.await.unwrap();
        let _ = done_tx.send(());
        drop(write);
        peer.abort();
        assert_eq!(*log.lock().unwrap(), ["adopted turn completed"]);
        return;
    }
    tokio::time::timeout(Duration::from_secs(10), sent_rx.recv())
        .await
        .expect("the carried prompt is sent once the adopted turn settles");
    control_protocol::write_frame(&mut *write.lock().await, &complete(1))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), sent_rx.recv())
        .await
        .expect("the queued prompt is sent after the carried one");
    control_protocol::write_frame(&mut *write.lock().await, &complete(2))
        .await
        .unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while events
            .iter()
            .filter(|event| matches!(event, Event::Stopped { .. }))
            .count()
            < 3
        {
            events.push(event_rx.recv().await.expect("the connection is alive"));
        }
    })
    .await
    .expect("all turns end");
    cmd_tx.send(ClientCmd::Shutdown).await.unwrap();
    connection.await.unwrap();
    let _ = done_tx.send(());
    drop(write);
    peer.abort();
    assert_eq!(
        *log.lock().unwrap(),
        ["adopted turn completed", "b sent", "c sent"]
    );
    let stopped: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Stopped { reason, .. } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(stopped, ["prompt_complete"; 3], "{events:?}");
    assert!(carried.is_empty());
}

/// A new adapter process clears the previous process's identity before it can
/// report its own; a reattach to the surviving process keeps it.
#[tokio::test]
async fn auth_status_is_cleared_per_adapter_process() {
    let fresh = || ConnectMode::Fresh {
        stored_acp_session_id: None,
        seed_history_replay: false,
        prior_conversation: false,
        fork_from: None,
    };
    let reattach = ConnectMode::Resume {
        acp_session_id: "s-auth".into(),
        in_flight_turn: false,
        live_recovery: None,
    };
    let cases = [
        ("silent replacement", fresh(), false, vec![false]),
        (
            "replacement that reports early",
            fresh(),
            true,
            vec![false, true],
        ),
        ("reattach to the surviving process", reattach, false, vec![]),
    ];
    for (name, mode, reports, want) in cases {
        assert_eq!(auth_events(mode, reports).await, want, "{name}");
    }
}

/// `AuthStatusUpdated` events up to session commit, as "carries a report".
async fn auth_events(mode: ConnectMode, reports: bool) -> Vec<bool> {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (mut agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (_cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(1);
    let (ready_tx, _ready_rx) = oneshot::channel();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: Default::default(),
        claude_home: None,
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-auth".to_string(),
            sandbox: None,
        },
        mode,
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: Arc::default(),
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    // Reports right after answering `initialize`, the earliest it can.
    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(agent_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &msg["id"];
            let mut out = match msg["method"].as_str() {
                Some("initialize") => vec![format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{"_meta":{{"authStatus":{{}}}}}}}}}}"#
                )],
                Some("session/new") => vec![format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-auth"}}}}"#
                )],
                _ => vec![],
            };
            if reports && msg["method"] == "initialize" {
                out.push(r#"{"jsonrpc":"2.0","method":"_auth/status_update","params":{"authStatus":{"kind":"account","label":"Claude Max"}}}"#.into());
            }
            for line in out {
                agent_write
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });

    let (mut seen, mut committed) = (Vec::new(), false);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !committed || (reports && seen.last() != Some(&true)) {
            match event_rx.recv().await.expect("connection remains open") {
                Event::AuthStatusUpdated { status } => seen.push(status.is_some()),
                Event::AcpSessionAssigned { .. } => committed = true,
                _ => {}
            }
        }
    })
    .await
    .expect("session commits and any report arrives");
    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
    seen
}

/// A connection driven against a fake agent that answers the handshake and, on
/// each `session/prompt`, writes the lines `on_prompt` returns for its request id.
struct FakeConnection {
    event_rx: mpsc::Receiver<Event>,
    cmd_tx: mpsc::Sender<ClientCmd>,
    agent_write: SharedWrite,
    pending_responders: PendingResponders,
    /// Replies the daemon sent to the agent's own requests.
    responses: mpsc::UnboundedReceiver<serde_json::Value>,
    received: Arc<Mutex<Vec<serde_json::Value>>>,
    event_queue: mpsc::WeakSender<Event>,
    connection: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
    /// Values of each `session/set_config_option` the agent received.
    set_options: Arc<Mutex<Vec<String>>>,
    /// `session/cancel` notifications the agent has read.
    cancels: Arc<std::sync::atomic::AtomicUsize>,
    shutdown: tokio_util::sync::CancellationToken,
    state: Arc<SessionState>,
    _cwd: tempfile::TempDir,
}

async fn spawn_fake_connection(
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> FakeConnection {
    spawn_fake_connection_with(session_id, mode, close_after_prompt, None, None, on_prompt).await
}

/// `config_options` is the raw `configOptions` array `session/new` returns.
async fn spawn_fake_connection_with(
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    default_mode: Option<&'static str>,
    config_options: Option<&'static str>,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> FakeConnection {
    let (ready, fake) = spawn_fake_connection_raw(
        session_id,
        mode,
        close_after_prompt,
        "",
        default_mode,
        config_options,
        None,
        on_prompt,
    )
    .await;
    ready.expect("handshake ok");
    fake
}

/// `init_extra` is spliced into the `initialize` result after
/// `agentCapabilities`, e.g. a `_meta` hello.
#[allow(clippy::too_many_arguments)]
async fn spawn_fake_connection_raw(
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    init_extra: &'static str,
    default_mode: Option<&'static str>,
    config_options: Option<&'static str>,
    proxy: Option<ProxySpec>,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> (Result<(), AcpError>, FakeConnection) {
    spawn_fake_connection_inner(
        session_id,
        mode,
        close_after_prompt,
        init_extra,
        default_mode,
        config_options,
        proxy,
        false,
        false,
        on_prompt,
    )
    .await
}

/// With `close_after_init`, the one-slot event channel is full when the
/// post-hello emit runs, so it blocks, and the agent closes its end right after
/// the initialize reply: the transport closes before the connection is ready.
#[allow(clippy::too_many_arguments)]
async fn spawn_fake_connection_inner(
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    init_extra: &'static str,
    default_mode: Option<&'static str>,
    config_options: Option<&'static str>,
    proxy: Option<ProxySpec>,
    close_after_init: bool,
    refuse_reset: bool,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> (Result<(), AcpError>, FakeConnection) {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, event_rx) = mpsc::channel(if close_after_init { 1 } else { 64 });
    let event_queue = event_tx.downgrade();
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(1);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let pending_responders: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
    let (response_tx, responses) = mpsc::unbounded_channel();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let state = Arc::<SessionState>::default();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: Default::default(),
        claude_home: None,
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: pending_responders.clone(),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: session_id.to_string(),
            sandbox: None,
        },
        mode: mode.unwrap_or(ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        }),
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        adapter_compat: proxy.as_ref().and_then(|proxy| proxy.adapter.clone()),
        proxy,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: default_mode.map(str::to_string),
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: state.clone(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        shutdown: shutdown.clone(),
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    let reply_write = agent_write.clone();
    let set_options = Arc::new(Mutex::new(Vec::new()));
    let recorded = set_options.clone();
    let cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cancels_read = cancels.clone();
    let options_json = config_options.unwrap_or("[]");
    let received = Arc::new(Mutex::new(Vec::new()));
    let received_frames = received.clone();
    // (agent side, harness side) of the initialize-reply handshake.
    let (mut close_gate, harness_gate) = if close_after_init {
        let (replied_tx, replied_rx) = oneshot::channel();
        let (go_tx, go_rx) = oneshot::channel::<()>();
        (Some((replied_tx, go_rx)), Some((replied_rx, go_tx)))
    } else {
        (None, None)
    };
    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(agent_read).lines();
        let mut new_sessions = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            received_frames.lock().await.push(msg.clone());
            let id = &msg["id"];
            let replies = match msg["method"].as_str() {
                Some("initialize") => vec![format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}{init_extra}}}}}"#
                )],
                Some("session/new") if refuse_reset && new_sessions > 0 => vec![format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"reset explicitly refused"}}}}"#
                )],
                Some("session/new") => {
                    let native = if new_sessions == 0 {
                        session_id.to_string()
                    } else {
                        format!("{session_id}-reset-{new_sessions}")
                    };
                    new_sessions += 1;
                    vec![format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"{native}","configOptions":{options_json}}}}}"#
                    )]
                }
                Some("session/set_config_option") => {
                    let value = msg["params"]["value"].as_str().unwrap_or_default();
                    recorded.lock().await.push(value.to_string());
                    vec![format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"configOptions":{}}}}}"#,
                        options_json.replace(
                            r#""currentValue":"auto""#,
                            &format!(r#""currentValue":"{value}""#)
                        )
                    )]
                }
                Some("session/prompt") => on_prompt(id),
                Some("session/cancel") => {
                    cancels_read.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                None => {
                    let _ = response_tx.send(msg);
                    continue;
                }
                _ => continue,
            };
            for reply in replies {
                write_line(&reply_write, &reply).await;
            }
            if close_after_prompt && msg["method"] == "session/prompt" {
                reply_write.lock().await.shutdown().await.unwrap();
                return;
            }
            if let Some((replied, go)) = close_gate.take() {
                let _ = replied.send(());
                let _ = go.await;
                let _ = reply_write.lock().await.shutdown().await;
            }
        }
    });
    let mut event_rx = event_rx;
    let mut ready_rx = ready_rx;
    let ready = if let Some((replied, go)) = harness_gate {
        replied.await.expect("agent answers initialize");
        // On the current-thread runtime these yields park the connection in
        // its post-hello emit before the agent closes.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let _ = go.send(());
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        // Frees the blocked emits; the loss event is sent only after ready.
        loop {
            tokio::select! {
                biased;
                ready = &mut ready_rx => break ready,
                _ = event_rx.recv() => {}
            }
        }
    } else {
        (&mut ready_rx).await
    }
    .expect("handshake completes");
    let fake = FakeConnection {
        event_rx,
        cmd_tx,
        agent_write,
        pending_responders,
        event_queue,
        responses,
        received,
        connection,
        agent,
        set_options,
        cancels,
        shutdown,
        state,
        _cwd: temp,
    };
    (ready, fake)
}

/// A limit that ends an agent-initiated turn must end the connection, or the
/// drain loop never drops the worker and the reaper skips it as still running
/// (#4373). The limit is a rejected window, or only the agent's text (#5990).
#[tokio::test]
async fn rate_limit_on_an_agent_initiated_turn_ends_the_connection() {
    let resets_at = crate::time::Timestamp::now().as_unix_secs() + 3600;
    let usage = |meta: &str| {
        format!(
            r#"{{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{{"amount":0.1,"currency":"USD"}}{meta}}}"#
        )
    };
    let limit_text = r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"You've hit your 5-hour limit · resets 10pm (America/New_York)"}}"#;
    // (name, updates, expected RateLimit resets_at and kind)
    let cases = [
        (
            "rejected window",
            vec![usage(&format!(
                r#","_meta":{{"_claude/rateLimit":{{"status":"rejected","rateLimitType":"five_hour","resetsAt":{resets_at}}}}}"#
            ))],
            Some(resets_at),
            "five_hour",
        ),
        (
            "limit text only",
            vec![limit_text.to_string(), usage("")],
            None,
            "rate_limit",
        ),
    ];
    for (name, updates, want_reset, want_kind) in cases {
        let mut fake = spawn_fake_connection("s-limit", None, false, |_| Vec::new()).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                fake.event_rx.recv().await.expect("connection remains open"),
                Event::AcpSessionAssigned { .. }
            ) {}
        })
        .await
        .expect("session commits");

        for update in updates {
            write_line(
                &fake.agent_write,
                &format!(
                    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-limit","update":{update}}}}}"#
                ),
            )
            .await;
        }

        // The idle grace is wall-clock, so the deadline covers it with margin.
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(event) = fake.event_rx.recv().await {
                seen.push(event);
            }
        })
        .await
        .expect("the connection must end after parking, closing the event channel");
        tokio::time::timeout(Duration::from_secs(10), fake.connection)
            .await
            .expect("connection task ends")
            .expect("connection task does not panic");

        let limit = seen.iter().position(|e| {
            matches!(e, Event::RateLimit { info } if info.resets_at.map(|t| t.as_unix_secs()) == want_reset)
        });
        let stopped = seen
            .iter()
            .position(|e| matches!(e, Event::Stopped { reason, .. } if reason == "rate_limited"));
        assert!(
            limit.is_some() && limit < stopped,
            "{name}: RateLimit then Stopped(rate_limited) expected: {seen:?}"
        );
        // The rejected window travels on the event, so a later report for another window of the
        // same account cannot replace this deadline in the account table.
        assert!(
            matches!(&seen[limit.unwrap()], Event::RateLimit { info } if info.kind == want_kind),
            "{name}: the event names its window: {seen:?}"
        );
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

/// A message typed in another Remote Control client arrives as a live
/// `user_message_chunk` with no AoE prompt in flight (#5086). It must show as
/// a user message, and the reply that follows must close through the
/// between-prompt watchdog.
#[tokio::test]
async fn idle_remote_control_message_records_and_returns_to_idle() {
    let mut fake = spawn_fake_connection("s-remote", None, false, |_| Vec::new()).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            fake.event_rx.recv().await.expect("connection remains open"),
            Event::AcpSessionAssigned { .. }
        ) {}
    })
    .await
    .expect("session commits");

    let update = |body: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-remote","update":{body}}}}}"#
        )
    };
    for body in [
        r#"{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"from the app"}}"#,
        r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"on it"}}"#,
        r#"{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":0.1,"currency":"USD"}}"#,
    ] {
        write_line(&fake.agent_write, &update(body)).await;
    }

    // The idle grace is wall-clock, so the deadline covers it with margin.
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = fake.event_rx.recv().await {
            let stopped = matches!(event, Event::Stopped { .. });
            seen.push(event);
            if stopped {
                break;
            }
        }
    })
    .await
    .expect("the agent-initiated turn must reach a terminal Stopped");

    let user = seen.iter().position(|e| {
        matches!(e, Event::UserPromptSent { text, prompt_id: None, .. } if text == "from the app")
    });
    let reply = seen
        .iter()
        .position(|e| matches!(e, Event::AgentMessageChunk { .. }));
    let stopped = seen.iter().position(|e| matches!(e, Event::Stopped { .. }));
    assert!(
        user.is_some() && user < reply && reply < stopped,
        "user message, reply, then Stopped expected: {seen:?}"
    );
    fake.agent.abort();
    let _ = fake.agent.await;
}

const MODE_OPTIONS: &str = r#"[{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"auto","options":[{"value":"auto","name":"Auto"},{"value":"default","name":"Manual"}]}]"#;

/// An adapter that starts in Auto (claude-agent-acp 0.101.0+) keeps it when no
/// default mode is configured; a configured `default` reaches the live mode
/// option and lands as Manual.
#[tokio::test]
async fn default_mode_reaches_the_live_mode_option_only_when_configured() {
    // (default_mode, config values the agent received, mode the daemon last saw)
    let cases: [(Option<&'static str>, &[&str], Option<&str>); 2] = [
        (None, &[], None),
        (Some("default"), &["default"], Some("default")),
    ];
    for (default_mode, want_sets, want_mode) in cases {
        // The connection only dispatches a prompt once session setup, default
        // mode included, is done; `ready_rx` fires before `session/new`.
        let (prompted_tx, mut prompted_rx) = mpsc::unbounded_channel();
        let mut fake = spawn_fake_connection_with(
            "s-mode",
            None,
            false,
            default_mode,
            Some(MODE_OPTIONS),
            move |_| {
                let _ = prompted_tx.send(());
                Vec::new()
            },
        )
        .await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(PromptInput::from(vec![
                ContentBlock::Text(TextContent::new("hi")),
            ])))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), prompted_rx.recv())
            .await
            .expect("session setup must finish and dispatch the prompt")
            .expect("fake agent must receive the prompt");
        let mut last_mode = None;
        while let Ok(event) = fake.event_rx.try_recv() {
            if let Event::ConfigOptionsUpdated { options } = event {
                last_mode = options
                    .iter()
                    .find(|o| o.id == "mode")
                    .map(|o| o.current_value.clone());
            }
        }
        assert_eq!(
            *fake.set_options.lock().await,
            want_sets,
            "{default_mode:?}"
        );
        if let Some(want) = want_mode {
            assert_eq!(last_mode.as_deref(), Some(want), "{default_mode:?}");
        }
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

/// claude-agent-acp 0.101.0+ sends `/compact` itself when a session sits idle,
/// so no aoe prompt owns the turn. aoe must show the compaction and end the
/// turn on its own.
#[tokio::test]
async fn adapter_started_idle_compaction_ends_without_a_prompt() {
    let prompted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_prompt = prompted.clone();
    let mut fake = spawn_fake_connection("s-idle", None, false, move |_| {
        seen_prompt.store(true, std::sync::atomic::Ordering::SeqCst);
        Vec::new()
    })
    .await;

    for update in [
        r#"{"sessionUpdate":"compaction_update","compactionId":"c","status":"in_progress"}"#,
        r#"{"sessionUpdate":"compaction_update","compactionId":"c","status":"completed"}"#,
        r#"{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":0.1,"currency":"USD"}}"#,
    ] {
        write_line(
            &fake.agent_write,
            &format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-idle","update":{update}}}}}"#
            ),
        )
        .await;
    }

    // The idle grace is wall-clock, so the deadline covers it with margin.
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = fake.event_rx.recv().await {
            let stopped = matches!(event, Event::Stopped { .. });
            seen.push(event);
            if stopped {
                break;
            }
        }
    })
    .await
    .expect("the compaction turn must reach a terminal event");

    let started = seen
        .iter()
        .position(|e| matches!(e, Event::ConversationCompactionStarted));
    let completed = seen
        .iter()
        .position(|e| matches!(e, Event::ConversationCompacted));
    let stopped = seen
        .iter()
        .position(|e| matches!(e, Event::Stopped { reason, .. } if reason == "agent_idle"));
    assert!(
        matches!((started, completed, stopped), (Some(a), Some(b), Some(c)) if a < b && b < c),
        "compaction start, completion, then Stopped(agent_idle) expected: {seen:?}"
    );
    assert!(
        !prompted.load(std::sync::atomic::Ordering::SeqCst),
        "no aoe prompt may be in flight"
    );
    fake.agent.abort();
    let _ = fake.agent.await;
}

/// A prompted turn the adapter ends normally after a rejected window parks like
/// the error path; a cancelled turn, an already-past reset, or a window extra
/// usage covers does not.
#[tokio::test]
async fn prompted_turn_ending_on_a_rejected_window_parks() {
    let now = crate::time::Timestamp::now().as_unix_secs();
    for (stop_reason, resets_at, overage, parks) in [
        ("end_turn", now + 3600, "", true),
        ("cancelled", now + 3600, "", false),
        ("end_turn", now - 60, "", false),
        (
            "end_turn",
            now + 3600,
            r#","overageStatus":"rejected","isUsingOverage":false"#,
            true,
        ),
        (
            "end_turn",
            now + 3600,
            r#","overageStatus":"allowed","isUsingOverage":true"#,
            false,
        ),
    ] {
        let update = format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-prompted","update":{{"sessionUpdate":"usage_update","used":10,"size":100,"_meta":{{"_claude/rateLimit":{{"status":"rejected","rateLimitType":"five_hour","resetsAt":{resets_at}{overage}}}}}}}}}}}"#
        );
        let mut fake = spawn_fake_connection("s-prompted", None, false, move |id| {
            vec![
                update.clone(),
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"{stop_reason}"}}}}"#
                ),
            ]
        })
        .await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(PromptInput::from(vec![
                ContentBlock::Text(TextContent::new("hi")),
            ])))
            .await
            .unwrap();

        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = fake.event_rx.recv().await {
                let stopped = matches!(event, Event::Stopped { .. });
                seen.push(event);
                if stopped {
                    break;
                }
            }
        })
        .await
        .expect("the turn must reach a terminal event");
        let limit = seen.iter().position(|e| {
            matches!(e, Event::RateLimit { info } if info.resets_at.map(|t| t.as_unix_secs()) == Some(resets_at))
        });
        let stopped_reason = match seen.last() {
            Some(Event::Stopped { reason, .. }) => reason.as_str(),
            other => panic!("expected a terminal Stopped: {other:?}"),
        };
        if parks {
            assert!(
                limit.is_some(),
                "{stop_reason}: RateLimit expected: {seen:?}"
            );
            assert_eq!(stopped_reason, "rate_limited", "{seen:?}");
            // The connection must end so the reaper can resume it.
            tokio::time::timeout(Duration::from_secs(10), fake.connection)
                .await
                .expect("connection task ends after parking")
                .expect("connection task does not panic");
        } else {
            assert!(
                limit.is_none(),
                "{stop_reason}{overage}: must not park: {seen:?}"
            );
            assert_ne!(stopped_reason, "rate_limited", "{seen:?}");
            fake.connection.abort();
            let _ = fake.connection.await;
        }
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

async fn collect_terminal(fake: &mut FakeConnection) -> Vec<Event> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut events = Vec::new();
        while let Some(event) = fake.event_rx.recv().await {
            let terminal = matches!(event, Event::Stopped { .. });
            events.push(event);
            if terminal {
                return events;
            }
        }
        panic!("connection closed without a turn terminal: {events:?}");
    })
    .await
    .expect("turn reaches a terminal")
}

#[tokio::test]
async fn request_errors_fail_the_turn_without_replacing_the_connection() {
    use crate::session::{ErrorBlockingScope, ErrorEvidenceSource, RuntimeEvidence};
    use std::sync::atomic::AtomicUsize;
    for (message, kind, parks) in [
        ("provider connection failure", "provider_error", false),
        ("invalid credentials", "auth_error", false),
        ("tool failed", "tool_error", false),
        ("unclassified failure", "unknown", false),
        ("limit reached", "rate_limit", true),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let native_calls = calls.clone();
        let mut fake = spawn_fake_connection("s-operation-error", None, false, move |id| {
            if native_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![
                    r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-operation-error","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial work survives"}}}}"#.into(),
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32603, "message": message,
                            "data": {"errorKind": kind, "privateTokenMarker": "must-not-leak"}}
                    }).to_string(),
                ]
            } else {
                vec![serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}
                }).to_string()]
            }
        }).await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        let mut events = collect_terminal(&mut fake).await;
        assert!(events.iter().any(|event| matches!(event, Event::AgentMessageChunk { text, .. } if text == "partial work survives")));
        if parks {
            assert!(events
                .iter()
                .any(|event| matches!(event, Event::RateLimit { .. })));
            assert!(
                matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "rate_limited")
            );
            tokio::time::timeout(Duration::from_secs(10), fake.connection)
                .await
                .unwrap()
                .unwrap();
        } else {
            let failures: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Event::PromptRuntimeError { message, evidence } => Some((message, evidence)),
                    _ => None,
                })
                .collect();
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].0, message);
            let evidence = failures[0].1.expect("classified operation metadata");
            assert_eq!(evidence.source, ErrorEvidenceSource::LocalPromptResult);
            assert_eq!(evidence.runtime, RuntimeEvidence::Unknown);
            assert_eq!(evidence.origin, None);
            assert_eq!(evidence.retryable, None);
            assert_eq!(evidence.blocking_scope, Some(ErrorBlockingScope::Operation));
            assert_eq!(evidence.reported_code, Some(-32603));
            assert!(
                matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_rejected")
            );
            assert!(!fake.connection.is_finished());
            fake.cmd_tx.send(unconditional_cancel().0).await.unwrap();
            fake.cmd_tx
                .send(ClientCmd::Prompt(Vec::new().into()))
                .await
                .unwrap();
            let next = collect_terminal(&mut fake).await;
            assert!(
                matches!(next.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete")
            );
            events.extend(next);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Event::Stopped { .. }))
                    .count(),
                2,
                "late cancel must not add a second terminal to the failed turn"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "only explicit prompts reach the same connection"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Event::AcpSessionAssigned { .. }))
                    .count(),
                1
            );
            assert!(!events.iter().any(|event| matches!(
                event,
                Event::AgentStartupError { .. } | Event::SessionContextReset { .. }
            )));
            fake.connection.abort();
            let _ = fake.connection.await;
        }
        let public = serde_json::to_string(&events).unwrap();
        assert!(!public.contains("privateTokenMarker") && !public.contains("must-not-leak"));
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

#[tokio::test]
async fn transport_and_protocol_failure_remain_fatal_across_turn_ownership() {
    for mode in ["idle", "active", "adopted", "cancelling", "after_error"] {
        let (entered, mut prompts) = mpsc::unbounded_channel();
        let resume = (mode == "adopted").then(|| ConnectMode::Resume {
            acp_session_id: "s-eof".into(),
            in_flight_turn: true,
            live_recovery: None,
        });
        let mut fake = spawn_fake_connection("s-eof", resume, mode == "after_error", move |id| {
            entered.send(()).unwrap();
            if mode == "after_error" {
                vec![serde_json::json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": {"code": -32603, "message": "request failed",
                        "data": {"privateTokenMarker": "must-not-leak"}}
                })
                .to_string()]
            } else {
                Vec::new()
            }
        })
        .await;
        if matches!(mode, "idle" | "adopted") {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !matches!(
                    fake.event_rx.recv().await.expect("startup remains open"),
                    Event::AcpSessionAssigned { .. }
                ) {}
            })
            .await
            .expect("native assignment before EOF");
        } else {
            fake.cmd_tx
                .send(ClientCmd::Prompt(Vec::new().into()))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), prompts.recv())
                .await
                .unwrap()
                .unwrap();
        }
        if mode == "cancelling" {
            fake.cmd_tx.send(unconditional_cancel().0).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while fake.cancels.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("agent received cancellation before EOF");
        }
        if mode != "after_error" {
            fake.agent_write.lock().await.shutdown().await.unwrap();
        }
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), fake.connection)
            .await
            .unwrap_or_else(|error| {
                panic!("{mode}: transport failure did not end its turn ownership: {error}")
            })
            .unwrap();
        while let Some(event) = fake.event_rx.recv().await {
            events.push(event);
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::AgentStartupError { .. })),
            "{mode}: {events:?}"
        );
        if mode == "after_error" {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Event::PromptRuntimeError { .. }))
                    .count(),
                1
            );
            assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped { reason, .. } if reason == "prompt_rejected")).count(), 1);
            assert!(!events.iter().any(
                |event| matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete")
            ));
        } else {
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, Event::PromptRuntimeError { .. })),
                "EOF is not an agent response"
            );
        }
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("privateTokenMarker"));
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

#[tokio::test]
async fn resumed_session_rejection_keeps_its_distinct_terminal() {
    let mut fake = spawn_fake_connection(
        "s-rejected",
        Some(ConnectMode::Resume {
            acp_session_id: "s-rejected".into(),
            in_flight_turn: false,
            live_recovery: None,
        }),
        false,
        |id| {
            vec![serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32603, "message": "unknown session",
                    "data": {"privateTokenMarker": "must-not-leak"}}
            })
            .to_string()]
        },
    )
    .await;
    fake.cmd_tx
        .send(ClientCmd::Prompt(Vec::new().into()))
        .await
        .unwrap();
    let events = collect_terminal(&mut fake).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::SessionContextReset { .. })));
    assert!(
        matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "stored_session_rejected")
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, Event::PromptRuntimeError { .. })));
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("privateTokenMarker"));
    tokio::time::timeout(Duration::from_secs(10), fake.connection)
        .await
        .unwrap()
        .unwrap();
    fake.agent.abort();
    let _ = fake.agent.await;
}

#[tokio::test]
async fn request_failure_keeps_the_pending_permission_responder_usable() {
    use super::super::pending::{
        ApprovalResolutionMessage, ElicitationResolutionMessage, PendingResolver,
    };
    use crate::acp::approvals::ApprovalDecision;
    use crate::acp::elicitations::ElicitationOutcome;
    use crate::acp::state::{AcpSessionId, AcpState, AgentName};
    use agent_client_protocol::v1::schema::{CreateElicitationResponse, ElicitationAction};
    for kind in ["permission", "elicitation"] {
        let (prompt_ids, mut requested) = mpsc::unbounded_channel();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let native_calls = calls.clone();
        let mut fake = spawn_fake_connection("s-permission-error", None, false, move |id| {
            if native_calls.fetch_add(1, Ordering::SeqCst) != 0 {
                return vec![serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}).to_string()];
            }
            prompt_ids.send(id.clone()).unwrap();
            let (method, params) = if kind == "permission" {
                ("session/request_permission", serde_json::json!({
                    "sessionId":"s-permission-error",
                    "toolCall":{"toolCallId":"pending-tool","title":"Wait for user"},
                    "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]
                }))
            } else {
                ("elicitation/create", serde_json::json!({
                    "mode":"form","sessionId":"s-permission-error","message":"Choose",
                    "requestedSchema":{"type":"object","properties":{"answer":{"type":"string"}}}
                }))
            };
            vec![serde_json::json!({"jsonrpc":"2.0","id":"pending-interaction","method":method,"params":params}).to_string()]
        }).await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        let mut events = Vec::new();
        let nonce = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = fake.event_rx.recv().await.expect("connection remains live");
                let nonce = match &event {
                    Event::ApprovalRequested { approval } => Some(approval.nonce.clone()),
                    Event::ElicitationRequested { elicitation } => Some(elicitation.nonce.clone()),
                    _ => None,
                };
                events.push(event);
                if let Some(nonce) = nonce {
                    break nonce;
                }
            }
        })
        .await
        .unwrap_or_else(|error| panic!("{kind}: interaction was not registered: {error}"));
        assert!(fake.pending_responders.lock().await.contains_key(&nonce));
        let id = requested.recv().await.unwrap();
        write_line(
            &fake.agent_write,
            &serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"s-permission-error","update":{
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"progress while user decision is pending"}
                    }
                }
            })
            .to_string(),
        )
        .await;
        write_line(
            &fake.agent_write,
            &serde_json::json!({
                "jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"request failed"}
            })
            .to_string(),
        )
        .await;
        events.extend(collect_terminal(&mut fake).await);
        let progress = events.iter().position(|event| matches!(event,
            Event::AgentMessageChunk { text, .. } if text == "progress while user decision is pending"
        )).expect("pending callback must not block intervening progress");
        let diagnostic = events
            .iter()
            .position(|event| matches!(event, Event::PromptRuntimeError { .. }))
            .unwrap();
        assert!(progress < diagnostic);
        assert!(fake.pending_responders.lock().await.contains_key(&nonce));
        assert!(
            matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_rejected")
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::ApprovalResolved { .. } | Event::ElicitationResolved { .. }
        )));
        let pending = fake
            .pending_responders
            .lock()
            .await
            .remove(&nonce)
            .expect("failure must not clear responders");
        match pending.resolver {
            PendingResolver::Approval(resolver) => resolver
                .send(ApprovalResolutionMessage::Decision {
                    decision: ApprovalDecision::Allow,
                    option_id: Some("allow".into()),
                })
                .unwrap_or_else(|_| panic!("approval callback must remain alive")),
            PendingResolver::Elicitation { resolver, .. } => resolver
                .send(ElicitationResolutionMessage {
                    response: CreateElicitationResponse::new(ElicitationAction::Decline),
                    outcome: ElicitationOutcome::Declined,
                    answers: Vec::new(),
                })
                .unwrap_or_else(|_| panic!("elicitation callback must remain alive")),
        }
        let response = tokio::time::timeout(Duration::from_secs(10), fake.responses.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response["id"], "pending-interaction");
        if kind == "permission" {
            assert_eq!(response["result"]["outcome"]["outcome"], "selected");
            assert_eq!(response["result"]["outcome"]["optionId"], "allow");
        } else {
            assert_eq!(response["result"]["action"], "decline");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = fake.event_rx.recv().await.unwrap();
                let resolved = matches!(&event, Event::ApprovalResolved { nonce: got, .. } | Event::ElicitationResolved { nonce: got, .. } if got == &nonce);
                events.push(event);
                if resolved { break; }
            }
        }).await.unwrap();
        for (session_update, text) in [
            ("agent_thought_chunk", "callback bookkeeping"),
            ("agent_message_chunk", "interaction reply echoed"),
        ] {
            write_line(
                &fake.agent_write,
                &serde_json::json!({
                    "jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"s-permission-error","update":{
                            "sessionUpdate":session_update,"content":{"type":"text","text":text}
                        }
                    }
                })
                .to_string(),
            )
            .await;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = fake.event_rx.recv().await.unwrap();
                assert!(!matches!(event, Event::ThinkingStarted | Event::Stopped { .. }), "post-failure interaction output does not own another main terminal");
                let echoed = matches!(&event, Event::AgentMessageChunk { text, .. } if text == "interaction reply echoed");
                events.push(event);
                if echoed { break; }
            }
        }).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Stopped { .. }))
                .count(),
            1
        );
        let mut state = AcpState::new(
            AcpSessionId("s-permission-error".into()),
            AgentName("gemini".into()),
            None,
        );
        state
            .apply_event(
                1,
                crate::acp::state::test_support::prompt("first explicit request"),
            )
            .unwrap();
        for (index, event) in events.into_iter().enumerate() {
            state.apply_event(index as u64 + 2, event).unwrap();
        }
        assert!(!state.turn_active);
        assert_eq!(
            state.sidebar_phase,
            crate::acp::state::SidebarPhase::PromptFailed
        );
        assert_eq!(state.sidebar_status(), crate::session::Status::Error);
        assert!(state.pending_approvals.is_empty() && state.pending_elicitations.is_empty());
        assert!(!fake.connection.is_finished());
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        let next = collect_terminal(&mut fake).await;
        assert!(
            matches!(next.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        fake.connection.abort();
        let _ = fake.connection.await;
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

#[tokio::test]
async fn request_error_then_eof_survives_public_event_backpressure() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (seen, mut request) = mpsc::channel(1);
        let mut fake = spawn_fake_connection("s-backpressure", None, false, move |id| {
            seen.try_send(id.clone()).expect("one prompt");
            Vec::new()
        }).await;
        fake.cmd_tx.send(ClientCmd::Prompt(PromptInput::from(vec![
            ContentBlock::Text(TextContent::new("retry this input")),
        ]))).await.unwrap();
        let id = request.recv().await.expect("agent received the prompt");
        while !matches!(fake.event_rx.recv().await.expect("turn started before closure"), Event::TurnStarted { .. }) {}
        let queue = fake.event_queue.upgrade().expect("connection owns event queue");
        let slots = {
            let reserve = queue.reserve_many(queue.max_capacity());
            tokio::pin!(reserve);
            loop {
                tokio::select! {
                    result = &mut reserve => break result.expect("queue has room for a terminal"),
                    event = fake.event_rx.recv() => { assert!(event.is_some(), "connection remains open"); }
                }
            }
        };
        let rejection = serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"request failed"}});
        write_line(&fake.agent_write, &rejection.to_string()).await;
        fake.state.terminal_publication_waiting.notified().await;
        fake.agent_write.lock().await.shutdown().await.unwrap();
        fake.state.transport_settlement_waiting.notified().await;
        drop(slots);
        drop(queue);
        let mut order = Vec::new();
        while let Some(event) = fake.event_rx.recv().await {
            match event {
                Event::PromptRuntimeError { .. } => order.push("diagnostic"),
                Event::PromptRejected { text, .. } => {
                    assert_eq!(text, "retry this input");
                    order.push("rejection");
                }
                Event::Stopped { reason, .. } => {
                    assert_eq!(reason, "prompt_rejected");
                    order.push("terminal");
                }
                Event::AgentStartupError { .. } => order.push("closure"),
                _ => {}
            }
        }
        assert_eq!(order, ["diagnostic", "rejection", "terminal", "closure"]);
        fake.connection.await.unwrap();
        fake.agent.abort();
        let _ = fake.agent.await;
    }).await.expect("terminal and EOF must both wait before capacity is released");
}

#[tokio::test]
async fn malformed_json_retains_the_sdk_parse_error_policy_and_live_connection() {
    let mut fake = spawn_fake_connection("s-parse-error", None, false, |id| {
        vec![
            serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})
                .to_string(),
        ]
    })
    .await;
    write_line(&fake.agent_write, "{not valid JSON").await;
    let response = tokio::time::timeout(Duration::from_secs(10), fake.responses.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response["error"]["code"], -32700);
    assert!(
        !fake.connection.is_finished(),
        "SDK replies to malformed input instead of closing transport"
    );
    fake.cmd_tx
        .send(ClientCmd::Prompt(Vec::new().into()))
        .await
        .unwrap();
    let events = collect_terminal(&mut fake).await;
    assert!(
        matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete")
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::AgentStartupError { .. } | Event::PromptRuntimeError { .. }
    )));
    fake.connection.abort();
    let _ = fake.connection.await;
    fake.agent.abort();
    let _ = fake.agent.await;
}

fn pending_interaction_line(kind: &str, session_id: &str) -> String {
    let (method, params) = if kind == "permission" {
        (
            "session/request_permission",
            serde_json::json!({
                "sessionId":session_id,
                "toolCall":{"toolCallId":"pending-tool","title":"Wait for user"},
                "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]
            }),
        )
    } else {
        (
            "elicitation/create",
            serde_json::json!({
                "mode":"form","sessionId":session_id,"message":"Choose",
                "requestedSchema":{"type":"object","properties":{"answer":{"type":"string"}}}
            }),
        )
    };
    serde_json::json!({"jsonrpc":"2.0","id":"pending-interaction","method":method,"params":params})
        .to_string()
}

async fn collect_connection_events_until(
    fake: &mut FakeConnection,
    observed: &mut Vec<Event>,
    done: impl Fn(&Event) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = fake.event_rx.recv().await.expect("connection remains live");
            let complete = done(&event);
            observed.push(event);
            if complete {
                return;
            }
        }
    })
    .await
    .expect("expected connection event arrives within the existing bound");
}

async fn registered_interaction(fake: &mut FakeConnection, observed: &mut Vec<Event>) -> Nonce {
    collect_connection_events_until(fake, observed, |event| {
        matches!(
            event,
            Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. }
        )
    })
    .await;
    let nonce = match observed.last().unwrap() {
        Event::ApprovalRequested { approval } => approval.nonce.clone(),
        Event::ElicitationRequested { elicitation } => elicitation.nonce.clone(),
        _ => unreachable!(),
    };
    assert!(fake.pending_responders.lock().await.contains_key(&nonce));
    nonce
}

async fn resolve_registered_interaction(fake: &FakeConnection, nonce: &Nonce) {
    use super::super::pending::{
        ApprovalResolutionMessage, ElicitationResolutionMessage, PendingResolver,
    };
    use crate::acp::{approvals::ApprovalDecision, elicitations::ElicitationOutcome};
    use agent_client_protocol::v1::schema::{CreateElicitationResponse, ElicitationAction};
    let pending = fake
        .pending_responders
        .lock()
        .await
        .remove(nonce)
        .expect("responder remains registered");
    match pending.resolver {
        PendingResolver::Approval(resolver) => resolver
            .send(ApprovalResolutionMessage::Decision {
                decision: ApprovalDecision::Allow,
                option_id: Some("allow".into()),
            })
            .unwrap_or_else(|_| panic!("approval callback must remain alive")),
        PendingResolver::Elicitation { resolver, .. } => resolver
            .send(ElicitationResolutionMessage {
                response: CreateElicitationResponse::new(ElicitationAction::Decline),
                outcome: ElicitationOutcome::Declined,
                answers: Vec::new(),
            })
            .unwrap_or_else(|_| panic!("elicitation callback must remain alive")),
    }
}

#[tokio::test]
async fn parked_callback_refuses_clear_until_a_new_explicit_reset() {
    use crate::acp::elicitations::ElicitationOutcome;
    let update = |session_id: &str, text: &str| {
        serde_json::json!({
            "jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":session_id,"update":{
                    "sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":text}
                }
            }
        })
        .to_string()
    };
    let boundary = |event: &Event| match event {
        Event::SessionCleared
        | Event::SessionContextReset { .. }
        | Event::AcpSessionAssigned { .. } => true,
        Event::Stopped { reason, .. } => reason == "session_reset",
        _ => false,
    };
    for kind in ["permission", "elicitation"] {
        let mut fake = spawn_fake_connection("s-pending-reset", None, false, |id| {
            vec![serde_json::json!({
                "jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}
            })
            .to_string()]
        })
        .await;
        let mut observed = Vec::new();
        collect_connection_events_until(&mut fake, &mut observed, |event| {
            matches!(event, Event::AcpSessionAssigned { acp_session_id } if acp_session_id == "s-pending-reset")
        }).await;
        let initial_end = observed.len();
        assert_eq!(
            fake.received
                .lock()
                .await
                .iter()
                .filter(|frame| frame["method"] == "session/new")
                .count(),
            1
        );
        write_line(
            &fake.agent_write,
            &pending_interaction_line(kind, "s-pending-reset"),
        )
        .await;
        let nonce = registered_interaction(&mut fake, &mut observed).await;
        write_line(
            &fake.agent_write,
            &update("s-pending-reset", "unanswered before refusal"),
        )
        .await;
        collect_connection_events_until(&mut fake, &mut observed, |event| {
            matches!(event, Event::AgentMessageChunk { text, .. } if text == "unanswered before refusal")
        }).await;
        let (respond_to, response) = oneshot::channel();
        fake.cmd_tx
            .send(ClientCmd::ResetSession {
                text: "/clear".into(),
                deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                respond_to,
            })
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), response).await.unwrap().unwrap(),
            ResetSessionOutcome::Failed { message } if message.contains("resolve it before clearing the conversation")
        ));
        assert!(fake.pending_responders.lock().await.contains_key(&nonce));
        write_line(
            &fake.agent_write,
            &update("s-pending-reset", "unanswered after refusal"),
        )
        .await;
        collect_connection_events_until(&mut fake, &mut observed, |event| {
            matches!(event, Event::AgentMessageChunk { text, .. } if text == "unanswered after refusal")
        }).await;
        assert!(
            !observed[initial_end..].iter().any(&boundary),
            "{kind}: {observed:?}"
        );
        assert!(fake.pending_responders.lock().await.contains_key(&nonce));
        assert!(!fake.received.lock().await.iter().any(|frame| {
            frame.get("method").is_none() && frame["id"] == "pending-interaction"
        }));
        resolve_registered_interaction(&fake, &nonce).await;
        let reply = tokio::time::timeout(Duration::from_secs(10), fake.responses.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["id"], "pending-interaction");
        assert!(reply.get("error").is_none(), "{reply:?}");
        if kind == "permission" {
            assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
            assert_eq!(reply["result"]["outcome"]["optionId"], "allow");
        } else {
            assert_eq!(reply["result"]["action"], "decline");
        }
        collect_connection_events_until(&mut fake, &mut observed, |event| match event {
            Event::ApprovalResolved {
                nonce: actual,
                decision: ApprovalDecision::Allow,
            } => kind == "permission" && actual == &nonce,
            Event::ElicitationResolved {
                nonce: actual,
                outcome: ElicitationOutcome::Declined,
                ..
            } => kind == "elicitation" && actual == &nonce,
            _ => false,
        })
        .await;
        let (done, flushed) = oneshot::channel();
        fake.cmd_tx
            .send(ClientCmd::FlushForTest(done))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), flushed)
            .await
            .unwrap()
            .unwrap();
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        collect_connection_events_until(
            &mut fake,
            &mut observed,
            |event| matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete"),
        )
        .await;
        assert!(
            !observed[initial_end..].iter().any(&boundary),
            "{kind}: {observed:?}"
        );
        {
            let received = fake.received.lock().await;
            assert_eq!(
                received
                    .iter()
                    .filter(|frame| frame["method"] == "session/new")
                    .count(),
                1
            );
            assert!(received
                .iter()
                .filter(|frame| frame["method"] == "session/prompt")
                .map(|frame| frame["params"]["sessionId"].as_str().unwrap())
                .eq(["s-pending-reset"]));
        }
        let (respond_to, response) = oneshot::channel();
        fake.cmd_tx
            .send(ClientCmd::ResetSession {
                text: "/clear".into(),
                deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                respond_to,
            })
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), response).await.unwrap().unwrap(),
            ResetSessionOutcome::Reset { new_acp_session_id } if new_acp_session_id == "s-pending-reset-reset-1"
        ));
        collect_connection_events_until(
            &mut fake,
            &mut observed,
            |event| matches!(event, Event::Stopped { reason, .. } if reason == "session_reset"),
        )
        .await;
        write_line(
            &fake.agent_write,
            &update("s-pending-reset", "stale after explicit reset"),
        )
        .await;
        write_line(
            &fake.agent_write,
            &update("s-pending-reset-reset-1", "fresh after explicit reset"),
        )
        .await;
        collect_connection_events_until(&mut fake, &mut observed, |event| {
            matches!(event, Event::AgentMessageChunk { text, .. } if text == "fresh after explicit reset")
        }).await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        collect_connection_events_until(
            &mut fake,
            &mut observed,
            |event| matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete"),
        )
        .await;
        assert!(!observed.iter().any(|event| {
            matches!(event, Event::AgentMessageChunk { text, .. } if text == "stale after explicit reset")
        }));
        assert!(
            observed[initial_end..]
                .iter()
                .filter_map(|event| match event {
                    Event::SessionCleared => Some(0),
                    Event::SessionContextReset { .. } => Some(1),
                    Event::AcpSessionAssigned { .. } => Some(2),
                    Event::Stopped { reason, .. } if reason == "session_reset" => Some(3),
                    _ => None,
                })
                .eq([0, 1, 2, 3]),
            "{kind}: {observed:?}"
        );
        assert!(observed[initial_end..].iter().any(|event| {
            matches!(event, Event::AcpSessionAssigned { acp_session_id } if acp_session_id == "s-pending-reset-reset-1")
        }));
        assert_eq!(
            observed[initial_end..]
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Event::ApprovalRequested { .. } | Event::ElicitationRequested { .. }
                    )
                })
                .count(),
            1
        );
        {
            let received = fake.received.lock().await;
            assert_eq!(
                received
                    .iter()
                    .filter(|frame| frame["method"] == "session/new")
                    .count(),
                2
            );
            assert!(received
                .iter()
                .filter(|frame| frame["method"] == "session/prompt")
                .map(|frame| frame["params"]["sessionId"].as_str().unwrap())
                .eq(["s-pending-reset", "s-pending-reset-reset-1"]));
        }
        fake.connection.abort();
        let _ = fake.connection.await;
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

#[tokio::test]
async fn transport_eof_cancels_unanswered_callbacks_after_intervening_progress() {
    use super::super::pending::PendingResolver;
    for kind in ["permission", "elicitation"] {
        let mut fake = spawn_fake_connection("s-pending-eof", None, false, move |_| {
            vec![pending_interaction_line(kind, "s-pending-eof")]
        })
        .await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(Vec::new().into()))
            .await
            .unwrap();
        let nonce = registered_interaction(&mut fake, &mut Vec::new()).await;
        write_line(&fake.agent_write, &serde_json::json!({
            "jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"s-pending-eof","update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"progress before EOF"}
                }
            }
        }).to_string()).await;
        fake.agent_write.lock().await.shutdown().await.unwrap();
        let events = tokio::time::timeout(Duration::from_secs(10), async {
            let mut events = Vec::new();
            while let Some(event) = fake.event_rx.recv().await {
                events.push(event);
            }
            events
        })
        .await
        .unwrap_or_else(|error| panic!("{kind}: unanswered callback blocked EOF: {error}"));
        tokio::time::timeout(Duration::from_secs(10), &mut fake.connection)
            .await
            .unwrap()
            .unwrap();
        assert!(events.iter().any(|event| matches!(event, Event::AgentMessageChunk { text, .. } if text == "progress before EOF")));
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::AgentStartupError { .. })));
        assert!(!events.iter().any(
            |event| matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete")
        ));
        let pending = fake.pending_responders.lock().await;
        if let Some(pending) = pending.get(&nonce) {
            assert!(
                match &pending.resolver {
                    PendingResolver::Approval(resolver) => resolver.is_closed(),
                    PendingResolver::Elicitation { resolver, .. } => resolver.is_closed(),
                },
                "fatal closure cancels the SDK-owned callback"
            );
        }
        drop(pending);
        fake.agent.abort();
        let _ = fake.agent.await;
    }
}

/// Sends one prompt and returns the events before its `Stopped`, and its reason.
async fn prompt_turn(fake: &mut FakeConnection, text: &str) -> (Vec<Event>, String) {
    fake.cmd_tx
        .send(ClientCmd::Prompt(PromptInput::from(vec![
            ContentBlock::Text(TextContent::new(text)),
        ])))
        .await
        .unwrap();
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::Stopped { reason, .. } => return (seen, reason),
                event => seen.push(event),
            }
        }
    })
    .await
    .expect("the turn must reach a terminal event")
}

/// An agent that answers `session/prompt` with an error ends only that turn:
/// the error and the prompt text come back, and the connection takes the next
/// prompt (#5662).
#[tokio::test]
async fn rejected_prompt_keeps_the_connection_and_returns_the_text() {
    let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = prompts.clone();
    let mut fake = spawn_fake_connection("s-rejected", None, false, move |id| {
        vec![if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"a turn is already running"}}}}"#
            )
        } else {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#)
        }]
    })
    .await;

    let (seen, reason) = prompt_turn(&mut fake, "retry me").await;
    assert_eq!(reason, "prompt_rejected", "{seen:?}");
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::PromptRuntimeError { message, .. } if message.contains("a turn is already running")
        )),
        "the agent's error must surface on the turn: {seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::PromptRejected { text, .. } if text == "retry me"
        )),
        "the prompt text must come back for a retry: {seen:?}"
    );

    let (seen, reason) = prompt_turn(&mut fake, "again").await;
    assert_eq!(reason, "prompt_complete");
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::PromptRuntimeError { .. } | Event::PromptRejected { .. }
        )),
        "{seen:?}"
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 2);
    assert!(!fake.connection.is_finished());
    fake.connection.abort();
    fake.agent.abort();
    let _ = fake.agent.await;
}

/// Cancels the agent has read so far. The agent reads in order, so a config
/// write sent after the cancels is read only once every earlier one is counted.
async fn cancels_read(fake: &FakeConnection) -> usize {
    let value = format!("probe-{}", fake.set_options.lock().await.len());
    fake.cmd_tx
        .send(ClientCmd::SetConfigOption {
            config_id: "probe".into(),
            value: value.clone(),
            remember: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fake.set_options.lock().await.contains(&value) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the agent reads the probe");
    fake.cancels.load(Ordering::SeqCst)
}

/// Sends a prompt and returns the identity its `TurnStarted` announced.
async fn start_turn(fake: &mut FakeConnection) -> TurnIdentity {
    fake.cmd_tx
        .send(ClientCmd::Prompt(PromptInput::from(vec![
            ContentBlock::Text(TextContent::new("work")),
        ])))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::TurnStarted {
                generation,
                ordinal,
            } = fake.event_rx.recv().await.expect("connection remains open")
            {
                return TurnIdentity {
                    generation,
                    ordinal,
                };
            }
        }
    })
    .await
    .expect("the turn announces itself")
}

async fn cancel_outcome(fake: &FakeConnection, expect: Option<TurnIdentity>) -> CancelOutcome {
    let (cmd, outcome) = cancel_cmd(expect);
    fake.cmd_tx.send(cmd).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), outcome)
        .await
        .expect("the cancel is answered")
        .expect("the connection answers")
        .expect("the cancel is not a write failure")
}

fn queued_events(fake: &mut FakeConnection) -> Vec<Event> {
    std::iter::from_fn(|| fake.event_rx.try_recv().ok()).collect()
}

fn cancel_requests(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, Event::CancelRequested { .. }))
        .count()
}

/// Events a cancel leaves behind, whether it asked or ended the turn.
fn cancel_traces(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, Event::CancelRequested { .. } | Event::Stopped { .. }))
        .count()
}

/// A cancel naming another turn is refused where it would execute: the agent
/// hears nothing and the log gains nothing.
#[tokio::test]
async fn a_cancel_naming_another_turn_changes_nothing() {
    let mut fake = spawn_fake_connection("s-stale", None, false, |_| Vec::new()).await;
    let live = start_turn(&mut fake).await;
    let other = TurnIdentity {
        ordinal: live.ordinal + 1,
        ..live
    };

    assert_eq!(
        cancel_outcome(&fake, Some(other)).await,
        CancelOutcome::Stale
    );
    assert_eq!(cancel_traces(&queued_events(&mut fake)), 0);
    assert_eq!(cancels_read(&fake).await, 0);

    fake.connection.abort();
    fake.agent.abort();
}

/// The first matching cancel acts; a repeat reports the cancel in progress
/// without a second request or a second `session/cancel`. An unconditional
/// cancel still resends.
#[tokio::test]
async fn a_repeated_matching_cancel_is_reported_and_not_resent() {
    let mut fake = spawn_fake_connection("s-repeat", None, false, |_| Vec::new()).await;
    let live = start_turn(&mut fake).await;

    assert_eq!(
        cancel_outcome(&fake, Some(live)).await,
        CancelOutcome::Requested
    );
    assert_eq!(cancel_requests(&queued_events(&mut fake)), 1);
    assert_eq!(cancels_read(&fake).await, 1);

    assert_eq!(
        cancel_outcome(&fake, Some(live)).await,
        CancelOutcome::Cancelling
    );
    assert_eq!(cancel_traces(&queued_events(&mut fake)), 0);
    assert_eq!(cancels_read(&fake).await, 1);

    assert_eq!(cancel_outcome(&fake, None).await, CancelOutcome::Requested);
    assert_eq!(cancels_read(&fake).await, 2);

    fake.connection.abort();
    fake.agent.abort();
}

/// With no turn, a conditional cancel is stale and emits nothing, where the
/// unconditional one still ends the UI's turn with a synthetic `Stopped`.
#[tokio::test]
async fn an_idle_cancel_is_stale_only_when_conditional() {
    let mut fake = spawn_fake_connection("s-idle", None, false, |_| Vec::new()).await;
    let nobody = TurnIdentity {
        generation: 0,
        ordinal: 1,
    };

    assert_eq!(
        cancel_outcome(&fake, Some(nobody)).await,
        CancelOutcome::Stale
    );
    assert_eq!(cancel_traces(&queued_events(&mut fake)), 0);
    assert_eq!(cancels_read(&fake).await, 0);

    assert_eq!(
        cancel_outcome(&fake, None).await,
        CancelOutcome::CancelledIdle
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            fake.event_rx.recv().await.expect("connection remains open"),
            Event::Stopped { reason, .. } if reason == "cancelled"
        ) {}
    })
    .await
    .expect("the idle cancel publishes a terminal");

    fake.connection.abort();
    fake.agent.abort();
}

/// A cancel naming a live agent-initiated turn after its terminal was claimed
/// but before the tracker saw it end is stale: it neither reaches the agent nor
/// adds a second terminal through the idle path.
#[tokio::test]
async fn a_cancel_after_the_terminal_was_claimed_is_stale() {
    let mut fake = spawn_fake_connection("s-claimed", None, false, |_| Vec::new()).await;
    write_line(
        &fake.agent_write,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-claimed","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"on it"}}}}"#,
    )
    .await;
    let live = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::TurnStarted {
                generation,
                ordinal,
            } = fake.event_rx.recv().await.expect("connection remains open")
            {
                return TurnIdentity {
                    generation,
                    ordinal,
                };
            }
        }
    })
    .await
    .expect("agent traffic opens a turn");
    assert!(fake.state.terminal_claim.claim());
    let _ = queued_events(&mut fake);

    assert_eq!(
        cancel_outcome(&fake, Some(live)).await,
        CancelOutcome::Stale
    );
    assert_eq!(cancel_traces(&queued_events(&mut fake)), 0);
    assert_eq!(cancels_read(&fake).await, 0);

    fake.connection.abort();
    fake.agent.abort();
}

/// A terminal ends the turn that owned it, not whichever turn is live when it
/// is published.
#[tokio::test]
async fn a_late_terminal_never_ends_a_newer_turn() {
    let state = Arc::new(SessionState::default());
    let (event_tx, _events) = mpsc::channel(16);
    let (lifecycle_tx, _lifecycle) = mpsc::channel(16);
    let shared = Shared::new(
        event_tx,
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
        Arc::new(PreAssignment::new(false)),
    );
    let old = shared.start_turn().await;
    let newer = shared.start_turn().await;

    shared
        .publish_terminal(Some(old), "agent_idle".into(), Vec::new())
        .await;
    assert_eq!(state.turns.current(), Some(newer));

    shared
        .publish_terminal(Some(newer), "agent_idle".into(), Vec::new())
        .await;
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
        event_tx,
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
        Arc::new(PreAssignment::new(false)),
    );
    *shared.cancel_deadline.lock().unwrap() = Some(tokio::time::Instant::now());
    let adopted = shared.start_turn().await;
    assert_eq!(
        state.turns.begin_cancel(Some(adopted)),
        crate::acp::acp_client::CancelClaim::InProgress
    );
    *shared.cancel_deadline.lock().unwrap() = None;
    let fresh = shared.start_turn().await;
    assert_eq!(
        state.turns.begin_cancel(Some(fresh)),
        crate::acp::acp_client::CancelClaim::Proceed
    );
}

/// A finished turn no longer answers to its identity.
#[tokio::test]
async fn a_finished_turn_is_stale() {
    let mut fake = spawn_fake_connection("s-done", None, false, |id| {
        vec![format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#
        )]
    })
    .await;
    let live = start_turn(&mut fake).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            fake.event_rx.recv().await.expect("connection remains open"),
            Event::Stopped { .. }
        ) {}
    })
    .await
    .expect("the turn ends");

    assert_eq!(
        cancel_outcome(&fake, Some(live)).await,
        CancelOutcome::Stale
    );
    assert_eq!(cancel_traces(&queued_events(&mut fake)), 0);
    assert_eq!(cancels_read(&fake).await, 0);

    fake.connection.abort();
    fake.agent.abort();
}

/// A child cancel reaches the agent addressed to the child and only when the
/// child announced `cancel`; the root turn's cancel stays a separate command.
#[tokio::test]
async fn child_cancel_targets_the_child_and_requires_the_capability() {
    let (daemon_write, agent_read) = tokio::io::duplex(1024 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(1024 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let cancels = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let agent = tokio::spawn({
        let (agent_write, cancels) = (agent_write.clone(), cancels.clone());
        async move {
            let mut reader = BufReader::new(agent_read);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                let id = &msg["id"];
                match msg.get("method").and_then(|m| m.as_str()) {
                    Some("initialize") => {
                        write_line(&agent_write, &format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                        )).await;
                    }
                    Some("session/new") => {
                        write_line(
                            &agent_write,
                            &format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"root"}}}}"#
                            ),
                        )
                        .await;
                        for (child, caps) in
                            [("c-yes", r#","capabilities":{"cancel":{}}"#), ("c-no", "")]
                        {
                            write_line(&agent_write, &format!(
                                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"root","update":{{"sessionUpdate":"subagent_update","sessionId":"{child}","state":{{"state":"running"}}{caps}}}}}}}"#
                            )).await;
                        }
                    }
                    Some("session/cancel") => cancels
                        .lock()
                        .unwrap()
                        .push(msg["params"]["sessionId"].as_str().unwrap().to_string()),
                    _ => {}
                }
            }
        }
    });

    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: Default::default(),
        claude_home: None,
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "root".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::CLAUDE,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_mode: None,
        default_model_config: Default::default(),
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: Arc::default(),
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    ready_rx.await.unwrap().expect("handshake ok");

    // Both announcements are observed before any cancel is sent.
    let mut announced = 0;
    tokio::time::timeout(Duration::from_secs(30), async {
        while announced < 2 {
            if let Some(Event::SubagentUpdated { .. }) = event_rx.recv().await {
                announced += 1;
            }
        }
    })
    .await
    .expect("both subagents announced");

    let mut sent = Vec::new();
    for child in ["c-yes", "c-no", "unknown"] {
        let (respond_to, answer) = oneshot::channel();
        cmd_tx
            .send(ClientCmd::CancelChild {
                session_id: child.to_string(),
                respond_to,
            })
            .await
            .unwrap();
        sent.push(answer.await.unwrap());
    }
    assert_eq!(sent, [true, false, false]);

    // The root cancel is a sentinel: the agent reads in order, so everything
    // sent before it has been recorded once it shows up.
    cmd_tx.send(unconditional_cancel().0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !cancels.lock().unwrap().contains(&"root".to_string()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("root cancel reaches the agent");
    assert_eq!(*cancels.lock().unwrap(), ["c-yes", "root"]);

    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

#[tokio::test]
async fn agent_update_after_failed_reset_starts_a_new_turn() {
    const SESSION_ID: &str = "s-reset-autonomous";

    async fn agent_update(fake: &mut FakeConnection, text: &str) -> Option<TurnIdentity> {
        let update = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": SESSION_ID,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text },
                },
            },
        });
        write_line(&fake.agent_write, &update.to_string()).await;

        let mut started = None;
        loop {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::TurnStarted {
                    generation,
                    ordinal,
                } => {
                    started = Some(TurnIdentity {
                        generation,
                        ordinal,
                    });
                }
                Event::AgentMessageChunk { text: chunk, .. } if chunk == text => return started,
                _ => {}
            }
        }
    }

    let (ready, mut fake) = spawn_fake_connection_inner(
        SESSION_ID,
        None,
        false,
        "",
        None,
        None,
        None,
        false,
        true,
        |_| panic!("unexpected prompt"),
    )
    .await;
    ready.expect("handshake ok");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    tokio::time::timeout_at(deadline, async {
        while !matches!(
            fake.event_rx.recv().await.expect("connection remains open"),
            Event::AcpSessionAssigned { .. }
        ) {}
        let old = agent_update(&mut fake, "original work")
            .await
            .expect("the first agent update starts a turn");
        assert_eq!(fake.state.turns.current(), Some(old));

        let (respond_to, outcome) = oneshot::channel();
        fake.cmd_tx
            .send(ClientCmd::ResetSession {
                text: "/clear".into(),
                deadline,
                respond_to,
            })
            .await
            .unwrap();
        assert!(matches!(
            outcome.await.unwrap(),
            ResetSessionOutcome::Failed { .. }
        ));
        let mut reset_evidence = None;
        loop {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::PromptRuntimeError { evidence, .. } => reset_evidence = evidence,
                Event::Stopped { reason, .. } if reason == "session_reset_failed" => break,
                _ => {}
            }
        }
        let evidence = reset_evidence.expect("reset evidence precedes its terminal");
        assert_eq!(
            evidence.operation,
            crate::session::ErrorOperation::ContextReset
        );
        assert_eq!(
            evidence.source,
            crate::session::ErrorEvidenceSource::LocalPromptResult
        );
        assert_eq!(fake.state.turns.current(), None);

        let newer = agent_update(&mut fake, "continued work")
            .await
            .expect("the first agent update after a failed reset publishes TurnStarted");
        assert_ne!(newer, old);
        assert_eq!(fake.state.turns.current(), Some(newer));
    })
    .await
    .expect("failed reset and both agent updates are processed");

    fake.agent.abort();
    fake.connection.abort();
    let _ = tokio::join!(fake.agent, fake.connection);
}

/// A reset is refused while a child runs, since it would orphan the child's
/// routes, and goes through once the child reports idle.
#[tokio::test]
async fn reset_waits_for_a_running_subagent() {
    let (daemon_write, agent_read) = tokio::io::duplex(1024 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(1024 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let new_sessions = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let agent = tokio::spawn({
        let (agent_write, new_sessions) = (agent_write.clone(), new_sessions.clone());
        async move {
            let mut reader = BufReader::new(agent_read);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                let id = &msg["id"];
                match msg.get("method").and_then(|m| m.as_str()) {
                    Some("initialize") => {
                        write_line(&agent_write, &format!(
                            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                        )).await;
                    }
                    Some("session/new") => {
                        let n = new_sessions.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        write_line(
                            &agent_write,
                            &format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"root-{n}"}}}}"#
                            ),
                        )
                        .await;
                        if n == 1 {
                            write_line(&agent_write, r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root-1","update":{"sessionUpdate":"subagent_update","sessionId":"child","state":{"state":"running"}}}}"#).await;
                        }
                    }
                    Some("session/prompt") => {
                        write_line(&agent_write, r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root-1","update":{"sessionUpdate":"subagent_update","sessionId":"child","state":{"state":"idle","stopReason":"end_turn"}}}}"#).await;
                        write_line(
                            &agent_write,
                            &format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#
                            ),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        }
    });

    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: Default::default(),
        claude_home: None,
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "root".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::CLAUDE,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_mode: None,
        default_model_config: Default::default(),
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: Arc::default(),
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    ready_rx.await.unwrap().expect("handshake ok");
    next_child_event(&mut event_rx, "child").await;

    let reset = |cmd_tx: mpsc::Sender<ClientCmd>| async move {
        let (respond_to, answer) = oneshot::channel();
        cmd_tx
            .send(ClientCmd::ResetSession {
                text: "/clear".into(),
                deadline: tokio::time::Instant::now() + Duration::from_secs(30),
                respond_to,
            })
            .await
            .unwrap();
        answer.await.unwrap()
    };

    match reset(cmd_tx.clone()).await {
        ResetSessionOutcome::Failed { message } => {
            assert!(message.contains("subagent is still running"), "{message}");
        }
        other => panic!("reset must be refused: {other:?}"),
    }
    assert_eq!(new_sessions.load(std::sync::atomic::Ordering::SeqCst), 1);

    // The agent reports the child idle before it ends the turn.
    cmd_tx
        .send(ClientCmd::Prompt(PromptInput::from(vec![
            ContentBlock::Text(TextContent::new("go")),
        ])))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        let (mut idle, mut stopped) = (false, false);
        while !(idle && stopped) {
            match event_rx.recv().await.expect("connection remains open") {
                Event::SubagentUpdated { subagent, .. } => {
                    idle |= subagent.state == SubagentState::Idle
                }
                Event::Stopped { .. } => stopped = true,
                _ => {}
            }
        }
    })
    .await
    .expect("child idle and turn stopped");

    assert!(matches!(
        reset(cmd_tx.clone()).await,
        ResetSessionOutcome::Reset { .. }
    ));
    assert_eq!(new_sessions.load(std::sync::atomic::Ordering::SeqCst), 2);

    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

async fn next_child_event(event_rx: &mut mpsc::Receiver<Event>, child: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Event::SubagentUpdated { subagent, .. } =
                event_rx.recv().await.expect("connection remains open")
            {
                if subagent.session_id == child {
                    break;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{child} announced"));
}

/// A child's approval waits on the human without holding the dispatch fence:
/// a sibling's announcement is handled first, and the child's answer then
/// reaches the adapter on the child's own request id.
#[tokio::test]
async fn child_approval_wait_does_not_stall_other_sessions() {
    let FakeConnection {
        mut event_rx,
        agent_write,
        cmd_tx: _cmd_tx,
        pending_responders,
        mut responses,
        connection,
        agent,
        ..
    } = spawn_fake_connection("root", None, false, |_| Vec::new()).await;
    let announce = |child: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"root","update":{{"sessionUpdate":"subagent_update","sessionId":"{child}","state":{{"state":"running"}}}}}}}}"#
        )
    };
    write_line(&agent_write, &announce("c1")).await;
    next_child_event(&mut event_rx, "c1").await;
    write_line(
        &agent_write,
        r#"{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"c1","toolCall":{"toolCallId":"t1"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#,
    )
    .await;
    let nonce = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Event::ApprovalRequested { approval } =
                event_rx.recv().await.expect("connection remains open")
            {
                break approval.nonce;
            }
        }
    })
    .await
    .expect("approval requested");

    // The approval is still unanswered, yet a sibling announcement is handled.
    write_line(&agent_write, &announce("c2")).await;
    next_child_event(&mut event_rx, "c2").await;

    let PendingResponder { resolver } = pending_responders
        .lock()
        .await
        .remove(&nonce)
        .expect("approval parked");
    let PendingResolver::Approval(tx) = resolver else {
        panic!("approval resolver expected");
    };
    tx.send(ApprovalResolutionMessage::Decision {
        decision: ApprovalDecision::Allow,
        option_id: None,
    })
    .map_err(|_| "resolver gone")
    .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(30), responses.recv())
        .await
        .expect("response reaches the adapter")
        .expect("agent still reading");
    assert_eq!(response["id"], 900);
    assert_eq!(response["result"]["outcome"]["outcome"], "selected");
    assert_eq!(response["result"]["outcome"]["optionId"], "allow");

    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

const GOOD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":1,"primitive_schema_version":3}}}"#;
const BAD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":9,"primitive_schema_version":3}}}"#;

const HELLO_WITH_INFO: &str = r#","agentInfo":{"name":"claude-x","version":"1.2.0"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":1,"primitive_schema_version":3}}}"#;

fn proxy_spec(compat: ProxyCompat) -> ProxySpec {
    ProxySpec {
        plugin_id: "p".into(),
        command: "proxy".into(),
        args: vec![],
        failure_policy: ProxyFailurePolicy::Refuse,
        display_name: "P".into(),
        compat,
        adapter: Default::default(),
    }
}

/// A launched proxy must send a hello naming itself, in front of an adapter
/// its compat accepts; each breach is an `InvalidProxyHello`. Without a launched
/// proxy a hello is accepted as announced.
#[tokio::test]
async fn launched_proxy_hello_is_held_to_its_spec() {
    let other_plugin = r#","_meta":{"aoe":{"proxy":{"plugin_id":"q","protocol_version":1,"primitive_schema_version":3}}}"#;
    let compat = |names: &[&str], req: Option<&str>| ProxyCompat {
        agent_names: names.iter().map(|n| n.to_string()).collect(),
        min_version: req.map(|r| r.parse().unwrap()),
    };
    let cases: [(&str, &str, Option<ProxySpec>, Option<&str>); 8] = [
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
        let (ready, fake) = spawn_fake_connection_raw(
            "s-v",
            None,
            false,
            init_extra,
            None,
            None,
            proxy,
            |_| vec![],
        )
        .await;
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

fn tool_call_frame(id: &str, aoe: &str) -> String {
    let meta = if aoe.is_empty() {
        String::new()
    } else {
        format!(r#","_meta":{{"aoe":{aoe}}}"#)
    };
    format!(
        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-h","update":{{"sessionUpdate":"tool_call","toolCallId":"{id}","title":"T"{meta}}}}}}}"#
    )
}

/// A hello core cannot accept refuses the session; a valid one makes the
/// agent's `_meta.aoe` frames dedup, drop and reorder before the reducer, and a
/// broken frame ends the integration.
#[tokio::test]
async fn proxy_hello_and_primitives_shape_the_event_stream() {
    let (ready, fake) =
        spawn_fake_connection_raw("s-h", None, false, BAD_HELLO, None, None, None, |_| vec![])
            .await;
    assert!(
        matches!(&ready, Err(AcpError::IncompatibleAgent(e))
            if matches!(e.detail, StartupErrorDetail::InvalidProxyHello { .. })),
        "{ready:?}"
    );
    fake.agent.abort();
    fake.connection.abort();

    let (ready, mut fake) =
        spawn_fake_connection_raw("s-h", None, false, GOOD_HELLO, None, None, None, |_| vec![])
            .await;
    ready.expect("valid hello accepted");
    let frames = [
        tool_call_frame("t1", ""),
        // Tailer-emitted: waits for adapter frame 3.
        tool_call_frame("t2", r#"{"v":3,"key":"k2","after_adapter_sequence":3}"#),
        tool_call_frame("t3", r#"{"v":3,"key":"k3","ephemeral":true}"#),
        tool_call_frame("t4", r#"{"v":3,"key":"k4"}"#),
        tool_call_frame("t4-again", r#"{"v":3,"key":"k4"}"#),
        tool_call_frame("t5", ""),
        tool_call_frame("t6", r#"{"v":3}"#),
    ];
    for frame in &frames {
        write_line(&fake.agent_write, frame).await;
    }
    let (mut started, mut lost) = (Vec::new(), None);
    tokio::time::timeout(Duration::from_secs(10), async {
        while lost.is_none() {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::ToolCallStarted { tool_call } => started.push(tool_call.id),
                Event::IntegrationLost { reason } => lost = Some(reason),
                _ => {}
            }
        }
    })
    .await
    .expect("integration loss is reported");
    assert_eq!(started, ["t1", "t4", "t2", "t5"]);
    assert!(matches!(
        lost,
        Some(IntegrationLostReason::ContractViolation { .. })
    ));
    fake.agent.abort();
    fake.connection.abort();
}

/// Shed frames credit where they sit in the stream: an update anchored after
/// adapter frame 2 releases after A2, and one anchored after 3 waits for the
/// marker that stands for the shed A3.
#[tokio::test]
async fn shed_adapter_frames_credit_in_stream_order() {
    let (ready, mut fake) =
        spawn_fake_connection_raw("s-h", None, false, GOOD_HELLO, None, None, None, |_| vec![])
            .await;
    ready.expect("valid hello accepted");
    let shed = r#"{"jsonrpc":"2.0","method":"_aoe/adapter_frames_shed","params":{"count":1}}"#;
    let frames = [
        tool_call_frame("h3", r#"{"v":3,"key":"k3","after_adapter_sequence":3}"#),
        tool_call_frame("h2", r#"{"v":3,"key":"k2","after_adapter_sequence":2}"#),
        tool_call_frame("a1", ""),
        tool_call_frame("a2", ""),
        shed.to_string(),
    ];
    for frame in &frames {
        write_line(&fake.agent_write, frame).await;
    }
    let mut started = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while started.len() < 4 {
            if let Event::ToolCallStarted { tool_call } =
                fake.event_rx.recv().await.expect("connection remains open")
            {
                started.push(tool_call.id);
            }
        }
    })
    .await
    .expect("every frame is released");
    assert_eq!(started, ["a1", "a2", "h2", "h3"]);
    fake.agent.abort();
    fake.connection.abort();
}

/// A proxy that exits after a valid hello but before the connection is ready
/// is a lost integration; reporting it as a spawn failure would make the
/// supervisor relaunch the session without the proxy.
#[tokio::test]
async fn proxy_lost_between_hello_and_ready_is_integration_lost() {
    let (ready, mut fake) = spawn_fake_connection_inner(
        "s-w",
        None,
        false,
        GOOD_HELLO,
        None,
        None,
        None,
        true,
        false,
        |_| vec![],
    )
    .await;
    ready.expect("a proxy that passed its hello is not a launch failure");
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = fake.event_rx.recv().await {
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
        !events
            .iter()
            .any(|e| matches!(e, Event::AgentStartupError { .. })),
        "{events:?}"
    );
}

/// Closes the agent's end and returns every event the ended connection emitted.
/// The channel closes only when the connection task is done, so none are missed.
async fn close_agent_and_collect(fake: FakeConnection) -> Vec<Event> {
    let FakeConnection {
        mut event_rx,
        agent,
        agent_write,
        connection,
        ..
    } = fake;
    agent.abort();
    let _ = agent.await;
    drop(agent_write);
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = event_rx.recv().await {
            events.push(event);
        }
    })
    .await
    .expect("connection ends once the agent closes");
    connection.await.unwrap();
    events
}

/// A proxied agent that closes its transport after the hello loses its
/// integration; an agent that never proved it was proxied fails as before, and
/// a close the daemon asked for emits neither.
#[tokio::test]
async fn closing_the_transport_after_a_hello_loses_the_integration() {
    // (name, hello, daemon shut the connection down first, expect proxy_exited, expect startup error)
    let cases = [
        ("proxied", GOOD_HELLO, false, true, false),
        ("no hello", "", false, false, true),
        ("deliberate close", GOOD_HELLO, true, false, false),
    ];
    for (name, hello, deliberate, proxy_exited, startup_error) in cases {
        let (ready, fake) =
            spawn_fake_connection_raw("s-x", None, false, hello, None, None, None, |_| vec![])
                .await;
        ready.expect(name);
        if deliberate {
            fake.shutdown.cancel();
        }
        let events = close_agent_and_collect(fake).await;
        assert_eq!(
            events.iter().any(|e| matches!(
                e,
                Event::IntegrationLost {
                    reason: IntegrationLostReason::ProxyExited
                }
            )),
            proxy_exited,
            "{name}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, Event::AgentStartupError { .. })),
            startup_error,
            "{name}: {events:?}"
        );
    }
}

/// A proxy's `ended` outcome reaches the folded task record unchanged.
#[tokio::test]
async fn a_failed_task_outcome_flows_through_the_primitive_into_state() {
    use crate::acp::state::{AcpState, BackgroundTaskStatus};
    let (ready, mut fake) =
        spawn_fake_connection_raw("s-h", None, false, GOOD_HELLO, None, None, None, |_| vec![])
            .await;
    ready.expect("valid hello accepted");
    let frames = [
        tool_call_frame(
            "t1",
            r#"{"v":3,"key":"k1","background_task":{"id":"b1","state":"started","ttl_ms":60000}}"#,
        ),
        tool_call_frame(
            "t2",
            r#"{"v":3,"key":"k2","background_task":{"id":"b1","state":"ended","status":"failed","exit_code":2}}"#,
        ),
    ];
    for frame in &frames {
        write_line(&fake.agent_write, frame).await;
    }
    let mut state = AcpState::default();
    let mut seq = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = fake.event_rx.recv().await.expect("connection remains open");
            let finished = matches!(event, Event::BackgroundTaskFinished { .. });
            seq += 1;
            state.apply_event(seq, event).unwrap();
            if finished {
                break;
            }
        }
    })
    .await
    .expect("the task finishes");
    let task = state
        .background_tasks
        .iter()
        .find(|t| t.task_id == "b1")
        .expect("task recorded");
    assert_eq!(
        (task.status, task.exit_code),
        (BackgroundTaskStatus::Failed, Some(2))
    );
    fake.agent.abort();
    fake.connection.abort();
}

/// A task that never reports `ended` finishes when its lease lapses, from the
/// idle tick alone with no further frames. The lease clock is wall time, so
/// the ttl is real and the wait is a deadline-bounded event wait.
#[tokio::test]
async fn an_idle_tick_finishes_a_lapsed_background_task() {
    let (ready, mut fake) =
        spawn_fake_connection_raw("s-h", None, false, GOOD_HELLO, None, None, None, |_| vec![])
            .await;
    ready.expect("valid hello accepted");
    let aoe = r#"{"v":3,"key":"k1","background_task":{"id":"b1","state":"started","ttl_ms":50}}"#;
    write_line(&fake.agent_write, &tool_call_frame("t1", aoe)).await;

    let mut order = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !matches!(order.last(), Some(&"finished")) {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::BackgroundTaskStarted { .. } => order.push("started"),
                Event::BackgroundTaskFinished { .. } => order.push("finished"),
                _ => {}
            }
        }
    })
    .await
    .expect("the idle tick finishes the lapsed task");
    assert_eq!(order, ["started", "finished"]);
    fake.agent.abort();
    fake.connection.abort();
}

/// A prompt a restart took must not run on the old worker, even when
/// its session establishes after the take.
#[tokio::test]
async fn a_handed_off_prompt_is_skipped_when_the_old_session_establishes_later() {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let pre_assignment = Arc::new(PreAssignment::new(false));
    let params = ConnectionParams {
        pre_assignment: pre_assignment.clone(),
        carried_prompts: Default::default(),
        claude_home: None,
        state: Arc::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-handoff".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    // `session/new` is answered only once the test releases it.
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<String>();
    let agent = tokio::spawn(async move {
        let mut release_rx = Some(release_rx);
        let mut lines = BufReader::new(agent_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &msg["id"];
            let reply = match msg["method"].as_str() {
                Some("initialize") => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                ),
                Some("session/new") => {
                    if let Some(release) = release_rx.take() {
                        let _ = release.await;
                    }
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-handoff"}}}}"#)
                }
                Some("session/prompt") => {
                    let text = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    let _ = prompt_tx.send(text.to_string());
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#)
                }
                _ => continue,
            };
            write_line(&agent_write, &reply).await;
        }
    });
    ready_rx.await.unwrap().expect("handshake ok");

    let text = |text: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(text))]);
    let handed_off = pre_assignment.register(text("handed off"));
    cmd_tx.send(ClientCmd::Prompt(handed_off)).await.unwrap();
    assert_eq!(pre_assignment.take_for_handoff().0.len(), 1);
    release_tx.send(()).unwrap();
    cmd_tx
        .send(ClientCmd::Prompt(text("sentinel")))
        .await
        .unwrap();

    // The handed-off prompt queued first, so an unskipped one would arrive first.
    let first = tokio::time::timeout(Duration::from_secs(10), prompt_rx.recv())
        .await
        .expect("the old worker runs its next prompt");
    assert_eq!(first.as_deref(), Some("sentinel"));
    while event_rx.try_recv().is_ok() {}
    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

/// A prompt a force stop discarded must not run on the old worker, even
/// when its session establishes after the stop.
#[tokio::test]
async fn a_discarded_prompt_is_skipped_when_the_session_establishes_later() {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let pre_assignment = Arc::new(PreAssignment::new(false));
    let params = ConnectionParams {
        pre_assignment: pre_assignment.clone(),
        carried_prompts: Default::default(),
        claude_home: None,
        state: Arc::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-discarded".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    // `session/new` is answered only once the test releases it.
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<String>();
    let agent = tokio::spawn(async move {
        let mut release_rx = Some(release_rx);
        let mut lines = BufReader::new(agent_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &msg["id"];
            let reply = match msg["method"].as_str() {
                Some("initialize") => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                ),
                Some("session/new") => {
                    if let Some(release) = release_rx.take() {
                        let _ = release.await;
                    }
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-discarded"}}}}"#
                    )
                }
                Some("session/prompt") => {
                    let text = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    let _ = prompt_tx.send(text.to_string());
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#)
                }
                _ => continue,
            };
            write_line(&agent_write, &reply).await;
        }
    });
    ready_rx.await.unwrap().expect("handshake ok");

    let text = |text: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(text))]);
    let discarded = pre_assignment.register(text("discarded"));
    cmd_tx.send(ClientCmd::Prompt(discarded)).await.unwrap();
    pre_assignment.discard_unassigned();
    release_tx.send(()).unwrap();
    cmd_tx
        .send(ClientCmd::Prompt(text("sentinel")))
        .await
        .unwrap();

    // The discarded prompt queued first, so an unskipped one would arrive first.
    let first = tokio::time::timeout(Duration::from_secs(10), prompt_rx.recv())
        .await
        .expect("the old worker runs its next prompt");
    assert_eq!(first.as_deref(), Some("sentinel"));
    while event_rx.try_recv().is_ok() {}
    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

/// A prompt carried from the previous worker was accepted before any
/// prompt queued on the new one, so it reaches the agent first.
#[tokio::test]
async fn a_carried_prompt_reaches_the_agent_before_a_newer_one() {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, mut event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let pre_assignment = Arc::new(PreAssignment::new(false));
    let params = ConnectionParams {
        pre_assignment: pre_assignment.clone(),
        carried_prompts: CarriedPrompts::for_test(&["carried"]),
        claude_home: None,
        state: Arc::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-carried".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    // `session/new` is answered only once the test releases it.
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<String>();
    let agent = tokio::spawn(async move {
        let mut release_rx = Some(release_rx);
        let mut lines = BufReader::new(agent_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &msg["id"];
            let reply = match msg["method"].as_str() {
                Some("initialize") => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                ),
                Some("session/new") => {
                    if let Some(release) = release_rx.take() {
                        let _ = release.await;
                    }
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-carried"}}}}"#)
                }
                Some("session/prompt") => {
                    let text = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    let _ = prompt_tx.send(text.to_string());
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#)
                }
                _ => continue,
            };
            write_line(&agent_write, &reply).await;
        }
    });
    let text = |text: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(text))]);
    cmd_tx.send(ClientCmd::Prompt(text("newer"))).await.unwrap();
    release_tx.send(()).unwrap();
    ready_rx.await.unwrap().expect("handshake ok");

    let first = tokio::time::timeout(Duration::from_secs(10), prompt_rx.recv())
        .await
        .expect("the agent receives a prompt");
    assert_eq!(first.as_deref(), Some("carried"));
    // "newer" met a busy turn, so it is rejected, not run.
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = event_rx.recv().await {
            if matches!(&event, Event::PromptRejected { reason, text, .. }
                if reason == "agent_busy" && text == "newer")
            {
                return;
            }
        }
        panic!("event stream closed");
    })
    .await
    .expect("newer is rejected as agent_busy");
    agent.abort();
    connection.abort();
    let _ = tokio::join!(agent, connection);
}

const NEW_SESSION: &str = r#""result":{"sessionId":"s-owned"}"#;
const END_TURN: &str = r#""result":{"stopReason":"end_turn"}"#;

struct CarriedFixture {
    carried: CarriedPrompts,
    event_rx: mpsc::Receiver<Event>,
    prompt_rx: mpsc::UnboundedReceiver<String>,
    /// The `result` or `error` member that answers the turn the agent is holding.
    answer_tx: mpsc::UnboundedSender<&'static str>,
    agent: tokio::task::JoinHandle<()>,
    connection: tokio::task::JoinHandle<()>,
    cmd_tx: mpsc::Sender<ClientCmd>,
}

/// A connection whose agent holds each `session/prompt` until answered, so
/// carried prompts behind the first stay unpopped.
async fn carried_fixture(texts: &[&str], new_reply: &'static str) -> CarriedFixture {
    carried_fixture_with(
        CarriedPrompts::for_test(texts),
        Arc::new(PreAssignment::new(false)),
        new_reply,
    )
    .await
}

async fn carried_fixture_with(
    carried: CarriedPrompts,
    pre_assignment: Arc<PreAssignment>,
    new_reply: &'static str,
) -> CarriedFixture {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment,
        carried_prompts: carried.clone(),
        claude_home: None,
        state: Arc::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-owned".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Fresh {
            stored_acp_session_id: None,
            seed_history_replay: false,
            prior_conversation: false,
            fork_from: None,
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: None,
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
    };
    let transport = ByteStreams::new(daemon_write.compat_write(), daemon_read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<String>();
    let (answer_tx, mut answer_rx) = mpsc::unbounded_channel::<&'static str>();
    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(agent_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &msg["id"];
            let reply = match msg["method"].as_str() {
                Some("initialize") => format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}"#
                ),
                Some("session/new") => format!(r#"{{"jsonrpc":"2.0","id":{id},{new_reply}}}"#),
                Some("session/prompt") => {
                    let text = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    let _ = prompt_tx.send(text.to_string());
                    let Some(answer) = answer_rx.recv().await else {
                        break;
                    };
                    format!(r#"{{"jsonrpc":"2.0","id":{id},{answer}}}"#)
                }
                _ => continue,
            };
            write_line(&agent_write, &reply).await;
        }
    });
    ready_rx.await.unwrap().expect("handshake ok");
    CarriedFixture {
        carried,
        event_rx,
        prompt_rx,
        answer_tx,
        agent,
        connection,
        cmd_tx,
    }
}

/// Tokens are per client: a handed-off prompt whose old token equals one the
/// replacement dropped still runs there.
#[tokio::test]
async fn a_carried_prompt_runs_though_its_old_token_was_dropped_by_the_replacement() {
    let text = |text: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(text))]);
    let old = PreAssignment::new(false);
    old.register(text("carried"));
    let (taken, _) = old.take_for_handoff();
    let carried = CarriedPrompts::default();
    carried.extend(taken);

    // The replacement's first prompt drew the same token and was force-stopped.
    let replacement = Arc::new(PreAssignment::new(false));
    replacement.register(text("dropped"));
    replacement.discard_unassigned();

    let mut fx = carried_fixture_with(carried, replacement, NEW_SESSION).await;
    let first = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
        .await
        .expect("the agent receives the carried prompt");
    assert_eq!(first.as_deref(), Some("carried"));
    fx.answer_tx.send(END_TURN).unwrap();
    fx.agent.abort();
    fx.connection.abort();
}

/// A carried prompt the worker has not yet run stays visible to a stop and
/// to a second restart, which each take it before it can run.
#[tokio::test]
async fn unrun_carried_prompts_stay_owned_by_the_shared_list() {
    for stop in [true, false] {
        let mut fx = carried_fixture(&["first", "second"], NEW_SESSION).await;
        let first = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
            .await
            .expect("the agent receives the first prompt");
        assert_eq!(first.as_deref(), Some("first"));
        if stop {
            assert!(fx.carried.close_and_clear(), "a stop owns the second");
        } else {
            assert_eq!(fx.carried.take_texts_for_test(), ["second"]);
        }
        let text = |text: &str| PromptInput::from(vec![ContentBlock::Text(TextContent::new(text))]);
        fx.answer_tx.send(END_TURN).unwrap();
        // The turn ends; a prompt left in the list would run next.
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), fx.event_rx.recv())
                .await
                .expect("the first turn ends")
                .expect("connection remains open");
            if matches!(event, Event::Stopped { .. }) {
                break;
            }
        }
        // The next prompt the agent sees must be the sentinel, not "second".
        fx.cmd_tx
            .send(ClientCmd::Prompt(text("sentinel")))
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
            .await
            .expect("the agent receives the sentinel");
        assert_eq!(next.as_deref(), Some("sentinel"), "stop: {stop}");
        fx.agent.abort();
        fx.connection.abort();
        let _ = tokio::join!(fx.agent, fx.connection);
    }
}

/// A connection that fails with prompts unrun ends their turn once.
#[tokio::test]
async fn a_failed_connection_ends_unrun_carried_prompts_with_one_stopped() {
    let mut fx = carried_fixture(&["first", "second"], NEW_SESSION).await;
    let first = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
        .await
        .expect("the agent receives the first prompt");
    assert_eq!(first.as_deref(), Some("first"));
    fx.agent.abort();
    let _ = fx.agent.await;
    let mut reasons = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = fx.event_rx.recv().await {
            if let Event::Stopped { reason, .. } = event {
                reasons.push(reason);
            }
        }
    })
    .await;
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| *reason == "user_stopped")
            .count(),
        1,
        "{reasons:?}"
    );
    assert!(fx.carried.is_empty());
    fx.connection.abort();
}

/// The carried-prompt Stopped lands before the error's own, so a parked rate
/// limit stays last and keeps its banner.
#[tokio::test]
async fn carried_prompt_stop_leaves_the_rate_limit_last() {
    let mut fx = carried_fixture(
        &["first"],
        r#""error":{"code":-32603,"message":"limit hit","data":{"errorKind":"rate_limit"}}"#,
    )
    .await;
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = fx.event_rx.recv().await {
            seen.push(event);
        }
    })
    .await
    .expect("the connection ends after the failed session");
    let reasons: Vec<&str> = seen
        .iter()
        .filter_map(|event| match event {
            Event::Stopped { reason, .. } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, ["user_stopped", "rate_limited"], "{seen:?}");
    let mut state = crate::acp::state::AcpState::new(
        crate::acp::state::AcpSessionId("s-owned".into()),
        crate::acp::state::AgentName("gemini".into()),
        None,
    );
    for (seq, event) in seen.into_iter().enumerate() {
        state.apply_event(seq as u64 + 1, event).unwrap();
    }
    assert!(state.rate_limit.is_some());
    fx.agent.abort();
    fx.connection.abort();
}

/// Every prompt accepted behind a non-empty carrier queues behind it, so a
/// newer prompt never overtakes a carried one while an earlier carried turn
/// runs. With an empty carrier it takes the command channel.
#[tokio::test]
async fn a_prompt_accepted_behind_a_carrier_never_overtakes_it() {
    let client_for = |fx: &CarriedFixture| {
        let (mut client, _events) = crate::acp::acp_client::AcpClient::fake(
            crate::acp::state::AcpSessionId("s-owned".into()),
            Some(fx.cmd_tx.clone()),
        );
        client.carried_prompts = fx.carried.clone();
        client
    };

    // Empty carrier: the prompt reaches the loop, which refuses it as busy.
    let mut fx = carried_fixture(&["a"], NEW_SESSION).await;
    let first = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
        .await
        .expect("the agent receives a");
    assert_eq!(first.as_deref(), Some("a"));
    assert!(fx.carried.is_empty());
    client_for(&fx).send_prompt("x", &[]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = fx.event_rx.recv().await {
            if matches!(&event, Event::PromptRejected { text, .. } if text == "x") {
                return;
            }
        }
        panic!("event stream closed");
    })
    .await
    .expect("x went through the command channel");
    fx.agent.abort();
    fx.connection.abort();
    let _ = tokio::join!(fx.agent, fx.connection);

    // Carried a runs, b is still queued: c lands behind b.
    let mut fx = carried_fixture(&["a", "b"], NEW_SESSION).await;
    let first = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
        .await
        .expect("the agent receives a");
    assert_eq!(first.as_deref(), Some("a"));
    client_for(&fx).send_prompt("c", &[]).await.unwrap();
    let held = fx.carried.take();
    assert_eq!(
        held.iter().map(PromptInput::text).collect::<Vec<_>>(),
        ["b", "c"]
    );
    assert!(held.iter().all(|prompt| prompt.token == 0));
    fx.carried.extend(held);
    for expected in ["b", "c"] {
        fx.answer_tx.send(END_TURN).unwrap();
        let next = tokio::time::timeout(Duration::from_secs(10), fx.prompt_rx.recv())
            .await
            .expect("the next carried prompt runs");
        assert_eq!(next.as_deref(), Some(expected));
    }
    fx.agent.abort();
    fx.connection.abort();
    let _ = tokio::join!(fx.agent, fx.connection);
}

/// A prompt on the carrier is not also an unassigned one, or a second restart
/// would take it twice.
#[tokio::test]
async fn a_carried_behind_prompt_is_not_also_unassigned() {
    let (cmd_tx, _cmd_rx) = mpsc::channel::<ClientCmd>(1);
    let (client, _events) = crate::acp::acp_client::AcpClient::fake(
        crate::acp::state::AcpSessionId("s-owned".into()),
        Some(cmd_tx),
    );
    let mut client = client.unassigned_for_test();
    client.carried_prompts = CarriedPrompts::for_test(&["b"]);
    client.send_prompt("c", &[]).await.unwrap();
    assert!(client.take_unassigned_prompts().0.is_empty());
    assert_eq!(client.carried_prompts.take_texts_for_test(), ["b", "c"]);
}

/// A lost control channel leaves the carried prompts alone, acked or not: the
/// supervisor may reattach, and a reattached client runs them from the lease.
#[tokio::test]
async fn a_lost_control_channel_leaves_carried_prompts_to_the_supervisor() {
    use super::super::lifecycle::TerminalClaim;
    use crate::acp::control_protocol::{self, ControlBody};
    for (name, ack_ready) in [("ready acked", true), ("spawn pending", false)] {
        let tmp = tempfile::tempdir().unwrap();
        let socket = crate::process::worker::control_socket_sibling(&tmp.path().join("s.sock"));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let hello = ControlBody::Hello {
            control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
            session_id: "s-lost".into(),
        };
        let peer = tokio::spawn(async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(&mut peer, &hello)
                .await
                .unwrap();
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                if matches!(frame, ControlBody::Initialize { .. }) {
                    if !ack_ready {
                        // Closes before the handshake answers: ready stays pending.
                        return;
                    }
                    let result = serde_json::json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {},
                        "_meta": {"aoe": {"proxy": {
                            "plugin_id": "p", "protocol_version": 1, "primitive_schema_version": 3
                        }}},
                    });
                    control_protocol::write_frame(&mut peer, &ControlBody::Initialized { result })
                        .await
                        .unwrap();
                    return;
                }
            }
        });
        let state = Arc::new(SessionState::default());
        let prompt_in_flight = Arc::new(AtomicBool::new(false));
        let (control, crate_side) = super::super::control::connect_runner_control_v3(
            &socket,
            "s-lost".into(),
            Arc::new(TerminalClaim::new()),
            prompt_in_flight.clone(),
        )
        .await
        .unwrap();
        let carried = CarriedPrompts::for_test(&["first"]);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(1);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
        let cwd = tmp.path().to_path_buf();
        let params = ConnectionParams {
            pre_assignment: Arc::new(PreAssignment::new(false)),
            carried_prompts: carried.clone(),
            claude_home: None,
            state: state.clone(),
            event_tx,
            cmd_rx,
            child: None,
            pending_responders: Arc::new(Mutex::new(HashMap::new())),
            resources: SessionResources {
                fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
                terminals: TerminalManager::new(),
                cwd,
                label: "s-lost".to_string(),
                sandbox: None,
            },
            mode: ConnectMode::Fresh {
                stored_acp_session_id: None,
                seed_history_replay: false,
                prior_conversation: false,
                fork_from: None,
            },
            ready_tx,
            profile: &crate::acp::agent_profiles::GEMINI,
            expected_agent: ExpectedAgent::Gemini,
            proxy: Some(proxy_spec(ProxyCompat::default())),
            adapter_compat: None,
            source_profile: None,
            default_effort: None,
            default_model_config: Default::default(),
            default_mode: None,
            default_model: None,
            mcp_servers: Vec::new(),
            runner: Some(RunnerLink {
                control,
                prompt_in_flight,
            }),
            cancellation: tokio_util::sync::CancellationToken::new(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        let (read, write) = tokio::io::split(crate_side);
        let transport = ByteStreams::new(write.compat_write(), read.compat());
        let connection = tokio::spawn(run_connection_task(transport, params));
        let ready = ready_rx.await.unwrap();
        assert_eq!(ready.is_ok(), ack_ready, "{name}: {ready:?}");
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = event_rx.recv().await {
                events.push(event);
            }
        })
        .await
        .expect("the connection ends once the control channel closes");
        connection.await.unwrap();
        peer.await.unwrap();
        let user_stopped = events
            .iter()
            .filter(|e| matches!(e, Event::Stopped { reason, .. } if reason == "user_stopped"))
            .count();
        assert_eq!(user_stopped, 0, "{name}: {events:?}");
        assert!(!carried.is_empty(), "{name}");
    }
}

/// A reattached worker that was established and then fails with a non-control
/// error settles the carried prompts it never ran, once: no drain recovery
/// follows to do it.
#[tokio::test]
async fn an_established_reattach_ending_in_a_non_control_error_settles_the_carrier() {
    use super::super::lifecycle::TerminalClaim;
    use crate::acp::control_protocol::{self, ControlBody};
    use std::future::Future;

    /// Reads until `kill` fires, then fails like a broken transport.
    struct FailableRead {
        inner: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        kill: oneshot::Receiver<()>,
    }
    impl tokio::io::AsyncRead for FailableRead {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if std::pin::Pin::new(&mut self.kill).poll(cx).is_ready() {
                return std::task::Poll::Ready(Err(std::io::Error::other("transport failed")));
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let socket = crate::process::worker::control_socket_sibling(&tmp.path().join("s.sock"));
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let hello = ControlBody::Hello {
        control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
        session_id: "s-reattached".into(),
    };
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        let (mut peer, _) = listener.accept().await.unwrap();
        control_protocol::write_frame(&mut peer, &hello)
            .await
            .unwrap();
        let mut started_tx = Some(started_tx);
        while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
            let reply = match frame {
                ControlBody::Initialize { .. } => ControlBody::Initialized {
                    result: serde_json::json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {},
                        "_meta": {"aoe": {"proxy": {
                            "plugin_id": "p", "protocol_version": 1, "primitive_schema_version": 3
                        }}},
                    }),
                },
                ControlBody::ResumeSession => ControlBody::SessionReady {
                    acp_session_id: "native".into(),
                    result: serde_json::json!({}),
                    adapter_frames: 0,
                },
                ControlBody::Prompt { .. } => {
                    if let Some(tx) = started_tx.take() {
                        let _ = tx.send(());
                    }
                    ControlBody::PromptStarted { prompt_req_id: 1 }
                }
                _ => continue,
            };
            control_protocol::write_frame(&mut peer, &reply)
                .await
                .unwrap();
        }
        // Held open: the control channel never closes before the connection ends.
        let _ = done_rx.await;
    });
    let prompt_in_flight = Arc::new(AtomicBool::new(false));
    let (control, crate_side) = super::super::control::connect_runner_control_v3(
        &socket,
        "s-reattached".into(),
        Arc::new(TerminalClaim::new()),
        prompt_in_flight.clone(),
    )
    .await
    .unwrap();
    let carried = CarriedPrompts::for_test(&["a", "b"]);
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (_cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(4);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let cwd = tmp.path().to_path_buf();
    let params = ConnectionParams {
        pre_assignment: Arc::new(PreAssignment::new(false)),
        carried_prompts: carried.clone(),
        claude_home: None,
        state: Arc::default(),
        event_tx,
        cmd_rx,
        child: None,
        pending_responders: Arc::new(Mutex::new(HashMap::new())),
        resources: SessionResources {
            fs_policy: Arc::new(FsPolicy::new(vec![cwd.clone()])),
            terminals: TerminalManager::new(),
            cwd,
            label: "s-reattached".to_string(),
            sandbox: None,
        },
        mode: ConnectMode::Resume {
            acp_session_id: "native".into(),
            in_flight_turn: false,
            live_recovery: Some(tokio::time::Instant::now() + Duration::from_secs(30)),
        },
        ready_tx,
        profile: &crate::acp::agent_profiles::GEMINI,
        expected_agent: ExpectedAgent::Gemini,
        proxy: Some(proxy_spec(ProxyCompat::default())),
        adapter_compat: None,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        mcp_servers: Vec::new(),
        runner: Some(RunnerLink {
            control,
            prompt_in_flight,
        }),
        cancellation: tokio_util::sync::CancellationToken::new(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let (kill_tx, kill) = oneshot::channel();
    let (read, write) = tokio::io::split(crate_side);
    let read = FailableRead { inner: read, kill };
    let transport = ByteStreams::new(write.compat_write(), read.compat());
    let connection = tokio::spawn(run_connection_task(transport, params));
    ready_rx.await.unwrap().expect("handshake ok");
    // The first carried prompt is popped and running; the second waits.
    tokio::time::timeout(Duration::from_secs(10), started_rx)
        .await
        .expect("the reattached worker runs the first carried prompt")
        .unwrap();
    kill_tx.send(()).unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = event_rx.recv().await {
            events.push(event);
        }
    })
    .await
    .expect("the connection ends on the transport failure");
    connection.await.unwrap();
    let _ = done_tx.send(());
    peer.await.unwrap();
    let user_stopped = events
        .iter()
        .filter(|e| matches!(e, Event::Stopped { reason, .. } if reason == "user_stopped"))
        .count();
    assert_eq!(user_stopped, 1, "{events:?}");
    assert!(carried.is_empty());
}
