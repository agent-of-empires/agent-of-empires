use super::*;
use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};
use crate::acp::runner_lifecycle::{LifecycleTable, ResumeKind};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::time::{timeout, Instant};

struct Runner {
    temp: tempfile::TempDir,
    frames: mpsc::UnboundedReceiver<ControlBody>,
    send: mpsc::Sender<Option<ControlBody>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Runner {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(crate::process::worker::control_socket_sibling(
            &temp.path().join("runner.sock"),
        ))
        .unwrap();
        let (send, mut receive) = mpsc::channel::<Option<ControlBody>>(256);
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                control_protocol::write_frame(
                    &mut stream,
                    &ControlBody::Hello {
                        control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                        session_id: "recovery".into(),
                    },
                )
                .await
                .unwrap();
                loop {
                    let frame = tokio::select! {
                        frame = control_protocol::read_frame(&mut stream) => match frame.unwrap() {
                            Some(frame) => frame,
                            None => break,
                        },
                        body = receive.recv() => {
                            match body {
                                Some(Some(body)) => control_protocol::write_frame(&mut stream, &body).await.unwrap(),
                                Some(None) => break,
                                None => return,
                            }
                            continue;
                        }
                    };
                    let response = match &frame {
                        ControlBody::Attach { .. } => None,
                        ControlBody::Initialize { .. } => Some(ControlBody::Initialized {
                            result: serde_json::json!({"protocolVersion": 1, "agentCapabilities": {}}),
                        }),
                        ControlBody::ResumeSession => Some(ControlBody::SessionReady {
                            acp_session_id: "native".into(),
                            result: serde_json::json!({}),
                            adapter_frames: 0,
                            turn_signals_kept: true,
                        }),
                        ControlBody::Prompt { .. } => {
                            Some(ControlBody::PromptStarted { prompt_req_id: 7 })
                        }
                        _ => None,
                    };
                    if let Some(response) = response {
                        control_protocol::write_frame(&mut stream, &response)
                            .await
                            .unwrap();
                    }
                    frames_tx.send(frame).unwrap();
                }
            }
        });
        Self {
            temp,
            frames,
            send,
            task,
        }
    }

    async fn attach(&self, in_flight: bool) -> AcpClient {
        self.attach_in(None, in_flight).await
    }

    async fn attach_in(&self, sandbox: Option<SessionSandbox>, in_flight: bool) -> AcpClient {
        let mut client = AcpClient::attach(
            self.temp.path().join("runner.sock"),
            self.temp.path().into(),
            vec![],
            "native".into(),
            in_flight,
            AcpSessionId("recovery".into()),
            sandbox.map(|sandbox| (sandbox, SandboxPathMap::default())),
            "test-agent".into(),
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
        )
        .await
        .unwrap();
        assigned(&mut client).await;
        client.test_flush_commands().await;
        client
    }

    async fn frame(&mut self) -> ControlBody {
        loop {
            let frame = timeout(Duration::from_secs(5), self.frames.recv())
                .await
                .unwrap()
                .unwrap();
            if !matches!(
                frame,
                ControlBody::Attach { .. }
                    | ControlBody::Initialize { .. }
                    | ControlBody::ResumeSession
            ) {
                return frame;
            }
        }
    }

    async fn send(&self, frame: ControlBody) {
        self.send.send(Some(frame)).await.unwrap();
    }

    async fn call(&mut self, method: &str, fields: serde_json::Value) -> serde_json::Value {
        let mut params = fields;
        params["sessionId"] = "native".into();
        self.send(ControlBody::ServerCall {
            call_id: 1,
            method: method.into(),
            params,
        })
        .await;
        match self.frame().await {
            ControlBody::ServerResult { call_id: 1, result } => result,
            other => panic!("callback failed: {other:?}"),
        }
    }

    async fn disconnect(&self, client: &mut AcpClient) {
        self.send.send(None).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while let Some(event) = client.next_event().await {
                assert!(
                    !matches!(
                        event,
                        Event::Stopped { .. } | Event::AgentStartupError { .. }
                    ),
                    "{event:?}"
                );
            }
        })
        .await
        .expect("connection loss must release watchdog senders promptly");
        assert!(client.control_loss().is_some());
    }

    async fn recover(&self, client: &AcpClient, in_flight: bool) -> AcpClient {
        let lease = LifecycleTable::new(1)
            .admit("recovery", ResumeKind::Attach)
            .unwrap();
        let mut next = client
            .reattach(
                "native".into(),
                in_flight,
                Instant::now() + Duration::from_secs(5),
                lease,
            )
            .await
            .unwrap();
        assigned(&mut next).await;
        next.test_flush_commands().await;
        next
    }

    async fn complete(&self, stop_reason: &str) {
        self.send(ControlBody::PromptCompleted {
            prompt_req_id: 7,
            outcome: PromptOutcome::Completed {
                stop_reason: Some(stop_reason.into()),
            },
        })
        .await;
    }
}

async fn assigned(client: &mut AcpClient) {
    timeout(Duration::from_secs(5), async {
        loop {
            match client.next_event().await.unwrap() {
                Event::AcpSessionAssigned { acp_session_id } => {
                    assert_eq!(acp_session_id, "native");
                    return;
                }
                Event::AgentStartupError { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
}

async fn stopped(client: &mut AcpClient) -> String {
    timeout(Duration::from_secs(5), async {
        loop {
            match client.next_event().await.unwrap() {
                Event::Stopped { reason, .. } => return reason,
                Event::AgentStartupError { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn terminal_callbacks_keep_their_ids_after_control_recovery() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new();
    let mut first = runner.attach(false).await;
    let terminal = runner
        .call(
            "terminal/create",
            serde_json::json!({"command": "echo", "args": ["retained"]}),
        )
        .await;
    let id = terminal["terminalId"].as_str().unwrap();
    runner.disconnect(&mut first).await;
    let next = runner.recover(&first, false).await;
    let fields = serde_json::json!({"terminalId": id});
    let output = runner.call("terminal/output", fields.clone()).await;
    assert_eq!(output["output"], "retained\n");
    assert_eq!(
        runner.call("terminal/wait_for_exit", fields.clone()).await["exitCode"],
        0
    );
    runner.call("terminal/release", fields.clone()).await;
    runner
        .send(ControlBody::ServerCall {
            call_id: 2,
            method: "terminal/output".into(),
            params: serde_json::json!({"sessionId": "native", "terminalId": id}),
        })
        .await;
    assert!(matches!(
        runner.frame().await,
        ControlBody::ServerError { call_id: 2, .. }
    ));
    next.shutdown().await.unwrap();
}

#[tokio::test]
async fn completed_turn_keeps_its_terminal_claim_when_eof_snapshots_it_active() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new();
    let mut first = runner.attach(false).await;
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    runner.complete("end_turn").await;
    assert_eq!(stopped(&mut first).await, "prompt_complete");
    runner.disconnect(&mut first).await;
    // EOF can observe the active flag before the prior terminal send clears it.
    let mut next = runner.recover(&first, true).await;
    runner.complete("end_turn").await;
    // A later callback proves the cached completion passed the ordered dispatcher.
    runner
        .call(
            "terminal/release",
            serde_json::json!({"terminalId": "unused"}),
        )
        .await;
    next.test_flush_commands().await;
    assert!(matches!(
        next.inbound.as_mut().unwrap().try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    runner.disconnect(&mut next).await;
    assert!(
        !next.control_loss().unwrap().turn_in_flight,
        "replayed completion must clear the recovered in-flight flag"
    );
    next.shutdown().await.unwrap();
}

#[tokio::test]
async fn unfinished_lost_turn_is_claimed_once_by_the_fallback() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new();
    let mut first = runner.attach(false).await;
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    runner.disconnect(&mut first).await;
    let loss = first.control_loss().unwrap();
    assert!(first.claim_lost_turn(loss));
    assert!(!first.claim_lost_turn(loss), "one terminal per turn");
}

#[tokio::test]
async fn cancelling_turn_recovers_with_only_the_original_grace_remaining() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new();
    let mut first = runner.attach(false).await;
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    first.cancel_prompt(None).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Cancel));
    loop {
        if matches!(
            first.next_event().await.unwrap(),
            Event::CancelRequested { .. }
        ) {
            break;
        }
    }
    // Only the Tokio cancellation timer affects this assertion.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let deadline = first
        .reattach
        .as_ref()
        .unwrap()
        .state
        .cancel_deadline
        .lock()
        .unwrap()
        .unwrap();
    runner.disconnect(&mut first).await;
    let mut next = runner.recover(&first, true).await;
    next.cancel_prompt(None).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Cancel));
    next.test_flush_commands().await;
    assert!(
        tokio::time::timeout_at(deadline - Duration::from_millis(1), next.next_event())
            .await
            .is_err(),
        "recovery must retain the remaining grace"
    );
    assert_eq!(stopped(&mut next).await, "agent_unresponsive");
    assert!(timeout(Duration::from_secs(2), next.next_event())
        .await
        .unwrap()
        .is_none());
}

/// A named cancel of an agent-initiated turn (a token, no prompt in flight)
/// whose runner write fails reports no success and publishes no `Stopped`.
#[tokio::test]
async fn a_named_cancel_of_an_agent_turn_reports_a_failed_runner_write() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let runner = Runner::new();
    let mut first = runner.attach(false).await;
    runner
        .send(ControlBody::Notify {
            method: "session/update".into(),
            params: serde_json::json!({"sessionId": "native", "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "progress"}
            }}),
        })
        .await;
    let live = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(live) = first.turns().current() {
                return live;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the agent-initiated turn must start");
    let state = Arc::clone(&first.reattach.as_ref().unwrap().state);
    // The runner is gone, so the control write fails.
    runner.send.send(None).await.unwrap();
    timeout(Duration::from_secs(5), async {
        while first.control_loss().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the client must see the runner go");
    let outcome = first.cancel_prompt(Some(live)).await;
    assert!(
        matches!(outcome, Err(AcpError::AgentExited | AcpError::NotRunning)),
        "{outcome:?}"
    );
    while let Ok(Some(event)) = timeout(Duration::from_millis(200), first.next_event()).await {
        assert!(!matches!(event, Event::Stopped { .. }), "{event:?}");
    }
    assert_eq!(state.turns.current(), Some(live));
}

#[tokio::test]
async fn silent_initial_adoption_releases_its_watchdog_on_control_loss() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let runner = Runner::new();
    let mut first = runner.attach(true).await;
    runner.disconnect(&mut first).await;
    let mut next = runner.recover(&first, true).await;
    runner.complete("end_turn").await;
    assert_eq!(stopped(&mut next).await, "prompt_complete");
    next.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovered_completion_orders_updates_and_applies_rate_limit_parking() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    for (report, stop_reason, reset_after, parked) in [
        ("rejected", "end_turn", 3600, true),
        ("rejected", "cancelled", 3600, false),
        ("allowed", "end_turn", 3600, false),
        ("rejected", "end_turn", -60, false),
        ("rejected", "error", 3600, true),
    ] {
        let mut runner = Runner::new();
        let mut first = runner.attach(false).await;
        first.send_prompt("run", &[]).await.unwrap();
        assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
        let resets_at = crate::time::Timestamp::now().as_unix_secs() + reset_after;
        runner.send(ControlBody::Notify { method: "session/update".into(), params: serde_json::json!({"sessionId": "native", "update": {
            "sessionUpdate": "usage_update", "used": 1, "size": 2, "_meta": {"_claude/rateLimit": {"status": "rejected", "resetsAt": resets_at}}
        }}) }).await;
        // The callback reply proves the pre-loss rejection was captured.
        runner
            .call(
                "terminal/release",
                serde_json::json!({"terminalId": "unused"}),
            )
            .await;
        runner.disconnect(&mut first).await;
        let mut next = runner.recover(&first, true).await;
        if report == "allowed" {
            runner.send(ControlBody::Notify { method: "session/update".into(), params: serde_json::json!({"sessionId": "native", "update": {
                "sessionUpdate": "usage_update", "used": 1, "size": 2, "_meta": {"_claude/rateLimit": {"status": report}}
            }}) }).await;
        }
        for index in 0..100 {
            runner.send(ControlBody::Notify { method: "session/update".into(), params: serde_json::json!({"sessionId": "native", "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": format!("final-{index}")}
            }}) }).await;
        }
        if stop_reason == "error" {
            runner
                .send(ControlBody::PromptCompleted {
                    prompt_req_id: 7,
                    outcome: PromptOutcome::Error {
                        code: -32000,
                        message: "rate limit exceeded".into(),
                        data: Some(serde_json::json!({"errorKind": "rate_limit"})),
                    },
                })
                .await;
        } else {
            runner.complete(stop_reason).await;
        }
        let mut chunks = Vec::new();
        let mut limited = false;
        loop {
            match timeout(Duration::from_secs(5), next.next_event())
                .await
                .unwrap()
                .unwrap()
            {
                Event::AgentMessageChunk { text, .. } => chunks.push(text),
                Event::RateLimit { info } => {
                    limited = true;
                    assert_eq!(info.resets_at.unwrap().as_unix_secs(), resets_at);
                }
                Event::Stopped { reason, .. } => {
                    assert_eq!(
                        reason,
                        if parked {
                            "rate_limited"
                        } else if stop_reason == "cancelled" {
                            "cancelled"
                        } else {
                            "prompt_complete"
                        }
                    );
                    break;
                }
                Event::AgentStartupError { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        assert_eq!(
            chunks,
            (0..100)
                .map(|index| format!("final-{index}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(limited, parked);
        if parked {
            assert!(
                timeout(Duration::from_secs(2), next.next_event())
                    .await
                    .unwrap()
                    .is_none(),
                "parking must end the event stream"
            );
        } else {
            next.test_flush_commands().await;
            next.shutdown().await.unwrap();
        }
    }
}

/// The link names the copy in the worktree by the path that the agent sees in its sandbox.
#[tokio::test]
async fn a_file_is_sent_as_a_link_to_its_copy_in_the_worktree() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let info = serde_json::json!({"enabled": true, "image": "img", "container_name": "box"});
    let sandbox = SessionSandbox {
        container_name: "box".into(),
        container_workdir: "/workspace/repo (copy)".into(),
        sandbox_info: serde_json::from_value(info).unwrap(),
        source_profile: None,
        config_path: PathBuf::new(),
    };
    let file = AttachmentBlob {
        id: "0123456789".into(),
        kind: PromptAttachmentKind::File,
        mime_type: "text/html".into(),
        name: Some("my page.html".into()),
        data: b"<p>".to_vec(),
    };
    let mut runner = Runner::new();
    let client = runner.attach_in(Some(sandbox), false).await;
    client.send_prompt("", &[file]).await.unwrap();
    let ControlBody::Prompt { request } = runner.frame().await else {
        panic!("expected the prompt");
    };
    let saved = ".aoe-attachments/1/my-page.html";
    assert_eq!(
        request["prompt"],
        serde_json::json!([{
            "type": "resource_link",
            "name": "my page.html",
            "uri": format!("file:///workspace/repo%20%28copy%29/{saved}"),
            "mimeType": "text/html",
            "size": 3,
        }])
    );
    let copy = std::fs::read(runner.temp.path().join(saved)).unwrap();
    assert_eq!(copy, b"<p>");
}

/// The runner relays the agent's error answer to `session/prompt`: the turn
/// surfaces it, returns the prompt as sent (text and attachment refs) and
/// cancels any leftover agent turn, unless it answers a cancel. The same
/// connection runs the next prompt (#5662).
#[tokio::test]
async fn rejected_prompt_over_the_runner_keeps_the_connection() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let image = AttachmentBlob {
        id: "att-1".into(),
        kind: PromptAttachmentKind::Image,
        mime_type: "image/png".into(),
        name: Some("shot.png".into()),
        data: b"png".to_vec(),
    };
    let image_block = serde_json::json!({"type": "image", "data": "cG5n", "mimeType": "image/png"});
    let text_block = |text: &str| serde_json::json!({"type": "text", "text": text});
    for (text, with_image, cancel_first, want_blocks) in [
        ("retry me", false, false, vec![text_block("retry me")]),
        (
            "look at this",
            true,
            false,
            vec![text_block("look at this"), image_block.clone()],
        ),
        ("", true, false, vec![image_block.clone()]),
        ("retry me", false, true, vec![text_block("retry me")]),
    ] {
        let attachments: &[AttachmentBlob] = if with_image {
            std::slice::from_ref(&image)
        } else {
            &[]
        };
        let mut runner = Runner::new();
        let mut client = runner.attach(false).await;
        client.send_prompt(text, attachments).await.unwrap();
        match runner.frame().await {
            ControlBody::Prompt { request } => {
                assert_eq!(
                    request["prompt"],
                    serde_json::json!(want_blocks),
                    "{text:?}"
                );
            }
            other => panic!("expected the prompt: {other:?}"),
        }
        if cancel_first {
            client.cancel_prompt(None).await.unwrap();
            assert!(matches!(runner.frame().await, ControlBody::Cancel));
        }
        runner
            .send(ControlBody::PromptCompleted {
                prompt_req_id: 7,
                outcome: PromptOutcome::Error {
                    code: -32603,
                    message: "a turn is already running".into(),
                    data: None,
                },
            })
            .await;
        let (mut surfaced, mut returned) = (false, None);
        let reason = timeout(Duration::from_secs(5), async {
            loop {
                match client.next_event().await.expect("connection remains open") {
                    Event::PromptRuntimeError { message, .. } => {
                        surfaced = message.contains("a turn is already running");
                    }
                    Event::PromptRejected {
                        text, attachments, ..
                    } => returned = Some((text, attachments)),
                    Event::Stopped { reason, .. } => return reason,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        if cancel_first {
            assert_eq!(reason, "cancelled");
            assert!(!surfaced && returned.is_none());
        } else {
            assert_eq!(reason, "prompt_rejected");
            assert!(surfaced);
            let refs: Vec<_> = attachments.iter().map(AttachmentBlob::to_ref).collect();
            assert_eq!(returned, Some((text.to_string(), refs)), "{text:?}");
            // The rejection clears a turn the agent may still be running.
            assert!(matches!(runner.frame().await, ControlBody::Cancel));
        }

        client.send_prompt("again", &[]).await.unwrap();
        assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
        runner.complete("end_turn").await;
        assert_eq!(stopped(&mut client).await, "prompt_complete");
        assert!(client.control_loss().is_none());
        client.shutdown().await.unwrap();
    }
}
