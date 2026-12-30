//! The connection task driven against a fake agent over in-memory pipes.

use super::super::pending::{ApprovalResolutionMessage, PendingResolver, PendingResponder};
use super::prompt::{SelectProbe, SELECT_PROBE};
use super::*;
use crate::acp::acp_client::commands::PromptInput;
use crate::acp::acp_client::reset::ResetSessionOutcome;
use crate::acp::acp_client::AcpClient;
use crate::acp::acp_client::CancelOutcome;
use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec};
use crate::acp::agent_compat::ProxyCompat;
use crate::acp::approvals::ApprovalDecision;
use crate::acp::approvals::Nonce;
use crate::acp::fs_handler::FsPolicy;
use crate::acp::state::{IntegrationLostReason, StartupErrorDetail, TurnIdentity};
use crate::acp::terminal_handler::TerminalManager;
use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

type SharedWrite = Arc<Mutex<tokio::io::DuplexStream>>;

fn assert_completed_or_cancelled(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        assert!(error.is_cancelled(), "{error}");
    }
}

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
            require_load: false,
            prior_conversation: false,
            logged_subagents: Default::default(),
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
    let (flood, agent, connection) = tokio::join!(flood, agent, connection);
    for result in [flood, agent, connection] {
        assert_completed_or_cancelled(result);
    }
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
            peer_tx.send(Arc::clone(&write)).unwrap();
            let mut started = 0;
            while let Some(frame) = control_protocol::read_frame(&mut read).await.unwrap() {
                let reply = match frame {
                    ControlBody::Initialize { .. } => ControlBody::Initialized {
                        result: serde_json::json!({
                            "protocolVersion": 1,
                            "agentCapabilities": {},
                            "_meta": {"aoe": {"proxy": {
                                "plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4, "handles": []
                            }}},
                        }),
                    },
                    ControlBody::ResumeSession => ControlBody::SessionReady {
                        acp_session_id: "native".into(),
                        result: serde_json::json!({}),
                        adapter_frames: 0,
                        turn_signals_kept: true,
                    },
                    ControlBody::Prompt { request } => {
                        let text = request["prompt"][0]["text"].as_str().unwrap().to_owned();
                        log.lock().unwrap().push(format!("{text} sent"));
                        sent_tx.send(()).unwrap();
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
            _ = done_rx.await;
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
        _ = done_tx.send(());
        drop(write);
        peer.abort();
        assert_completed_or_cancelled(peer.await);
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
    _ = done_tx.send(());
    drop(write);
    peer.abort();
    assert_completed_or_cancelled(peer.await);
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
    connection: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
    /// Values of each `session/set_config_option` the agent received.
    set_options: Arc<Mutex<Vec<String>>>,
    /// `session/cancel` notifications the agent has read.
    cancels: Arc<std::sync::atomic::AtomicUsize>,
    shutdown: tokio_util::sync::CancellationToken,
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
        None,
        on_prompt,
    )
    .await;
    ready.expect("handshake ok");
    fake
}

/// `init_extra` is spliced into the `initialize` result after
/// `agentCapabilities`, e.g. a `_meta` hello.
#[allow(
    clippy::too_many_arguments,
    reason = "Tests vary the wire handshake and the prompt callback independently"
)]
async fn spawn_fake_connection_raw(
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    init_extra: &'static str,
    default_mode: Option<&'static str>,
    config_options: Option<&'static str>,
    session_modes: Option<&'static str>,
    proxy: Option<ProxySpec>,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> (Result<(), AcpError>, FakeConnection) {
    spawn_fake_connection_for(
        &crate::acp::agent_profiles::GEMINI,
        ExpectedAgent::Gemini,
        session_id,
        mode,
        close_after_prompt,
        init_extra,
        default_mode,
        config_options,
        session_modes,
        proxy,
        on_prompt,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "The same handshake fixture covers multiple agent profiles"
)]
async fn spawn_fake_connection_for(
    profile: &'static crate::acp::agent_profiles::AgentProfile,
    expected_agent: ExpectedAgent,
    session_id: &'static str,
    mode: Option<ConnectMode>,
    close_after_prompt: bool,
    init_extra: &'static str,
    default_mode: Option<&'static str>,
    config_options: Option<&'static str>,
    session_modes: Option<&'static str>,
    proxy: Option<ProxySpec>,
    on_prompt: impl Fn(&serde_json::Value) -> Vec<String> + Send + 'static,
) -> (Result<(), AcpError>, FakeConnection) {
    let (daemon_write, agent_read) = tokio::io::duplex(64 * 1024);
    let (agent_write, daemon_read) = tokio::io::duplex(64 * 1024);
    let agent_write: SharedWrite = Arc::new(Mutex::new(agent_write));
    let (event_tx, event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(1);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<(), AcpError>>();
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let pending_responders: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
    let (response_tx, responses) = mpsc::unbounded_channel();
    let shutdown = tokio_util::sync::CancellationToken::new();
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
            require_load: false,
            prior_conversation: false,
            logged_subagents: Default::default(),
            fork_from: None,
        }),
        ready_tx,
        profile,
        expected_agent,
        adapter_compat: proxy.as_ref().and_then(|proxy| proxy.adapter.clone()),
        proxy,
        source_profile: None,
        default_effort: None,
        default_model_config: Default::default(),
        default_mode: default_mode.map(str::to_string),
        default_model: None,
        mcp_servers: Vec::new(),
        runner: None,
        state: Arc::default(),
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
    let modes_json = session_modes
        .map(|modes| format!(r#","modes":{modes}"#))
        .unwrap_or_default();
    let received = Arc::new(Mutex::new(Vec::new()));
    let received_frames = received.clone();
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
                Some("session/new") if new_sessions > 0 && session_id == "s-reset-fails" => {
                    vec![format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"refused"}}}}"#
                    )]
                }
                Some("session/new") => {
                    let native = if new_sessions == 0 {
                        session_id.to_string()
                    } else {
                        format!("{session_id}-reset-{new_sessions}")
                    };
                    new_sessions += 1;
                    vec![format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"{native}","configOptions":{options_json}{modes_json}}}}}"#
                    )]
                }
                // "plan" is accepted, "reject" refused, anything else never answered.
                Some("session/set_mode") => match msg["params"]["modeId"].as_str() {
                    Some("plan") => vec![format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#)],
                    Some("reject") => vec![format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"refused"}}}}"#
                    )],
                    // The connection closes without a reply.
                    Some("drop") => {
                        reply_write.lock().await.shutdown().await.unwrap();
                        return;
                    }
                    _ => continue,
                },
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
                    _ = response_tx.send(msg);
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
        }
    });
    let ready = ready_rx.await.expect("handshake completes");
    let fake = FakeConnection {
        event_rx,
        cmd_tx,
        agent_write,
        pending_responders,
        responses,
        received,
        connection,
        agent,
        set_options,
        cancels,
        shutdown,
        _cwd: temp,
    };
    (ready, fake)
}

const ADVERTISED_MODES: &str = r#"{"currentModeId":"plan","availableModes":[{"id":"plan","name":"Plan"},{"id":"reject","name":"Reject"},{"id":"slow","name":"Slow"},{"id":"drop","name":"Drop"}]}"#;

/// `set_mode_confirmed` is `Ok` only when the adapter accepts the mode. A
/// refused or unadvertised mode is `ModeNotApplied`; only silence is
/// `ModeUnanswered`, which a caller may retry. A connection lost before the
/// answer is `AgentExited`, never a refusal.
#[tokio::test(start_paused = true)]
async fn a_confirmed_mode_is_applied_only_when_the_adapter_accepts_it() {
    let (ready, fake) = spawn_fake_connection_raw(
        "s-confirm",
        None,
        false,
        "",
        None,
        None,
        Some(ADVERTISED_MODES),
        None,
        |_| vec![],
    )
    .await;
    ready.expect("handshake ok");
    let (client, _events) = AcpClient::fake(
        crate::acp::state::AcpSessionId("s-confirm".into()),
        Some(fake.cmd_tx.clone()),
    );
    // (mode, expected: Ok, ModeNotApplied, ModeUnanswered or AgentExited)
    for (mode, want) in [
        ("plan", "applied"),
        ("reject", "not applied"),
        ("yolo", "not applied"),
        ("slow", "unanswered"),
        ("drop", "lost"),
    ] {
        let got = match client.set_mode_confirmed(mode).await {
            Ok(()) => "applied",
            Err(AcpError::ModeNotApplied(_)) => "not applied",
            Err(AcpError::ModeUnanswered) => "unanswered",
            Err(AcpError::AgentExited) => "lost",
            Err(other) => panic!("{mode}: {other:?}"),
        };
        assert_eq!(got, want, "{mode}");
    }
    fake.agent.abort();
    fake.connection.abort();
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
    let window = format!(
        r#""_claude/rateLimit":{{"status":"rejected","rateLimitType":"five_hour","resetsAt":{resets_at}}}"#
    );
    let leased = |ttl_ms: u64, extra: &str| {
        usage(&format!(
            r#","_meta":{{{window},"aoe":{{"v":4,"key":"k1","lease":{{"id":"l","kind":"task","op":"acquire","ttl_ms":{ttl_ms}}}{extra}}}}}"#
        ))
    };
    // (name, updates, expected RateLimit resets_at and kind, seconds the park waits at least)
    let cases = [
        (
            "rejected window",
            vec![usage(&format!(r#","_meta":{{{window}}}"#))],
            Some(resets_at),
            "five_hour",
            0,
        ),
        (
            "past a wakeup lease",
            vec![leased(
                600_000,
                r#","wakeup":{"at":"2099-01-01T00:00:00Z"}"#,
            )],
            Some(resets_at),
            "five_hour",
            0,
        ),
        (
            "after a task lease",
            vec![leased(6_000, "")],
            Some(resets_at),
            "five_hour",
            5,
        ),
        (
            "limit text only",
            vec![limit_text.to_string(), usage("")],
            None,
            "rate_limit",
            0,
        ),
        (
            "limit text over a window with no reset",
            vec![
                limit_text.to_string(),
                usage(
                    r#","_meta":{"aoe":{"v":4,"key":"k1","rate_limit":{"status":"rejected","window":"five_hour"}}}"#,
                ),
            ],
            None,
            "rate_limit",
            0,
        ),
    ];
    for (name, updates, want_reset, want_kind, min_wait) in cases {
        let mut fake = spawn_fake_connection("s-limit", None, false, |_| Vec::new()).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                fake.event_rx.recv().await.expect("connection remains open"),
                Event::AcpSessionAssigned { .. }
            ) {}
        })
        .await
        .expect("session commits");

        let sent = std::time::Instant::now();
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
        assert!(
            sent.elapsed() >= Duration::from_secs(min_wait),
            "{name}: parked while the lease was live"
        );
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
        assert_completed_or_cancelled(fake.agent.await);
    }
}

/// A rejected window with no reset never expires, so a reset must drop it,
/// whether or not the new session starts.
#[tokio::test]
async fn a_reset_drops_the_rejected_window_of_the_old_conversation() {
    // (session, the id after the reset, its terminal)
    for (session, after, terminal) in [
        ("s-clear", "s-clear-reset-1", "session_reset"),
        ("s-reset-fails", "s-reset-fails", "session_reset_failed"),
    ] {
        let mut fake = spawn_fake_connection(session, None, false, |_| Vec::new()).await;
        let update = |session_id: &str, fields: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{session_id}","update":{{"sessionUpdate":"usage_update","used":10,"size":100,{fields}}}}}}}"#
            )
        };
        // Without a cost it is captured and arms no turn, so the idle tick cannot race the reset.
        let window = r#""_meta":{"aoe":{"v":4,"key":"k1","rate_limit":{"status":"rejected"}}}"#;
        // Updates sent before the session commits are replayed, which captures nothing.
        let mut seen = Vec::new();
        collect_connection_events_until(&mut fake, &mut seen, |e| {
            matches!(e, Event::AcpSessionAssigned { .. })
        })
        .await;
        write_line(&fake.agent_write, &update(session, window)).await;
        collect_connection_events_until(&mut fake, &mut seen, |e| {
            matches!(e, Event::UsageUpdated { .. })
        })
        .await;

        let (respond_to, reset) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        fake.cmd_tx
            .send(ClientCmd::ResetSession {
                text: "/clear".into(),
                deadline,
                respond_to,
            })
            .await
            .unwrap();
        let reset = reset.await.unwrap();
        assert_eq!(
            matches!(reset, ResetSessionOutcome::Reset { .. }),
            session == "s-clear"
        );
        collect_connection_events_until(
            &mut fake,
            &mut seen,
            |e| matches!(e, Event::Stopped { reason, .. } if reason == terminal),
        )
        .await;

        let cost = r#""cost":{"amount":0.1,"currency":"USD"}"#;
        write_line(&fake.agent_write, &update(after, cost)).await;
        let events = collect_terminal(&mut fake).await;
        assert!(
            matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason != "rate_limited"),
            "{events:?}"
        );
        fake.agent.abort();
        assert_completed_or_cancelled(fake.agent.await);
    }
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
                prompted_tx.send(()).unwrap();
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
        assert_completed_or_cancelled(fake.agent.await);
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
    assert_completed_or_cancelled(fake.agent.await);
}

/// A prompted turn the adapter ends normally after a rejected window parks like
/// the error path, also when the silent-orphan watchdog ends it; a cancelled
/// turn, an already-past reset, or a window extra usage covers does not.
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
        // No response: the watchdog ends it. Last, since it pauses the clock.
        ("", now + 3600, "", true),
    ] {
        let update = format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-prompted","update":{{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{{"amount":0.1,"currency":"USD"}},"_meta":{{"_claude/rateLimit":{{"status":"rejected","rateLimitType":"five_hour","resetsAt":{resets_at}{overage}}}}}}}}}}}"#
        );
        // The watchdog arms on progress, which must precede the cost marker.
        let chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-prompted","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}}"#;
        let mut fake = spawn_fake_connection("s-prompted", None, false, move |id| {
            let response = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"{stop_reason}"}}}}"#
            );
            [chunk.to_string(), update.clone()]
                .into_iter()
                .chain((!stop_reason.is_empty()).then_some(response))
                .collect()
        })
        .await;
        fake.cmd_tx
            .send(ClientCmd::Prompt(PromptInput::from(vec![
                ContentBlock::Text(TextContent::new("hi")),
            ])))
            .await
            .unwrap();
        if stop_reason.is_empty() {
            tokio::time::pause();
        }

        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), async {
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
            assert_completed_or_cancelled(fake.connection.await);
        }
        fake.agent.abort();
        assert_completed_or_cancelled(fake.agent.await);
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
        assert_completed_or_cancelled(fake.agent.await);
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
    assert_completed_or_cancelled(fake.agent.await);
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
        assert_completed_or_cancelled(fake.connection.await);
        fake.agent.abort();
        assert_completed_or_cancelled(fake.agent.await);
    }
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
        assert_completed_or_cancelled(fake.connection.await);
        fake.agent.abort();
        assert_completed_or_cancelled(fake.agent.await);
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
        assert_completed_or_cancelled(fake.agent.await);
    }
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

/// omp holds `session/prompt` open, sending nothing, while a background job
/// runs, also for a turn after the one that started it (#8459).
#[tokio::test(start_paused = true)]
async fn a_running_background_job_holds_later_turns_until_it_ends() {
    let _app = crate::session::test_support::isolate_app_dir();
    let job = |state: &str, age_minutes: i64| {
        let at = crate::time::Timestamp::now().as_millis() - age_minutes * 60_000;
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-job","update":{{"sessionUpdate":"tool_call_update","toolCallId":"c1","rawOutput":{{"details":{{"async":{{"state":"{state}","jobId":"j"}}}}}}}},"_meta":{{"_aoe/received_at":{at}}}}}}}"#
        )
    };
    let chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-job","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"waiting"}}}}"#;
    let usage = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-job","update":{"sessionUpdate":"usage_update","used":1,"size":2}}}"#;
    async fn stopped(events: &mut mpsc::Receiver<Event>) {
        while !matches!(
            events.recv().await.expect("connection must stay open"),
            Event::Stopped { .. }
        ) {}
    }
    let prompt = || {
        let text = ContentBlock::Text(TextContent::new("hi"));
        ClientCmd::Prompt(PromptInput::from(vec![text]))
    };
    const PROXY_OWNS_TASKS: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":["background_task"]}}}"#;
    // A local command also ends its turn with `end_turn`; only a run's end reports usage.
    // Columns: hello, age of the report, the first turn's usage, idle wait, held.
    for (hello, age, first_turn_usage, idle_minutes, holds) in [
        ("", 0, None, 0, true),
        ("", 0, Some(usage), 0, false),
        ("", 0, None, 31, false),
        // Queued in the runner while the daemon was away.
        ("", 31, None, 0, false),
        (PROXY_OWNS_TASKS, 0, None, 0, false),
    ] {
        let case =
            format!("hello {hello:?}, age {age}m, {first_turn_usage:?}, idle {idle_minutes}m");
        let running = job("running", age);
        let prompts = AtomicBool::new(false);
        let (ready, mut fake) = spawn_fake_connection_for(
            &crate::acp::agent_profiles::OMP,
            ExpectedAgent::Gemini,
            "s-job",
            None,
            false,
            hello,
            None,
            None,
            None,
            None,
            move |id| {
                if prompts.swap(true, Ordering::SeqCst) {
                    return vec![chunk.to_string()];
                }
                let reply = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#
                );
                let mut lines = vec![running.clone()];
                lines.extend(first_turn_usage.map(str::to_string));
                lines.push(reply);
                lines
            },
        )
        .await;
        ready.expect("handshake ok");
        fake.cmd_tx.send(prompt()).await.unwrap();
        stopped(&mut fake.event_rx).await;
        if idle_minutes > 0 {
            tokio::time::sleep(Duration::from_secs(idle_minutes * 60)).await;
        }
        fake.cmd_tx.send(prompt()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match fake
                    .event_rx
                    .recv()
                    .await
                    .expect("connection must stay open")
                {
                    Event::AgentMessageChunk { text, .. } if text == "waiting" => break,
                    Event::Stopped { reason, .. } => panic!("second turn stopped early: {reason}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("second turn shows progress");

        let wait = Duration::from_secs(20 * 60);
        let early = tokio::time::timeout(wait, stopped(&mut fake.event_rx)).await;
        assert_eq!(early.is_err(), holds, "{case}");
        if holds {
            write_line(&fake.agent_write, &job("completed", 0)).await;
            // Well under the floor, so only the job's end can stop the turn in time.
            tokio::time::timeout(Duration::from_secs(8 * 60), stopped(&mut fake.event_rx))
                .await
                .expect("the finished job no longer holds the turn");
        }
        fake.connection.abort();
        fake.agent.abort();
    }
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
            require_load: false,
            prior_conversation: false,
            logged_subagents: Default::default(),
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
    let (agent, connection) = tokio::join!(agent, connection);
    for result in [agent, connection] {
        assert_completed_or_cancelled(result);
    }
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
    let (agent, connection) = tokio::join!(agent, connection);
    for result in [agent, connection] {
        assert_completed_or_cancelled(result);
    }
}

const GOOD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":[]}}}"#;
const BAD_HELLO: &str = r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":9,"primitive_schema_version":4,"handles":[]}}}"#;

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
    let (ready, fake) = spawn_fake_connection_raw(
        "s-h",
        None,
        false,
        BAD_HELLO,
        None,
        None,
        None,
        None,
        |_| vec![],
    )
    .await;
    assert!(
        matches!(&ready, Err(AcpError::IncompatibleAgent(e))
            if matches!(e.detail, StartupErrorDetail::InvalidProxyHello { .. })),
        "{ready:?}"
    );
    fake.agent.abort();
    fake.connection.abort();

    let (ready, mut fake) = spawn_fake_connection_raw(
        "s-h",
        None,
        false,
        r#","_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":["ephemeral"]}}}"#,
        None,
        None,
        None,
        None,
        |_| vec![],
    )
    .await;
    ready.expect("valid hello accepted");
    let frames = [
        tool_call_frame("t1", ""),
        // Tailer-emitted: waits for adapter frame 3.
        tool_call_frame("t2", r#"{"v":4,"key":"k2","after_adapter_sequence":3}"#),
        tool_call_frame("t3", r#"{"v":4,"key":"k3","ephemeral":true}"#),
        tool_call_frame("t4", r#"{"v":4,"key":"k4"}"#),
        tool_call_frame("t4-again", r#"{"v":4,"key":"k4"}"#),
        tool_call_frame("t5", ""),
        tool_call_frame("t6", r#"{"v":4}"#),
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

/// A proxy that claims a primitive owns it: Claude's own parsing of the same
/// frame adds no second event, and a primitive it left unclaimed keeps core's.
#[tokio::test]
async fn claimed_primitives_are_not_parsed_twice() {
    const HELLO: &str = r#","agentInfo":{"name":"@agentclientprotocol/claude-agent-acp","version":"0.103.0"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":["parent_tool_call","wakeup"]}}}"#;
    let (ready, mut fake) = spawn_fake_connection_for(
        &crate::acp::agent_profiles::CLAUDE,
        ExpectedAgent::ClaudeAgentAcp,
        "s-h",
        None,
        false,
        HELLO,
        None,
        None,
        None,
        None,
        |_| vec![],
    )
    .await;
    ready.expect("claimed hello accepted");
    let update = |u: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-h","update":{u}}}}}"#
        )
    };
    let wake = r#"{"sessionUpdate":"tool_call","toolCallId":"w1","title":"ScheduleWakeup","rawInput":{"delaySeconds":60},"_meta":{"aoe":{"v":4,"key":"k1","wakeup":{"at":"2099-01-01T00:00:00Z"}}}}"#;
    let child = r#"{"sessionUpdate":"tool_call","toolCallId":"c1","title":"Read","_meta":{"aoe":{"v":4,"key":"k2"},"claudeCode":{"parentToolUseId":"w1"}}}"#;
    let last = r#"{"sessionUpdate":"tool_call","toolCallId":"last","title":"Read"}"#;
    for frame in [wake, child, last] {
        write_line(&fake.agent_write, &update(frame)).await;
    }
    let (mut started, mut wakes) = (Vec::new(), 0);
    tokio::time::timeout(Duration::from_secs(10), async {
        while started.last().is_none_or(|(id, _)| id != "last") {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::ToolCallStarted { tool_call } => {
                    started.push((tool_call.id, tool_call.parent_tool_call_id))
                }
                Event::WakeupScheduled { .. } => wakes += 1,
                _ => {}
            }
        }
    })
    .await
    .expect("frames are delivered");
    let ids: Vec<_> = started
        .iter()
        .map(|(id, parent)| (id.as_str(), parent.as_deref()))
        .collect();
    assert_eq!(ids, [("w1", None), ("c1", None), ("last", None)]);
    assert_eq!(wakes, 1, "only the proxy's wakeup arms");
    fake.agent.abort();
    fake.connection.abort();
}

/// On a proxied stream an approval request for a tool the proxy already started adds no second
/// start, so the proxy's parent survives, and its arguments arrive as an update.
#[tokio::test]
async fn approval_keeps_the_parent_a_proxy_claimed() {
    const HELLO: &str = r#","agentInfo":{"name":"@agentclientprotocol/claude-agent-acp","version":"0.103.0"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":["parent_tool_call"]}}}"#;
    let (ready, mut fake) = spawn_fake_connection_for(
        &crate::acp::agent_profiles::CLAUDE,
        ExpectedAgent::ClaudeAgentAcp,
        "s-a",
        None,
        false,
        HELLO,
        None,
        None,
        None,
        None,
        |_| vec![],
    )
    .await;
    ready.expect("claimed hello accepted");
    let start = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-a","update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"Read","_meta":{"aoe":{"v":4,"key":"k1","parent_tool_call":"proxy-parent"}}}}}"#;
    let ask = r#"{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s-a","toolCall":{"toolCallId":"c1","rawInput":{"command":"ls"},"_meta":{"claudeCode":{"parentToolUseId":"claude-parent"}}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#;
    write_line(&fake.agent_write, start).await;
    write_line(&fake.agent_write, ask).await;
    let mut state = crate::acp::state::AcpState::new(
        crate::acp::state::AcpSessionId("s-a".into()),
        crate::acp::state::AgentName("claude".into()),
        None,
    );
    let (mut starts, mut updates) = (0, 0);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = fake.event_rx.recv().await.expect("connection remains open");
            let done = matches!(event, Event::ApprovalRequested { .. });
            starts += usize::from(matches!(event, Event::ToolCallStarted { .. }));
            updates += usize::from(matches!(event, Event::ToolCallUpdated { .. }));
            state.apply_event(state.last_seq + 1, event).unwrap();
            if done {
                break;
            }
        }
    })
    .await
    .expect("approval requested");
    let tool = state.in_flight_tool.expect("tool in flight");
    assert_eq!(tool.parent_tool_call_id.as_deref(), Some("proxy-parent"));
    assert!(tool.args_preview.contains("ls"));
    assert_eq!((starts, updates), (1, 1));
    fake.agent.abort();
    fake.connection.abort();
}

/// A parent the proxy does not claim and only the request carries still reaches the tool.
#[tokio::test]
async fn approval_applies_an_unclaimed_parent_on_a_proxied_stream() {
    const HELLO: &str = r#","agentInfo":{"name":"@agentclientprotocol/claude-agent-acp","version":"0.103.0"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":["wakeup"]}}}"#;
    let (ready, mut fake) = spawn_fake_connection_for(
        &crate::acp::agent_profiles::CLAUDE,
        ExpectedAgent::ClaudeAgentAcp,
        "s-p",
        None,
        false,
        HELLO,
        None,
        None,
        None,
        None,
        |_| vec![],
    )
    .await;
    ready.expect("hello accepted");
    let start = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-p","update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"Read","_meta":{"aoe":{"v":4,"key":"k1"}}}}}"#;
    let ask = r#"{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s-p","toolCall":{"toolCallId":"c1","rawInput":{"command":"ls"},"_meta":{"claudeCode":{"parentToolUseId":"req-parent"}}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#;
    write_line(&fake.agent_write, start).await;
    write_line(&fake.agent_write, ask).await;
    let mut state = crate::acp::state::AcpState::new(
        crate::acp::state::AcpSessionId("s-p".into()),
        crate::acp::state::AgentName("claude".into()),
        None,
    );
    let (mut starts, mut updates) = (0, 0);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = fake.event_rx.recv().await.expect("connection remains open");
            let done = matches!(event, Event::ApprovalRequested { .. });
            starts += usize::from(matches!(event, Event::ToolCallStarted { .. }));
            updates += usize::from(matches!(event, Event::ToolCallUpdated { .. }));
            state.apply_event(state.last_seq + 1, event).unwrap();
            if done {
                break;
            }
        }
    })
    .await
    .expect("approval requested");
    let tool = state.in_flight_tool.expect("tool in flight");
    assert_eq!(tool.parent_tool_call_id.as_deref(), Some("req-parent"));
    assert_eq!((starts, updates), (1, 1));
    fake.agent.abort();
    fake.connection.abort();
}

/// Without a proxy the approval still sends its own start, which carries the
/// request's kind for the reducer to merge.
#[tokio::test]
async fn approval_restarts_the_tool_on_an_unproxied_stream() {
    let mut fake = spawn_fake_connection("s-u", None, false, |_| vec![]).await;
    let start = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-u","update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"Run"}}}"#;
    let ask = r#"{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s-u","toolCall":{"toolCallId":"c1","kind":"execute","rawInput":{"command":"ls"}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#;
    write_line(&fake.agent_write, start).await;
    write_line(&fake.agent_write, ask).await;
    let mut kinds = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match fake.event_rx.recv().await.expect("connection remains open") {
                Event::ToolCallStarted { tool_call } => kinds.push(tool_call.kind),
                Event::ApprovalRequested { .. } => break,
                _ => {}
            }
        }
    })
    .await
    .expect("approval requested");
    assert_eq!(kinds.len(), 2);
    assert_eq!(kinds[1], "execute");
    fake.agent.abort();
    fake.connection.abort();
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
    assert_completed_or_cancelled(agent.await);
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
        let (ready, fake) = spawn_fake_connection_raw(
            "s-x",
            None,
            false,
            hello,
            None,
            None,
            None,
            None,
            |_| vec![],
        )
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
            require_load: false,
            prior_conversation: false,
            logged_subagents: Default::default(),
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
                        release.await.unwrap();
                    }
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-handoff"}}}}"#)
                }
                Some("session/prompt") => {
                    let text = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap_or_default();
                    prompt_tx.send(text.to_string()).unwrap();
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
    let (agent, connection) = tokio::join!(agent, connection);
    for result in [agent, connection] {
        assert_completed_or_cancelled(result);
    }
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
            require_load: false,
            prior_conversation: false,
            logged_subagents: Default::default(),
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
                    prompt_tx.send(text.to_string()).unwrap();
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
        let (agent, connection) = tokio::join!(fx.agent, fx.connection);
        for result in [agent, connection] {
            assert_completed_or_cancelled(result);
        }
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
    assert_completed_or_cancelled(fx.agent.await);
    let mut reasons = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = fx.event_rx.recv().await {
            if let Event::Stopped { reason, .. } = event {
                reasons.push(reason);
            }
        }
    })
    .await
    .expect("the event stream closes after the agent exits");
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| *reason == "user_stopped")
            .count(),
        1,
        "{reasons:?}"
    );
    assert!(fx.carried.is_empty());
    fx.connection.await.unwrap();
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
    let (agent, connection) = tokio::join!(fx.agent, fx.connection);
    for result in [agent, connection] {
        assert_completed_or_cancelled(result);
    }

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
    let (agent, connection) = tokio::join!(fx.agent, fx.connection);
    for result in [agent, connection] {
        assert_completed_or_cancelled(result);
    }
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
                            "plugin_id": "p", "protocol_version": 2, "primitive_schema_version": 4, "handles": []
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
                require_load: false,
                prior_conversation: false,
                logged_subagents: Default::default(),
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
