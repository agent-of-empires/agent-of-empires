use super::*;
use crate::acp::control_protocol::{self, ControlBody, PromptOutcome};
use crate::acp::runner_lifecycle::{LifecycleTable, ResumeKind};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::time::{timeout, Instant};

struct Runner {
    frames: mpsc::UnboundedReceiver<ControlBody>,
    send: mpsc::Sender<Option<ControlBody>>,
    task: tokio::task::JoinHandle<()>,
    actor: crate::acp::supervisor::test_support::RetainedControlPeer,
    _home: crate::session::test_support::AppDirGuard,
    temp: tempfile::TempDir,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Runner {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let listener = UnixListener::bind(crate::process::worker::control_socket_sibling(
            &temp.path().join("runner.sock"),
        ))
        .unwrap();
        let actor = crate::acp::supervisor::test_support::RetainedControlPeer::new(
            "recovery",
            temp.path(),
            7,
            "native",
            crate::process::worker::control_socket_sibling(&temp.path().join("runner.sock")),
        )
        .await;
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
                            native_channel: control_protocol::NativeChannelAvailability::Available,
                            adapter_frames: 0,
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
            actor,
            _home: home,
        }
    }

    async fn attach(&self, in_flight: bool) -> AcpClient {
        let mut client = AcpClient::attach(
            self.actor.record.socket_path.clone(),
            self.temp.path().into(),
            vec![],
            "native".into(),
            in_flight,
            false,
            AcpSessionId("recovery".into()),
            None,
            "test-agent".into(),
            None,
            None,
            None,
            None,
            None,
            false,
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
                Event::AcpSessionAssigned {
                    acp_session_id,
                    connection_ready,
                    ..
                } => {
                    assert_eq!(acp_session_id, "native");
                    assert!(connection_ready);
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
                Event::Stopped { reason } => return reason,
                Event::AgentStartupError { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_callbacks_keep_their_ids_after_control_recovery() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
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
#[serial_test::serial]
async fn completed_turn_keeps_its_terminal_claim_when_eof_snapshots_it_active() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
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
#[serial_test::serial]
async fn terminal_publication_survives_eof_while_the_event_channel_is_full() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    for (local, limited, cancel) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, true, false),
        (false, true, true),
    ] {
        let mut runner = Runner::new().await;
        let mut first = runner.attach(!local).await;
        if local {
            first.send_prompt("run", &[]).await.unwrap();
            assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
            // The turn's start must not take a slot the full channel is counted from.
            assert!(matches!(
                first.next_event().await.unwrap(),
                Event::TurnStarted { .. }
            ));
        }
        let state = Arc::clone(&first.reattach.as_ref().unwrap().state);
        if cancel {
            first.cancel_prompt(None).await.unwrap();
            assert!(matches!(runner.frame().await, ControlBody::Cancel));
            while !matches!(
                first.next_event().await,
                Some(Event::CancelRequested { .. })
            ) {}
        }
        let capacity = first.inbound.as_ref().unwrap().max_capacity();
        let queued = capacity + if cancel { 2 } else { 0 };
        for index in 0..queued {
            runner
                .send(ControlBody::Notify {
                    method: "session/update".into(),
                    params: serde_json::json!({"sessionId": "native", "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": format!("queued-{index}")}
                    }}),
                })
                .await;
        }
        if limited {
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
            runner.complete("end_turn").await;
        }
        let claim = first
            .reattach
            .as_ref()
            .unwrap()
            .state
            .terminal_claim
            .clone();
        timeout(Duration::from_secs(5), async {
            while !claim.claimed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if cancel {
            assert!(
                !claim.failed(),
                "the completion marker has not reached the dispatcher"
            );
            let turn = claim.current_turn();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(30)).await;
            tokio::time::resume();
            timeout(Duration::from_secs(5), async {
                while state.cancel_deadline.lock().unwrap().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(claim.current_turn(), turn);
        }
        assert_eq!(first.inbound.as_ref().unwrap().len(), capacity);
        runner.send.send(None).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while first.control_loss().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the transport must close while terminal publication is backpressured");
        // EOF may still snapshot the turn as active; if recovery then fails,
        // the fallback must not end the claimed turn a second time.
        let loss = control::ControlLoss {
            turn_in_flight: true,
            ..first.control_loss().unwrap()
        };
        assert!(!first.claim_lost_turn(loss));
        if cancel {
            assert!(first.control_loss().unwrap().turn_in_flight);
        }
        let mut terminals = 0;
        let mut rate_limits = 0;
        timeout(Duration::from_secs(5), async {
            while let Some(event) = first.next_event().await {
                terminals += usize::from(matches!(event, Event::Stopped { .. }));
                rate_limits += usize::from(matches!(event, Event::RateLimit { .. }));
            }
        })
        .await
        .unwrap();
        let task = first.connection_task.lock().unwrap().take().unwrap();
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let mut next = runner.recover(&first, true).await;
        runner.complete("end_turn").await;
        runner
            .call(
                "terminal/release",
                serde_json::json!({"terminalId": "unused"}),
            )
            .await;
        next.test_flush_commands().await;
        while let Ok(event) = next.inbound.as_mut().unwrap().try_recv() {
            terminals += usize::from(matches!(event, Event::Stopped { .. }));
        }
        assert_eq!(
            terminals, 1,
            "a terminal claimed before EOF must reach the drain exactly once"
        );
        assert_eq!(rate_limits, usize::from(limited));
        next.shutdown().await.unwrap();
    }
}

#[tokio::test]
#[serial_test::serial]
async fn unfinished_lost_turn_is_claimed_once_by_the_fallback() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
    let mut first = runner.attach(false).await;
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    runner.disconnect(&mut first).await;
    let loss = first.control_loss().unwrap();
    assert!(first.claim_lost_turn(loss));
    assert!(!first.claim_lost_turn(loss), "one terminal per turn");
}

#[tokio::test]
#[serial_test::serial]
async fn cancelling_turn_recovers_with_only_the_original_grace_remaining() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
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

/// An unconditional cancel does not wait for the connection loop's reply, so a
/// stalled cancel send cannot hold the caller.
#[tokio::test]
async fn unconditional_cancel_returns_while_the_send_is_stalled() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
    let first = runner.attach(false).await;
    let state = Arc::clone(&first.reattach.as_ref().unwrap().state);
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    let _gate = state.cancel_send_gate.write().await;
    let outcome = timeout(Duration::from_secs(5), first.cancel_prompt(None))
        .await
        .expect("an unconditional cancel must not await the stalled send")
        .unwrap();
    assert_eq!(outcome, CancelOutcome::Requested);
}

/// A named cancel of an agent-initiated turn (a token, no prompt in flight)
/// whose runner write fails reports no success and publishes no `Stopped`.
#[tokio::test]
async fn a_named_cancel_of_an_agent_turn_reports_a_failed_runner_write() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let runner = Runner::new().await;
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
    // Ordered control loss must refuse cancellation without publishing a terminal.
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
        matches!(outcome, Err(AcpError::ConnectionUnavailable(_))),
        "{outcome:?}"
    );
    while let Ok(Some(event)) = timeout(Duration::from_millis(200), first.next_event()).await {
        assert!(!matches!(event, Event::Stopped { .. }), "{event:?}");
    }
    assert_eq!(state.turns.current(), Some(live));
}

/// A named cancel of a prompted turn whose runner write fails leaves the turn
/// unescalated: no deadline and no published cancel state survive to stop it.
#[tokio::test]
async fn a_failed_named_cancel_of_a_prompted_turn_arms_no_escalation() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let mut runner = Runner::new().await;
    let mut first = runner.attach(false).await;
    let state = Arc::clone(&first.reattach.as_ref().unwrap().state);
    first.send_prompt("run", &[]).await.unwrap();
    assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
    let live = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(live) = first.turns().current() {
                return live;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the prompted turn must start");
    // The cancel is parked at the send gate while the runner goes, so its
    // write fails.
    let gate = state.cancel_send_gate.write().await;
    let lose_runner = async {
        timeout(Duration::from_secs(5), async {
            while !state.turns.is_cancelling(live) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancel must claim the turn");
        runner.send.send(None).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while first.control_loss().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the client must see the runner go");
        drop(gate);
    };
    let (outcome, ()) = tokio::join!(first.cancel_prompt(Some(live)), lose_runner);
    assert!(
        matches!(outcome, Err(AcpError::AgentExited | AcpError::NotRunning)),
        "{outcome:?}"
    );
    assert!(
        state.cancel_deadline.lock().unwrap().is_none(),
        "a failed named cancel must not leave an escalation deadline"
    );
    while let Ok(Some(event)) = timeout(Duration::from_millis(200), first.next_event()).await {
        assert!(!matches!(event, Event::CancelRequested { .. }), "{event:?}");
    }
}

/// A named cancel of an agent-initiated turn ends only the turn it claimed:
/// the tracker keeps the identity of one that begins while the control write
/// is in flight. The fold still goes idle (#6226), which this test does not cover.
#[tokio::test]
async fn a_named_idle_cancel_leaves_the_tracker_of_a_turn_that_began_during_its_write() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let runner = Runner::new().await;
    let first = runner.attach(false).await;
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
    let gate = state.cancel_send_gate.write().await;
    let replace = async {
        timeout(Duration::from_secs(5), async {
            while !state.turns.is_cancelling(live) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancel must claim the turn");
        let next = state.turns.begin_for_test();
        drop(gate);
        next
    };
    let (outcome, next) = tokio::join!(first.cancel_prompt(Some(live)), replace);
    assert_eq!(outcome.unwrap(), CancelOutcome::CancelledIdle);
    assert_eq!(state.turns.current(), Some(next));
}

/// A control loss while the first cancel is still being sent keeps its
/// escalation: the recovered turn ends at the original deadline.
#[tokio::test]
#[serial_test::serial]
async fn cancel_armed_before_its_send_survives_control_loss_mid_send() {
    #[derive(Debug, Clone, Copy)]
    enum Cancel {
        Local,
        Adopted,
        SilentOrphan,
    }
    for case in [Cancel::Local, Cancel::Adopted, Cancel::SilentOrphan] {
        let _env = match case {
            Cancel::SilentOrphan => crate::session::test_support::EnvGuard::set(&[
                ("AOE_SILENT_ORPHAN_GRACE_MS", "50"),
                ("AOE_SILENT_ORPHAN_CHECK_INTERVAL_MS", "10"),
            ]),
            Cancel::Local | Cancel::Adopted => crate::session::test_support::EnvGuard::read_lock(),
        };
        let mut runner = Runner::new().await;
        let mut first = runner.attach(matches!(case, Cancel::Adopted)).await;
        let state = Arc::clone(&first.reattach.as_ref().unwrap().state);
        let gate = state.cancel_send_gate.write().await;
        if !matches!(case, Cancel::Adopted) {
            first.send_prompt("run", &[]).await.unwrap();
            assert!(matches!(runner.frame().await, ControlBody::Prompt { .. }));
        }
        match case {
            Cancel::SilentOrphan => {
                runner
                    .send(ControlBody::Notify {
                        method: "session/update".into(),
                        params: serde_json::json!({"sessionId": "native", "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "progress"}
                        }}),
                    })
                    .await;
            }
            Cancel::Local | Cancel::Adopted => {
                // The reply waits on the held send, so only the command is delivered.
                let (respond_to, _) = oneshot::channel();
                first
                    .send_cmd(ClientCmd::Cancel {
                        expect: None,
                        respond_to,
                    })
                    .await
                    .unwrap();
            }
        }
        let deadline = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(deadline) = *state.cancel_deadline.lock().unwrap() {
                    return deadline;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case:?}: no deadline while the cancel send is held"));
        while let Ok(frame) = runner.frames.try_recv() {
            assert!(
                !matches!(frame, ControlBody::Cancel),
                "{case:?}: the held cancel must not reach the runner"
            );
        }
        // Only the Tokio cancellation timer affects the grace assertion.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        runner.disconnect(&mut first).await;
        drop(gate);
        let mut next = runner.recover(&first, true).await;
        next.test_flush_commands().await;
        assert!(
            tokio::time::timeout_at(deadline - Duration::from_millis(1), next.next_event())
                .await
                .is_err(),
            "{case:?}: recovery must retain the remaining grace"
        );
        assert_eq!(stopped(&mut next).await, "agent_unresponsive", "{case:?}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn silent_initial_adoption_releases_its_watchdog_on_control_loss() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    let runner = Runner::new().await;
    let mut first = runner.attach(true).await;
    runner.disconnect(&mut first).await;
    let mut next = runner.recover(&first, true).await;
    runner.complete("end_turn").await;
    assert_eq!(stopped(&mut next).await, "prompt_complete");
    next.shutdown().await.unwrap();
}

#[tokio::test]
#[serial_test::serial]
async fn recovered_completion_orders_updates_and_applies_rate_limit_parking() {
    let _env = crate::session::test_support::EnvGuard::read_lock();
    for (report, stop_reason, reset_after, parked) in [
        ("rejected", "end_turn", 3600, true),
        ("rejected", "cancelled", 3600, false),
        ("allowed", "end_turn", 3600, false),
        ("rejected", "end_turn", -60, false),
        ("rejected", "error", 3600, true),
    ] {
        let mut runner = Runner::new().await;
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
                Event::Stopped { reason } => {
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
        runner
            .call(
                "terminal/release",
                serde_json::json!({"terminalId": "unused"}),
            )
            .await;
        assert!(next.connection_ready());
        next.test_flush_commands().await;
        next.shutdown().await.unwrap();
        if parked {
            assert!(
                timeout(Duration::from_secs(2), next.next_event())
                    .await
                    .unwrap()
                    .is_none(),
                "explicit shutdown must end the event stream"
            );
        }
    }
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
        let mut runner = Runner::new().await;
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
                    Event::Stopped { reason } => return reason,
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
