//! Control recovery preserves the original resources and turn ownership.

#![cfg(unix)]
use crate::acp::acp_client::{control, AcpClient, CancelGrace, SdkTestOptions, SessionState};
use crate::acp::control_protocol::{ControlBody, PromptCompletedMarker};
use crate::acp::establishment::NativeRequestScope;
use crate::acp::event_sender::EventScope;
use crate::acp::event_store::{AttachmentBlob, StoredEvent};
use crate::acp::protocol::{AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId};
use crate::acp::runner_lifecycle::RunnerIdentity;
use crate::acp::state::{Event, NativeEventOrigin};
use crate::daemon::PromptAttachmentKind;
use crate::process::runner::test_support::managed_runner::RunnerInspection;
use crate::server::managed::{with_managed, ManagedClient, ManagedScope, NativePeer};
use futures_util::FutureExt as _;
use serde_json::{json, Value};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, timeout_at, Instant};

const BOUND: Duration = Duration::from_secs(15);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(BOUND, future)
        .await
        .expect("actual recovery boundary completes")
}

/// Drive the daemon's automatic recovery, including its acknowledgement of the old lease.
pub(super) async fn reconcile_until<T>(
    state: &Arc<crate::server::AppState>,
    predecessor: &crate::acp::runner_lifecycle::Lease,
    witness: impl Future<Output = T>,
) -> T {
    use crate::server::acp_reconciler::{reconcile_acp_workers, ReapCadence};

    let mut attempted = std::collections::HashSet::from([predecessor.session_id().to_owned()]);
    let mut cadence = ReapCadence::default();
    let mut respawn_history = Default::default();
    let mut parked = Default::default();
    let mut deferred = Default::default();
    let mut stop_notified = Default::default();
    tokio::pin!(witness);
    loop {
        let tick = Box::pin(reconcile_acp_workers(
            state,
            &mut attempted,
            &mut cadence,
            &mut respawn_history,
            &mut parked,
            &mut deferred,
            &mut stop_notified,
        ));
        tokio::pin!(tick);
        tokio::select! {
            result = &mut witness => {
                // In-flight reconciliation keeps its real construction custody.
                tick.await;
                return result;
            }
            () = &mut tick => {}
        }
        tokio::select! {
            result = &mut witness => return result,
            () = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

#[derive(Clone)]
struct OriginalPrompt {
    request: Value,
    scope: NativeRequestScope,
    window: AcpPromptWindowId,
    origin: NativeEventOrigin,
    prefix: u64,
}

impl OriginalPrompt {
    fn id(&self) -> i64 {
        self.request["id"]
            .as_i64()
            .expect("runner allocates a numeric Native prompt ID")
    }
}

struct Runner {
    client: ManagedClient,
    native: NativePeer,
    requests: mpsc::UnboundedReceiver<Value>,
    controls: mpsc::UnboundedReceiver<ControlBody>,
    inspection: RunnerInspection,
    directory: Arc<tempfile::TempDir>,
    store: Arc<crate::acp::event_store::EventStore>,
    sid: String,
    callback: u64,
    events: Vec<Event>,
}

impl Runner {
    async fn new(scope: &mut ManagedScope) -> Self {
        let directory = scope.tempdir();
        let name = std::thread::current().name().unwrap().to_owned();
        let inspection = scope.inspect_next_runner(&name);
        let sid = format!("native-{}", uuid::Uuid::new_v4());
        let selected = sid.clone();
        let (seen, requests) = mpsc::unbounded_channel();
        let (control_tx, controls) = mpsc::unbounded_channel();
        scope.configure_sdk(SdkTestOptions {
            control_output: Some(control_tx),
            ..Default::default()
        });
        let (config, native) =
            scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                seen.send(request.clone()).unwrap();
                match request["method"].as_str().unwrap() {
                    "initialize" => Some(json!({
                        "jsonrpc":"2.0", "id":request["id"],
                        "result":{"protocolVersion":1,"agentCapabilities":{}}
                    })),
                    "session/new" => Some(json!({
                        "jsonrpc":"2.0", "id":request["id"],
                        "result":{"sessionId":selected}
                    })),
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], selected);
                        None
                    }
                    "session/cancel" => {
                        assert_eq!(request["params"]["sessionId"], selected);
                        None
                    }
                    method => panic!("unexpected Native operation: {method}"),
                }
            });
        let client = scope
            .spawn(config, format!("recovery-{sid}"))
            .await
            .unwrap();
        client.ready().await;
        let store = Arc::clone(&scope.state.acp_event_store);
        let mut runner = Self {
            client,
            native,
            requests,
            controls,
            inspection,
            directory,
            store,
            sid,
            callback: 0,
            events: Vec::new(),
        };
        runner.assert_owner().await;
        runner.assigned().await;
        assert_eq!(runner.native.requests(), ["initialize", "session/new"]);
        runner
    }

    fn actual(&self) -> Arc<AcpClient> {
        self.client.actual()
    }

    fn state(&self) -> Arc<SessionState> {
        self.actual().test_session_state()
    }

    async fn advance_tool_pane_generation(&self, scope: &ManagedScope) -> u64 {
        let mut row = scope
            .state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == self.client.id)
            .unwrap()
            .clone();
        let generation = {
            let storage = crate::session::Storage::open_reference(&row.source_profile).unwrap();
            let _lifecycle = storage.acquire_instance_lifecycle_lock(&row.id).unwrap();
            row.advance_auxiliary_generation_in(&storage).unwrap()
        };
        let mut rows = scope.state.instances.write().await;
        *rows
            .iter_mut()
            .find(|row| row.id == self.client.id)
            .unwrap() = row;
        generation
    }

    async fn assert_owner(&self) -> RunnerIdentity {
        let owner = self.actual().connected_runner().unwrap();
        assert_ne!(owner.pid, std::process::id());
        let record = bounded(async {
            loop {
                match crate::process::worker_registry::load_strict(&self.client.id) {
                    Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {
                        tokio::task::yield_now().await;
                    }
                    result => {
                        break result
                            .unwrap()
                            .expect("actual owned runner has registry custody")
                    }
                }
            }
        })
        .await;
        assert_eq!(RunnerIdentity::from_record(&record), owner);
        let birth = crate::process::process_birth_identity(owner.pid)
            .unwrap()
            .expect("same original physical runner remains live");
        assert_eq!(
            owner.birth_fingerprint,
            Some(crate::process::process_birth_fingerprint(&birth))
        );
        owner
    }

    fn observe_controls(&mut self) {
        let (send, receive) = mpsc::unbounded_channel();
        *self
            .actual()
            .test_connection_state()
            .test_control_output
            .lock()
            .unwrap() = Some(send);
        self.controls = receive;
    }

    async fn recv(&mut self) -> Event {
        let event = bounded(self.client.next_event())
            .await
            .expect("actual managed publication remains available");
        if let Event::AgentStartupError { message, .. } = &event {
            panic!("unexpected startup failure: {message}");
        }
        self.events.push(event.clone());
        event
    }

    async fn assigned(&mut self) {
        loop {
            if let Event::AcpSessionAssigned {
                acp_session_id,
                connection_ready,
                ..
            } = self.recv().await
            {
                assert_eq!(acp_session_id, self.sid);
                assert!(connection_ready);
                assert_eq!(self.actual().selected_native_session(), self.sid);
                assert!(self
                    .actual()
                    .establishment_projection()
                    .unwrap()
                    .applied()
                    .is_some());
                return;
            }
        }
    }

    async fn native_request(&mut self, method: &str) -> Value {
        bounded(async {
            loop {
                let request = self
                    .requests
                    .recv()
                    .await
                    .expect("actual Native reader remains live");
                if request["method"] == method {
                    return request;
                }
                assert!(
                    matches!(
                        request["method"].as_str(),
                        Some("initialize" | "session/new")
                    ),
                    "unexpected queued Native operation while awaiting {method}: {request}"
                );
            }
        })
        .await
    }

    async fn start(&mut self, text: &str) -> OriginalPrompt {
        self.start_with_attachments(text, &[]).await
    }

    async fn start_with_attachments(
        &mut self,
        text: &str,
        attachments: &[AttachmentBlob],
    ) -> OriginalPrompt {
        let prefix = self.store.highest_seq(&self.client.id).unwrap();
        self.client.send_prompt(text, attachments).await.unwrap();
        let request = self.native_request("session/prompt").await;
        let control = self.actual().test_control();
        let (scope, window) = bounded(async {
            loop {
                let frozen = {
                    let completion = control.completion.lock().unwrap();
                    match &*completion {
                        control::PromptCompletion::Pending {
                            prompt_req_id: Some(id),
                            scope,
                            window_id: Some(window),
                            ..
                        } if Some(*id) == request["id"].as_i64() => Some((scope.clone(), *window)),
                        _ => None,
                    }
                };
                if let Some(frozen) = frozen {
                    break frozen;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let receipt = self
            .actual()
            .establishment_projection()
            .unwrap()
            .receipt_snapshot()
            .unwrap();
        let origin = scope.origin(Some(receipt.as_ref())).unwrap();
        assert_eq!(scope.owner(), Some(self.assert_owner().await));
        assert_eq!(origin.owner, self.actual().connected_runner());
        assert!(scope.correlation().is_some());
        OriginalPrompt {
            request,
            scope,
            window,
            origin,
            prefix,
        }
    }

    async fn adopt(mut self, scope: &mut ManagedScope, original: &OriginalPrompt) -> Self {
        let owner = self.assert_owner().await;
        let (send, receive) = mpsc::unbounded_channel();
        scope.configure_sdk(SdkTestOptions {
            control_output: Some(send),
            ..Default::default()
        });
        self.client = scope.adopt(self.client, true).await;
        self.controls = receive;
        self.client.ready().await;
        self.assigned().await;
        assert_eq!(self.assert_owner().await, owner);
        let control = self.actual().test_control();
        let completion = control.completion.lock().unwrap();
        let control::PromptCompletion::Adopted(Some(head)) = &*completion else {
            panic!("actual adoption must retain the genuine in-flight Native head");
        };
        assert_eq!(head.prompt_req_id, original.id());
        assert_eq!(head.scope, original.scope);
        assert_eq!(head.window_id, original.window);
        drop(completion);
        self
    }

    async fn close_control(&self) -> Arc<AcpClient> {
        let actual = self.actual();
        let owner = self.assert_owner().await;
        let closed = self.inspection.query("close-control").await;
        assert!(closed["closed_attachment"].as_u64().is_some());
        bounded(async {
            while actual.control_loss().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(actual.connected_runner(), Some(owner));
        actual
    }

    async fn recover(&mut self, previous: &Arc<AcpClient>) {
        let owner = previous.connected_runner().unwrap();
        let state = previous.test_session_state();
        let lease = self.client.lease.clone();
        self.client.refresh_after_control_loss().await;
        assert!(!Arc::ptr_eq(previous, &self.actual()));
        assert_eq!(self.client.lease, lease);
        assert_eq!(self.assert_owner().await, owner);
        assert!(Arc::ptr_eq(&state, &self.state()));
        self.observe_controls();
        self.assigned().await;
        bounded(previous.observe_sdk_task()).await.unwrap();
        self.client.test_flush_commands().await;
    }

    async fn reply(&self, original: &OriginalPrompt, reason: &str) {
        self.native
            .send(json!({
                "jsonrpc":"2.0", "id":original.request["id"], "result":{"stopReason":reason}
            }))
            .await;
    }

    async fn quota(&self, original: &OriginalPrompt) {
        self.native
            .send(json!({
                "jsonrpc":"2.0", "id":original.request["id"],
                "error":{"code":-32000,"message":"rate limit exceeded",
                    "data":{"errorKind":"rate_limit","privateTokenMarker":"must-not-leak"}}
            }))
            .await;
    }

    async fn update(&self, update: Value) {
        self.native
            .send(json!({
                "jsonrpc":"2.0","method":"session/update",
                "params":{"sessionId":self.sid,"update":update}
            }))
            .await;
    }

    async fn call(&mut self, method: &str, mut params: Value) -> Value {
        self.callback += 1;
        let id = format!("recovery-callback-{}", self.callback);
        params["sessionId"] = self.sid.clone().into();
        self.native
            .send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let reply = bounded(self.native.reply()).await;
        assert_eq!(reply["id"], id);
        reply
    }

    async fn barrier(&mut self) {
        self.callback += 1;
        let id = format!("ordered-denial-{}", self.callback);
        let forbidden = self.directory.path().join(&id);
        assert!(!forbidden.exists());
        self.native.send(json!({
            "jsonrpc":"2.0","id":id,"method":"fs/write_text_file",
            "params":{"sessionId":"not-the-selected-session","path":forbidden,"content":"forbidden"}
        })).await;
        let denied = bounded(self.native.reply()).await;
        assert_eq!(denied["id"], id);
        assert_eq!(denied["error"]["code"], -32602);
        assert!(!forbidden.exists());
    }

    async fn cancel(&mut self) -> NativeRequestScope {
        self.client.cancel_prompt(None).await.unwrap();
        let scope = self.observe_cancel().await;
        assert_eq!(scope.owner(), Some(self.assert_owner().await));
        scope
    }

    async fn observe_cancel(&mut self) -> NativeRequestScope {
        let frame = bounded(async {
            loop {
                let frame = self
                    .controls
                    .recv()
                    .await
                    .expect("actual control output observer");
                if matches!(frame, ControlBody::Cancel { .. }) {
                    break frame;
                }
            }
        })
        .await;
        let ControlBody::Cancel { scope } = frame else {
            unreachable!()
        };
        assert!(scope.correlation().is_some());
        self.native_request("session/cancel").await;
        scope
    }

    async fn event_since(&mut self, start: usize, wanted: impl Fn(&Event) -> bool) -> usize {
        bounded(async {
            loop {
                if let Some(index) = self.events[start..].iter().position(&wanted) {
                    return start + index;
                }
                self.recv().await;
            }
        })
        .await
    }

    async fn stopped_since(&mut self, start: usize, expected: &str) -> usize {
        let index = self
            .event_since(start, |event| matches!(event, Event::Stopped { .. }))
            .await;
        assert!(
            matches!(&self.events[index], Event::Stopped { reason, .. } if reason == expected),
            "unexpected terminal: {:?}",
            self.events[index]
        );
        index
    }

    fn drain_observer(&mut self) {
        while let Ok(event) = self.client.try_recv() {
            assert!(!matches!(event, Event::AgentStartupError { .. }));
            self.events.push(event);
        }
    }

    fn assert_original(
        &self,
        original: &OriginalPrompt,
        outcome: AcpOriginalRequestResult,
        scope: EventScope,
    ) {
        let stored = self
            .store
            .replay_from(&self.client.id, original.prefix)
            .unwrap();
        let terminals: Vec<_> = stored
            .iter()
            .filter(|stored| {
                matches!(stored.event.as_ref(), Event::Stopped { .. })
                    && stored.metadata.native_prompt_id == Some(original.id())
            })
            .collect();
        assert_eq!(
            terminals.len(),
            1,
            "the exact original Native result publishes once"
        );
        let metadata = &terminals[0].metadata;
        assert_eq!(metadata.scope, scope);
        assert_eq!(metadata.native_origin, Some(original.origin));
        assert_eq!(
            metadata.operation.unwrap().correlation,
            original.scope.correlation().unwrap()
        );
        assert_eq!(metadata.operation.unwrap().outcome, Some(outcome));
        assert_eq!(
            metadata.prompt_observation,
            Some(AcpPromptObservation::Written {
                window_id: original.window
            })
        );
        assert!(!metadata.host_action);
        assert!(!serde_json::to_string(&self.events)
            .unwrap()
            .contains("must-not-leak"));
    }

    async fn assert_cancel_grace(&self, original: &CancelGrace) {
        let state = self.state();
        let grace = state
            .cancel_deadline
            .lock()
            .unwrap()
            .clone()
            .expect("retained cancellation grace");
        assert_eq!(grace.deadline, original.deadline);
        assert_eq!(grace.turn, original.turn);
        assert_eq!(grace.turn, state.terminal_claim.current_turn());
        let before = original
            .scope
            .as_ref()
            .expect("genuine Native cancel context");
        let after = grace
            .scope
            .as_ref()
            .expect("genuine recovered Native cancel context");
        assert_eq!(after.scope, before.scope);
        assert_eq!(after.receipt, before.receipt);
        assert_eq!(after.origin(), before.origin());
        assert_eq!(after.correlation(), before.correlation());
        assert_eq!(after.scope.owner(), Some(self.assert_owner().await));
        assert!(after.correlation().is_some());
        assert!(after.receipt.is_some());
    }

    async fn no_terminal_before(&mut self, deadline: Instant) {
        loop {
            match timeout_at(deadline, self.client.next_event()).await {
                Err(_) => return,
                Ok(Some(event)) => {
                    assert!(
                        !matches!(
                            event,
                            Event::Stopped { .. } | Event::AgentStartupError { .. }
                        ),
                        "{event:?}"
                    );
                    self.events.push(event);
                }
                Ok(None) => panic!("the recovered actor ended before its original grace"),
            }
        }
    }

    async fn finish_cancel(
        &mut self,
        grace: &CancelGrace,
        start: usize,
        prefix: u64,
    ) -> StoredEvent {
        self.stopped_since(start, "agent_unresponsive").await;
        bounded(self.actual().observe_sdk_task()).await.unwrap();
        self.shutdown().await;
        self.assert_cancel_terminal(grace, prefix)
    }

    fn assert_cancel_terminal(&self, grace: &CancelGrace, prefix: u64) -> StoredEvent {
        let mut terminals = self
            .store
            .replay_from(&self.client.id, prefix)
            .unwrap()
            .into_iter()
            .filter(|stored| {
                matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "agent_unresponsive")
            });
        let terminal = terminals.next().expect("escalation persists its terminal");
        assert!(
            terminals.next().is_none(),
            "the retained turn escalates exactly once"
        );
        let operation = terminal
            .metadata
            .operation
            .expect("the retained cancel operation owns escalation");
        assert_eq!(
            operation.correlation,
            grace.scope.as_ref().unwrap().correlation().unwrap()
        );
        assert_eq!(
            operation.outcome, None,
            "timeout cannot forge a positive Native result"
        );
        assert_eq!(terminal.metadata.native_prompt_id, None);
        assert_eq!(
            self.events
                .iter()
                .filter(|event| matches!(event,
            Event::Stopped { reason, .. } if reason == "agent_unresponsive"))
                .count(),
            1
        );
        terminal
    }

    async fn shutdown(&mut self) {
        self.client.shutdown().await.unwrap();
        self.drain_observer();
        assert!(!self
            .events
            .iter()
            .any(|event| matches!(event, Event::AgentStartupError { .. })));
    }
}

async fn armed(state: &Arc<SessionState>) -> CancelGrace {
    bounded(async {
        loop {
            if let Some(grace) = state.cancel_deadline.lock().unwrap().clone() {
                break grace;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

#[cfg(all(debug_assertions, unix))]
#[tokio::test]
#[serial_test::serial]
async fn terminal_callbacks_wait_for_original_registry_authority() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            bounded(runner.actual().test_terminal_registry_contention(
                &runner.client.id,
                runner.directory.path().to_owned(),
                Instant::now() + BOUND,
            ))
            .await;
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_callbacks_keep_their_ids_after_control_recovery() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let created = runner
                .call(
                    "terminal/create",
                    json!({"command":"echo","args":["retained"]}),
                )
                .await;
            assert!(created.get("error").is_none(), "{created}");
            let id = created["result"]["terminalId"].as_str().unwrap().to_owned();
            let old = runner.close_control().await;
            runner.recover(&old).await;
            let fields = json!({"terminalId":id});
            let exited = runner.call("terminal/wait_for_exit", fields.clone()).await;
            assert_eq!(exited["result"]["exitCode"], 0);
            let output = runner.call("terminal/output", fields.clone()).await;
            assert_eq!(output["result"]["output"], "retained\n");
            let released = runner.call("terminal/release", fields.clone()).await;
            assert!(released.get("error").is_none(), "{released}");
            let missing = runner.call("terminal/output", fields).await;
            assert!(
                missing.get("error").is_some(),
                "released original terminal must not reappear: {missing}"
            );
            assert_eq!(runner.native.requests(), ["initialize", "session/new"]);
            assert!(!runner
                .events
                .iter()
                .any(|event| matches!(event, Event::Stopped { .. })));
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn completed_turn_keeps_its_terminal_claim_when_eof_snapshots_it_active() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner
                .start("complete before the active snapshot is cleared")
                .await;
            let state = runner.state();
            let turn = state.terminal_claim.current_turn();
            let (entered, reached) = oneshot::channel();
            let (release, released) = oneshot::channel();
            assert!(state
                .terminal_before_clear
                .lock()
                .unwrap()
                .replace((entered, released))
                .is_none());
            let start = runner.events.len();
            runner.reply(&original, "end_turn").await;
            bounded(reached).await.unwrap();
            runner.stopped_since(start, "prompt_complete").await;
            assert!(state.terminal_claim.claimed());
            assert_eq!(state.terminal_claim.current_turn(), turn);
            runner.assert_original(
                &original,
                AcpOriginalRequestResult::Succeeded,
                EventScope::OperationCurrent,
            );
            let old = runner.close_control().await;
            assert!(
                old.control_loss().unwrap().turn_in_flight,
                "actual EOF captures the active flag before original publication cleanup"
            );
            assert!(!old.claim_lost_turn(old.control_loss().unwrap()));
            release.send(()).unwrap();
            runner.recover(&old).await;
            runner.barrier().await;
            runner.client.test_flush_commands().await;
            runner.drain_observer();
            assert_eq!(
                runner
                    .events
                    .iter()
                    .filter(|event| matches!(event, Event::Stopped { .. }))
                    .count(),
                1
            );
            assert_eq!(state.terminal_claim.current_turn(), turn);
            let replayed = runner.close_control().await;
            assert!(
                !replayed.control_loss().unwrap().turn_in_flight,
                "replayed completion cannot keep the recovered turn active"
            );
            runner.recover(&replayed).await;
            runner.assert_original(
                &original,
                AcpOriginalRequestResult::Succeeded,
                EventScope::OperationCurrent,
            );
            assert_eq!(
                runner
                    .native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn relayed_original_terminal_keeps_local_or_adopted_authority_through_eof() {
    with_managed(|scope| {
        Box::pin(async move {
            for (local, limited, cancel) in [
                (true, false, false),
                (false, false, false),
                (true, true, false),
                (false, true, false),
                (false, true, true),
            ] {
                let mut runner = Runner::new(scope).await;
                let original = runner
                    .start("real original under publication backpressure")
                    .await;
                if !local {
                    runner = runner.adopt(scope, &original).await;
                }
                let actual = runner.actual();
                let state = runner.state();
                let turn = state.terminal_claim.current_turn();
                if cancel {
                    let start = runner.events.len();
                    let sent = runner.cancel().await;
                    runner
                        .event_since(start, |event| {
                            matches!(event, Event::CancelRequested { .. })
                        })
                        .await;
                    let grace = armed(&state).await;
                    assert_eq!(sent, grace.scope.as_ref().unwrap().scope);
                    runner.assert_cancel_grace(&grace).await;
                }
                let start = runner.events.len();
                let pause = runner.client.pause_drain().await;
                let sender = actual.test_event_queue().upgrade().unwrap();
                let capacity = sender.capacity();
                assert!(capacity > 0, "drain ACK precedes the deliberate pressure");
                while let Some(result) = sender
                    .historical()
                    .send(Event::AuthStatusUpdated { status: None })
                    .now_or_never()
                {
                    result.unwrap();
                }
                let (observed, mut relay) = mpsc::unbounded_channel();
                *actual
                    .test_connection_state()
                    .test_relay_observer
                    .lock()
                    .unwrap() = Some(observed);
                let (entered, reached) = oneshot::channel();
                let (release, released) = oneshot::channel();
                *actual
                    .test_connection_state()
                    .test_prompt_completed
                    .lock()
                    .unwrap() = Some((entered, released));
                let queued = capacity + if cancel { 2 } else { 0 };
                for index in 0..queued {
                    runner
                        .update(json!({"sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":format!("queued-{index}")}}))
                        .await;
                }
                if limited {
                    runner.quota(&original).await;
                } else {
                    runner.reply(&original, "end_turn").await;
                }
                bounded(reached).await.unwrap();
                assert!(
                    !state.terminal_claim.claimed(),
                    "control receipt is not ordered SDK publication"
                );
                assert_eq!(state.terminal_claim.current_turn(), turn);
                release.send(()).unwrap();
                bounded(async {
                    loop {
                        let observation = relay
                            .recv()
                            .await
                            .expect("actual completion relay remains observed");
                        if observation.stage == control::TestRelayStage::Relayed
                            && observation.payload["method"] == "_aoe/prompt_completed"
                        {
                            let marker: PromptCompletedMarker =
                                serde_json::from_value(observation.payload["params"].clone())
                                    .unwrap();
                            assert_eq!(
                                marker.prompt_req_id.or_else(|| marker
                                    .adopted
                                    .as_ref()
                                    .map(|adopted| adopted.prompt_req_id)),
                                Some(original.id())
                            );
                            if !local {
                                let adopted = marker.adopted.unwrap();
                                let evidence = adopted.evidence.unwrap();
                                assert_eq!(evidence.scope, original.scope);
                                assert_eq!(evidence.window_id, original.window);
                                assert_eq!(evidence.origin, original.origin);
                            }
                            break;
                        }
                    }
                })
                .await;
                runner.barrier().await;
                assert_eq!(
                    sender.capacity(),
                    0,
                    "the public lane remains full at actual control EOF"
                );
                let old = runner.close_control().await;
                assert!(old.control_loss().unwrap().turn_in_flight);
                drop(sender);
                drop(pause);
                runner.recover(&old).await;
                let stop = runner
                    .stopped_since(
                        start,
                        if limited {
                            "rate_limited"
                        } else {
                            "prompt_complete"
                        },
                    )
                    .await;
                runner.barrier().await;
                runner.client.test_flush_commands().await;
                runner.drain_observer();
                assert!(
                    !old.claim_lost_turn(old.control_loss().unwrap()),
                    "fallback cannot settle the published original twice"
                );
                assert!(state.terminal_claim.claimed());
                assert_eq!(state.terminal_claim.current_turn(), turn);
                assert!(state.cancel_deadline.lock().unwrap().is_none());
                let events = &runner.events[start..];
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, Event::Stopped { .. }))
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, Event::RateLimit { .. }))
                        .count(),
                    usize::from(limited)
                );
                let chunks: Vec<_> = runner.events[start..stop]
                    .iter()
                    .filter_map(|event| {
                        if let Event::AgentMessageChunk { text, .. } = event {
                            Some(text.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(
                    chunks,
                    (0..queued)
                        .map(|index| format!("queued-{index}"))
                        .collect::<Vec<_>>()
                );
                runner.assert_original(
                    &original,
                    if limited {
                        AcpOriginalRequestResult::Failed
                    } else {
                        AcpOriginalRequestResult::Succeeded
                    },
                    if local {
                        EventScope::OperationCurrent
                    } else {
                        EventScope::HistoryOnly
                    },
                );
                assert_eq!(
                    runner
                        .native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/prompt")
                        .count(),
                    1
                );
                runner.shutdown().await;
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn unfinished_lost_turn_is_claimed_once_by_the_fallback() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner.start("unfinished genuine original").await;
            let live = runner.actual().turns().current().expect("live native turn");
            let state = runner.state();
            let turn = state.terminal_claim.current_turn();
            let pause = runner.client.pause_drain().await;
            let old = runner.close_control().await;
            let loss = old.control_loss().unwrap();
            assert!(loss.turn_in_flight);
            assert!(!state.terminal_claim.claimed());
            assert!(old.cancel_prompt(Some(live)).await.is_err());
            assert_eq!(old.turns().current(), Some(live));
            assert!(!state.terminal_claim.claimed());
            assert!(old.claim_lost_turn(loss));
            assert!(
                !old.claim_lost_turn(loss),
                "one fallback claim per actual lost turn"
            );
            assert_eq!(state.terminal_claim.current_turn(), turn);
            assert!(
                !runner
                    .store
                    .replay_from(&runner.client.id, original.prefix)
                    .unwrap()
                    .iter()
                    .any(|stored| {
                        stored
                            .metadata
                            .operation
                            .is_some_and(|operation| operation.outcome.is_some())
                    }),
                "claiming a lost slot cannot fabricate a Native outcome"
            );
            drop(pause);
            runner.recover(&old).await;
            assert!(state.terminal_claim.claimed());
            assert!(!old.claim_lost_turn(loss));
            let start = runner.events.len();
            runner.reply(&original, "end_turn").await;
            runner.stopped_since(start, "prompt_complete").await;
            runner.assert_original(
                &original,
                AcpOriginalRequestResult::Succeeded,
                EventScope::HistoryOnly,
            );
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn cancelling_turn_recovers_with_only_the_original_grace_remaining() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner.start("cancel before control recovery").await;
            let state = runner.state();
            let start = runner.events.len();
            let sent = runner.cancel().await;
            runner
                .event_since(start, |event| {
                    matches!(event, Event::CancelRequested { .. })
                })
                .await;
            let grace = armed(&state).await;
            assert_eq!(sent, grace.scope.as_ref().unwrap().scope);
            runner.assert_cancel_grace(&grace).await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
            tokio::time::resume();
            let old = runner.close_control().await;
            runner.recover(&old).await;
            runner.assert_cancel_grace(&grace).await;
            let repeated = runner.cancel().await;
            assert_ne!(
                repeated.correlation(),
                sent.correlation(),
                "two host cancel operations have distinct admission"
            );
            runner.client.test_flush_commands().await;
            runner.assert_cancel_grace(&grace).await;
            runner
                .no_terminal_before(grace.deadline - Duration::from_millis(1))
                .await;
            runner.finish_cancel(&grace, start, original.prefix).await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn live_first_start_admits_prompt_intent_for_its_unissued_attempt() {
    use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch};
    use crate::session::Storage;

    with_managed(|scope| {
        Box::pin(async move {
            let project = scope.tempdir();
            let (fence, release, entered) = scope.gate();
            // The SDK reports successful Initialize to the installer before
            // taking the ingress fence that precedes Fresh Native dispatch.
            scope.configure_sdk(SdkTestOptions {
                bootstrap_fence: Some(fence),
                ..Default::default()
            });
            let (config, peer) =
                scope.native_peer(project.path().into(), "gemini", "gemini", |request| {
                    let id = request.get("id")?;
                    Some(match request["method"].as_str()? {
                        "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":1,"agentCapabilities":{}
                        }}),
                        "session/new" => {
                            json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"first-native"}})
                        }
                        method => panic!("unexpected Native request: {method}"),
                    })
                });
            let live = scope.spawn(config, "first-start-composer").await.unwrap();
            bounded(entered).await.unwrap();
            let current = scope
                .state
                .acp_supervisor
                .current_native_availability(&live.id)
                .await
                .expect("initialized worker is installed before Native New");
            assert_eq!(current.lease, live.lease);
            assert!(Arc::ptr_eq(&current.client, &live.actual()));
            assert_eq!(
                current.owner,
                Some(live.lease.spawned_runner().expect("attested live runner"))
            );
            assert!(live.initial_prompt_intent_available());
            let row = Storage::open_unwatched("test")
                .unwrap()
                .load_instances_complete()
                .unwrap()
                .into_iter()
                .find(|row| row.id == live.id)
                .unwrap();
            assert!(matches!(
                row.acp_establishment.as_ref(),
                Some(AcpEstablishment::Pending {
                    attempt,
                    dispatch: Some(EstablishmentDispatch::Unissued),
                }) if attempt.producer == Some(live.lease.producer_id())
            ));

            let service = &scope.state.session_service;
            let active = service.native_control_observation(&live.id, None, 0).await;
            let (active, revision) =
                bounded(service.settle_native_control_observation(&live.id, active)).await;
            assert!(revision.is_some());
            assert!(active.prepared_retry && active.prompt_wake_eligible && !active.ready);
            assert!(active.unavailable.is_none() && active.host_prompt_intent.is_none());
            assert!(!active.retry_same);

            let route = (row.source_profile, row.created_at, row.lifecycle_generation);
            let (unobserved, unobserved_revision) = bounded(async {
                loop {
                    match service.acp_control_cache.native_projection(
                        &live.id,
                        None,
                        0,
                        Some(route.clone()),
                        None,
                        crate::acp::control_cache::PromptWakeEvidence {
                            known: true,
                            constructing: None,
                        },
                    ) {
                        Ok(result) => break result,
                        Err(wait) => assert!(wait.settle().await),
                    }
                }
            })
            .await;
            assert_eq!(unobserved_revision, revision);
            assert!(unobserved.prepared_retry);
            assert!(!unobserved.ready && !unobserved.prompt_wake_eligible);
            assert_eq!(peer.requests(), ["initialize"]);

            assert!(release.release());
            live.ready().await;
            assert_eq!(peer.requests(), ["initialize", "session/new"]);
            live.stop_and_forget().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn active_turn_can_be_cancelled_and_force_stopped_after_tool_pane_generation_change() {
    use crate::acp::acp_client::commands::ClientCmd;
    use crate::acp::acp_client::CancelOutcome;

    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner.start("turn remains live across pane closure").await;
            let actual = runner.actual();
            let turn = actual.turns().current().unwrap();
            let owner = runner.assert_owner().await;
            let state = runner.state();

            // Freeze an earlier Force stop in the real command lane before
            // reproducing the tool pane's persisted generation transition.
            let gate = state.cancel_send_gate.write().await;
            let (respond_to, rejected) = oneshot::channel();
            actual
                .test_command_sender()
                .send(ClientCmd::ForceStop {
                    expect: Some(turn),
                    respond_to,
                })
                .await
                .unwrap();
            let generation = runner.advance_tool_pane_generation(scope).await;
            assert!(generation > original.origin.generation);
            drop(gate);
            assert!(bounded(rejected).await.unwrap().is_err());
            assert_eq!(actual.turns().current(), Some(turn));
            assert!(!state.terminal_claim.claimed());
            assert!(state.cancel_deadline.lock().unwrap().is_none());

            let start = runner.events.len();
            let supervisor = &scope.state.acp_supervisor;
            assert_eq!(
                bounded(supervisor.cancel_prompt(&runner.client.id, Some(turn)))
                    .await
                    .unwrap(),
                CancelOutcome::Requested
            );
            let cancel = runner.observe_cancel().await;
            assert_eq!(cancel.owner(), Some(owner));
            let grace = armed(&state).await;
            let grace_scope = grace.scope.as_ref().unwrap();
            assert_eq!(grace_scope.scope, cancel);
            assert_eq!(grace_scope.origin().unwrap().generation, generation);
            runner
                .event_since(start, |event| {
                    matches!(event, Event::CancelRequested { .. })
                })
                .await;

            // Do not let the drain retire the runner until the real Native
            // peer has observed the second notification.
            let drain = runner.client.pause_drain().await;
            bounded(supervisor.force_end_turn(&runner.client.id)).await;
            let forced = runner.observe_cancel().await;
            assert_eq!(forced.owner(), Some(owner));
            assert_ne!(forced.correlation(), cancel.correlation());
            drop(drain);
            runner.stopped_since(start, "user_forced").await;

            let persisted = runner
                .store
                .replay_from(&runner.client.id, original.prefix)
                .unwrap();
            let terminals: Vec<_> = persisted
                .iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                .collect();
            assert_eq!(terminals.len(), 1);
            let stop = &terminals[0].metadata;
            assert_eq!(stop.scope, EventScope::OperationCurrent);
            let operation = stop.operation.unwrap();
            assert_eq!(operation.correlation, forced.correlation().unwrap());
            assert_eq!(operation.outcome, None);
            assert_eq!(stop.native_prompt_id, None);
            assert_eq!(
                runner.native.requests(),
                [
                    "initialize",
                    "session/new",
                    "session/prompt",
                    "session/cancel",
                    "session/cancel",
                ],
            );
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn adopted_force_stop_replaces_only_the_still_pending_native_turn() {
    use crate::acp::acp_client::commands::{ClientCmd, ForceStopOutcome};
    use crate::acp::acp_client::{AcpError, CancelOutcome, SdkTestGate};
    use crate::acp::dispatch::PromptDispatch;
    use crate::acp::event_store::EventStore;
    use crate::acp::protocol::AcpBroadcastFrame;
    use crate::acp::runner_lifecycle::{Lease, ProcessControl, SystemProcessControl};
    use crate::acp::state::{
        AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource, TurnIdentity,
    };
    use crate::acp::supervisor::drain::{
        RECOVERED_CONTROL_LOSS_APPEND_FAILED, RECOVERED_FORCE_APPEND_FAILED,
    };
    use crate::process::worker_registry::ScopeOwnership;
    use crate::server::session_service::SessionCaller;
    use std::sync::Mutex;

    #[derive(Clone, Copy)]
    enum RejectedAppend {
        Force,
        ControlLoss,
    }

    impl RejectedAppend {
        fn observer(self) -> &'static Mutex<Option<(Lease, SdkTestGate)>> {
            match self {
                Self::Force => &RECOVERED_FORCE_APPEND_FAILED,
                Self::ControlLoss => &RECOVERED_CONTROL_LOSS_APPEND_FAILED,
            }
        }
    }

    struct AppendFault {
        lease: Lease,
        store: Arc<EventStore>,
        rejected: RejectedAppend,
    }

    impl Drop for AppendFault {
        fn drop(&mut self) {
            let mut observer = self.rejected.observer().lock().unwrap();
            if observer
                .as_ref()
                .is_some_and(|(lease, _)| lease == &self.lease)
            {
                let _ = observer.take();
            }
            drop(observer);
            let _ = self
                .store
                .test_conn()
                .execute_batch("DROP TRIGGER IF EXISTS reject_recovered_append");
        }
    }

    struct WatchedTerm {
        owner: RunnerIdentity,
        session_id: String,
        prefix: u64,
        store: Arc<EventStore>,
        observed: oneshot::Sender<anyhow::Result<Option<StoredEvent>>>,
    }

    #[derive(Default)]
    struct RecordingProcessControl {
        system: SystemProcessControl,
        first_term: Mutex<Option<WatchedTerm>>,
    }

    impl ProcessControl for RecordingProcessControl {
        fn is_alive(&self, identity: RunnerIdentity) -> bool {
            self.system.is_alive(identity)
        }

        fn capture_stop(&self, identity: RunnerIdentity) {
            self.system.capture_stop(identity);
        }

        fn terminate_group(&self, identity: RunnerIdentity) -> bool {
            let watched = {
                let mut first = self.first_term.lock().unwrap();
                if first.as_ref().is_some_and(|watch| watch.owner == identity) {
                    first.take()
                } else {
                    None
                }
            };
            // Read SQLite at the first TERM for the exact birth-attested owner,
            // not after its exit (a premature signal could leave it live).
            let observation = watched.map(|watch| {
                let terminal = watch
                    .store
                    .replay_from(&watch.session_id, watch.prefix)
                    .map(|events| {
                        events
                            .into_iter()
                            .find(|row| matches!(row.event.as_ref(), Event::Stopped { .. }))
                    });
                (watch.observed, terminal)
            });
            let signalled = self.system.terminate_group(identity);
            if let Some((observed, terminal)) = observation {
                let _ = observed.send(terminal);
            }
            signalled
        }

        fn kill_group(&self, identity: RunnerIdentity) {
            self.system.kill_group(identity);
        }

        fn forget(&self, identity: RunnerIdentity) {
            self.system.forget(identity);
        }

        fn release_scope(&self, id: &str, scopes: &[ScopeOwnership]) -> bool {
            self.system.release_scope(id, scopes)
        }

        fn scopes_stopped(&self, id: &str, scopes: &[ScopeOwnership]) -> bool {
            self.system.scopes_stopped(id, scopes)
        }
    }

    async fn observe_failed_force_append(
        entered: oneshot::Receiver<()>,
        frames: &mut tokio::sync::broadcast::Receiver<AcpBroadcastFrame>,
        id: &str,
    ) {
        bounded(async {
            tokio::select! {
                reached = entered => reached.unwrap(),
                frame = async {
                    loop {
                        let frame = frames.recv().await.unwrap();
                        if frame.session_id == id && (matches!(frame.event.as_ref(), Event::Stopped { .. })
                            || matches!(frame.event.as_ref(), Event::SessionNotice { key: Some(key), .. }
                                if key.starts_with("event-store-")))
                        {
                            break frame;
                        }
                    }
                } => panic!("failed Force append published a terminal or substitute: {:?}", frame.event),
            }
        }).await;
    }

    async fn force_selection(
        client: &Arc<AcpClient>,
        expect: Option<TurnIdentity>,
    ) -> Result<ForceStopOutcome, AcpError> {
        let (respond_to, outcome) = oneshot::channel();
        bounded(
            client
                .test_command_sender()
                .send(ClientCmd::ForceStop { expect, respond_to }),
        )
        .await
        .unwrap();
        bounded(outcome).await.unwrap()
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Reconnect {
        Succeeds,
        BudgetRefused,
        BudgetRefusedWithLossAppendFault,
        Exhausted,
    }

    impl Reconnect {
        fn rejected_append(self) -> Option<RejectedAppend> {
            match self {
                Self::BudgetRefused => Some(RejectedAppend::Force),
                Self::BudgetRefusedWithLossAppendFault => Some(RejectedAppend::ControlLoss),
                Self::Succeeds | Self::Exhausted => None,
            }
        }
    }

    // None for stop_first lets the native response win before Force executes.
    for (stop_first, queued_prompt, reconnect) in [
        (Some(false), false, None),
        (Some(true), false, None),
        (Some(false), true, None),
        (Some(false), false, Some(Reconnect::Succeeds)),
        (Some(false), false, Some(Reconnect::BudgetRefused)),
        (
            Some(false),
            false,
            Some(Reconnect::BudgetRefusedWithLossAppendFault),
        ),
        (Some(false), false, Some(Reconnect::Exhausted)),
        (None, false, None),
    ] {
        with_managed(|scope| {
            Box::pin(async move {
                let mut runner = Runner::new(scope).await;
                let original = runner.start("pending native prompt ignores Cancel").await;
                let predecessor = scope.capture_crash_predecessor(&runner.client);
                let rejected = reconnect.and_then(Reconnect::rejected_append);
                let process = rejected.map(|_| {
                    let recorder = Arc::new(RecordingProcessControl::default());
                    scope.set_adopted_process_control(recorder.clone());
                    recorder
                });
                runner = runner.adopt(scope, &original).await;
                let actual = runner.actual();
                let owner = actual.connected_runner().unwrap(); // Attested by Runner::adopt.
                let first_term = process.as_ref().map(|process| {
                    let (observed, received) = oneshot::channel();
                    *process.first_term.lock().unwrap() = Some(WatchedTerm {
                        owner,
                        session_id: runner.client.id.clone(),
                        prefix: original.prefix,
                        store: Arc::clone(&runner.store),
                        observed,
                    });
                    received
                });
                let turn = actual.turns().current().unwrap();
                let start = runner.events.len();

                // An idle/stale selection cannot send Cancel to an adopted turn.
                assert!(matches!(
                    force_selection(&actual, None).await,
                    Err(AcpError::NotRunning)
                ));
                assert_eq!(actual.turns().current(), Some(turn));
                assert_eq!(runner.native.requests(), ["initialize", "session/new", "session/prompt"]);

                let Some(stop_first) = stop_first else {
                    runner.reply(&original, "end_turn").await;
                    runner.stopped_since(start, "prompt_complete").await;
                    assert!(matches!(
                        force_selection(&actual, Some(turn)).await,
                        Err(AcpError::NotRunning)
                    ));
                    runner.shutdown().await;
                    runner.assert_original(&original, AcpOriginalRequestResult::Succeeded, EventScope::HistoryOnly);
                    return;
                };
                let sid = runner.sid.clone();
                let (seen, mut next_requests) = mpsc::unbounded_channel();
                let (config, replacement_peer) = scope.native_peer(
                    runner.directory.path().into(), "codex", "codex", move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                            "session/load" => {
                                assert_eq!(request["params"]["sessionId"], sid);
                                json!({})
                            }
                            "session/prompt" => {
                                assert_eq!(request["params"]["sessionId"], sid);
                                seen.send(request.clone()).unwrap();
                                return None;
                            }
                            method => panic!("unexpected replacement Native operation: {method}"),
                        };
                        Some(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                    },
                );
                let id = runner.client.id.clone();
                let mut frames = scope.bind_external_launch(&id, config);
                // The exact native peer must receive Force stop's Cancel before
                // the drain is allowed to retire its runner.
                let drain = runner.client.pause_drain().await;
                if stop_first {
                    assert_eq!(
                        bounded(scope.state.acp_supervisor.cancel_prompt(&id, Some(turn)))
                            .await.unwrap(),
                        CancelOutcome::Requested
                    );
                    runner.observe_cancel().await;
                }
                let state = runner.state();
                let queue_gate = (queued_prompt || reconnect.is_some()).then(|| {
                    let (gate, release, entered) = scope.gate();
                    *state.cancel_after_send.lock().unwrap() = Some(gate);
                    (release, entered)
                });
                let mut dials = if let Some(reconnect) = reconnect {
                    if rejected.is_some() {
                        scope.state.acp_supervisor.test_fill_restart_budget(&runner.client.lease).await;
                    }
                    let dial_path = (reconnect == Reconnect::Exhausted).then(|| {
                        // A file in the parent path returns ENOTDIR immediately. The real
                        // reattach still checks the live registry owner and dials a socket.
                        let parent = runner.directory.path().join("no-dir");
                        std::fs::write(&parent, "not a directory").unwrap();
                        parent.join("r")
                    });
                    Some(actual.test_observe_reattach_dials(dial_path))
                } else {
                    None
                };
                bounded(scope.state.acp_supervisor.force_end_turn(&id)).await;
                let forced = runner.observe_cancel().await;
                if reconnect.is_some() {
                    let (release, entered) = queue_gate.unwrap();
                    bounded(entered).await.unwrap();
                    let grace = state.cancel_deadline.lock().unwrap().clone()
                        .expect("accepted Force owns the original immediate escalation");
                    assert_eq!(grace.scope.as_ref().unwrap().correlation(), forced.correlation());
                    runner.assert_cancel_grace(&grace).await;
                    let sender = actual.test_event_queue().upgrade().unwrap();
                    let capacity = sender.capacity();
                    assert!(capacity > 0);
                    // Reserve real channel capacity without publishing events:
                    // the paused drain must not race us for storage authority.
                    let mut pressure: Vec<_> = bounded(sender.reserve_many(capacity))
                        .await.unwrap().collect();
                    assert_eq!(sender.capacity(), 0, "actual publication lane is full");
                    let connection = actual.test_connection_state();
                    let (pending, waiting) = oneshot::channel();
                    *connection.test_cancel_reservation_pending.lock().unwrap() = Some(pending);
                    assert!(release.release());
                    bounded(waiting).await.unwrap();
                    assert_eq!(sender.capacity(), 0, "Force terminal reservation is blocked");
                    // Pause synchronously after continuation authority succeeds:
                    // another runtime thread can record EOF, but the SDK cannot
                    // discard this actor poll before its admission check runs.
                    let (admission_gate, admission_release, admission_entered) = scope.gate();
                    *connection.test_cancel_before_admission.lock().unwrap() = Some(admission_gate);
                    let (refused, admission_refused) = oneshot::channel();
                    *connection.test_cancel_admission_refused.lock().unwrap() = Some(refused);
                    drop(pressure.pop().expect("one real slot releases the blocked publisher"));
                    bounded(admission_entered).await.unwrap();
                    // The actor holds RegistryGuard here. Close the real Control
                    // channel without the helper's registry ownership lookup.
                    let closed = runner.inspection.query("close-control").await;
                    assert!(closed["closed_attachment"].as_u64().is_some());
                    let unavailable = bounded(connection.wait_unavailable()).await;
                    let loss = actual.control_loss().expect("actual Control EOF recorded");
                    assert_eq!(unavailable.source, AcpConnectionSource::Control);
                    assert_eq!(unavailable.cause, AcpConnectionCause::IncomingEnded);
                    assert_eq!(unavailable.phase, AcpConnectionPhase::Established);
                    assert_eq!(loss.io_error, None);
                    assert!(loss.turn_in_flight);
                    assert!(!state.terminal_claim.claimed());
                    assert_eq!(actual.turns().current(), Some(turn));
                    assert_eq!(runner.native.requests(), ["initialize", "session/new", "session/prompt", "session/cancel"]);
                    assert!(admission_release.release());
                    bounded(admission_refused).await.unwrap();
                    // The observed refusal passed continuation authority. Wait
                    // for its branch to finish before checking retained custody.
                    let publication = bounded(state.test_lock_publication()).await;
                    runner.assert_cancel_grace(&grace).await;
                    assert!(!state.terminal_claim.claimed());
                    assert_eq!(actual.turns().current(), Some(turn));
                    drop(publication);
                    drop(pressure);
                } else if let Some((release, entered)) = queue_gate {
                    bounded(entered).await.unwrap();
                    // Keep the accepted Force deadline non-ready so the real
                    // command actor must consume Prompt before escalation.
                    // This selects the otherwise competing legal ordering.
                    let grace = {
                        let mut grace = state.cancel_deadline.lock().unwrap();
                        let grace = grace.as_mut().expect("accepted Force owns escalation");
                        grace.deadline = Instant::now() + Duration::from_secs(60);
                        grace.clone()
                    };
                    bounded(actual.send_prompt("input queued behind accepted Force stop", &[]))
                        .await.unwrap();
                    assert!(release.release());
                    bounded(actual.test_flush_commands()).await;
                    runner.barrier().await;
                    let retained = state.cancel_deadline.lock().unwrap().clone();
                    if actual.turns().current() != Some(turn)
                        || state.terminal_claim.current_turn() != grace.turn
                        || retained.as_ref().is_none_or(|current| current.turn != grace.turn)
                        || runner.native.requests().iter().filter(|method| method.as_str() == "session/prompt").count() != 1
                    {
                        drop(drain);
                        bounded(runner.client.stop_session()).await;
                        panic!("queued input superseded the accepted adopted Force stop");
                    }
                    state.cancel_deadline.lock().unwrap().as_mut().unwrap().deadline = Instant::now();
                    // Wake the actor out of its captured future timer. No
                    // acknowledgement is required: expiry may now end it.
                    let (done, _flushed) = oneshot::channel();
                    bounded(actual.test_command_sender().send(ClientCmd::FlushForTest(done)))
                        .await.unwrap();
                }
                let fault = rejected.map(|rejected| {
                    let fault = AppendFault {
                        lease: runner.client.lease.clone(),
                        store: Arc::clone(&runner.store),
                        rejected,
                    };
                    // Trigger on the isolated ordered writer's own SQLite connection.
                    // In the new case the terminal is writable throughout; only the
                    // preceding observation from this exact Control channel is refused.
                    let predicate = match rejected {
                        RejectedAppend::Force => "NEW.discriminant = 'Stopped'",
                        RejectedAppend::ControlLoss => "NEW.discriminant = 'AcpConnectionUnavailable'
                            AND json_extract(NEW.event_json, '$.AcpConnectionUnavailable.source') = 'control'",
                    };
                    let session = id.replace('\'', "''");
                    fault.store.test_conn().execute_batch(&format!(
                        "CREATE TEMP TRIGGER reject_recovered_append BEFORE INSERT ON acp_events
                         WHEN NEW.session_id = '{session}' AND ({predicate})
                         BEGIN SELECT RAISE(ABORT, 'transient recovered append fault'); END;"
                    )).unwrap();
                    let (gate, release, entered) = scope.gate();
                    *rejected.observer().lock().unwrap() = Some((fault.lease.clone(), gate));
                    (fault, release, entered, runner.client.subscribe_publications())
                });
                // The paused drain has not consumed EOF. Record N before the
                // failed Control insert can allocate or expose anything.
                let mut failed_frontier = None;
                if matches!(rejected, Some(RejectedAppend::ControlLoss)) {
                    let frontier = runner.store.highest_seq(&id).unwrap();
                    assert_eq!(scope.state.acp_supervisor.settled_seq(&id), Some(frontier));
                    failed_frontier = Some(frontier);
                }
                drop(drain);
                if let Some((fault, mut release, mut entered, mut observed)) = fault {
                    let loss_fault = matches!(fault.rejected, RejectedAppend::ControlLoss);
                    let attempts = if loss_fault { 1 } else { 2 };
                    for attempt in 0..attempts {
                        if loss_fault {
                            bounded(entered).await.expect("actual Control-loss insert failed");
                        } else {
                            observe_failed_force_append(entered, &mut observed, &id).await;
                        }
                        let frontier = runner.store.highest_seq(&id).unwrap();
                        assert_eq!(*failed_frontier.get_or_insert(frontier), frontier, "rejected append must not advance the durable frontier");
                        assert_eq!(scope.state.acp_supervisor.settled_seq(&id), Some(frontier), "rejected append must not spend a position");
                        let persisted = runner.store.replay_from(&id, original.prefix).unwrap();
                        assert!(persisted.iter().all(|stored| !matches!(stored.event.as_ref(), Event::Stopped { .. })));
                        assert!(!state.terminal_claim.claimed());
                        assert_eq!(actual.turns().current(), Some(turn));
                        let grace = state.cancel_deadline.lock().unwrap().clone()
                            .expect("a failed append must retain accepted Force");
                        assert_eq!(grace.scope.as_ref().unwrap().correlation(), forced.correlation());
                        assert!(process.as_ref().unwrap().first_term.lock().unwrap().is_some(), "TERM reached the original owner before durable Force");
                        assert!(replacement_peer.requests().is_empty());
                        if loss_fault {
                            let eof = actual.connection_unavailable().expect("installed client's sticky Control EOF");
                            assert_eq!(eof.source, AcpConnectionSource::Control);
                            assert_eq!(eof.cause, AcpConnectionCause::IncomingEnded);
                            assert_eq!(eof.phase, AcpConnectionPhase::Established);
                            assert!(persisted.iter().all(|stored| !matches!(stored.event.as_ref(),
                                Event::AcpConnectionUnavailable { source: AcpConnectionSource::Control, .. })));
                            assert_eq!(scope.state.acp_supervisor.running_lease(&id), Some(runner.client.lease.clone()));
                            assert_eq!(runner.assert_owner().await, owner);

                            // Queue projection and API dispatch read the real
                            // durable fold plus the installed client's live EOF.
                            let service = &scope.state.session_service;
                            let snapshot = bounded(service.fold_queue_control_state(&id, Instant::now() + BOUND))
                                .await.unwrap().expect("queue control observation settles");
                            assert_eq!(snapshot.last_seq, frontier);
                            assert_eq!(snapshot.connection_unavailable, Some(eof));
                            assert!(!snapshot.accepts_queue_drain());
                            let _submission = bounded(service.admit_prompt_submission(&SessionCaller::User, &id)).await.unwrap();
                            assert_eq!(bounded(service.prompt_dispatch_under_submission(&id, "must not reach Native", false, false)).await.unwrap(),
                                PromptDispatch::Unavailable { unavailability: eof });
                            assert!(matches!(bounded(actual.send_prompt("must not reach Native", &[])).await,
                                Err(AcpError::ConnectionUnavailable(observed)) if observed == eof));
                            assert_eq!(runner.native.requests(), ["initialize", "session/new", "session/prompt", "session/cancel"]);
                        }
                        loop {
                            match observed.try_recv() {
                                Ok(frame) if frame.session_id == id => {
                                    assert!(frame.seq <= frontier, "failed append exposed seq {}", frame.seq);
                                    assert!(!matches!(frame.event.as_ref(), Event::SessionNotice { key: Some(key), .. }
                                        if key.starts_with("event-store-")), "failed append published a substitute: {:?}", frame.event);
                                    assert!(!matches!(frame.event.as_ref(), Event::Stopped { .. }));
                                    if loss_fault {
                                        assert!(!matches!(frame.event.as_ref(), Event::AcpConnectionUnavailable { source: AcpConnectionSource::Control, .. }));
                                    }
                                }
                                Ok(_) => {}
                                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                                Err(error) => panic!("lost failed-append publication witness: {error}"),
                            }
                        }
                        if attempt + 1 < attempts {
                            // Arm the second witness before letting the drain retry.
                            let (gate, next_release, next_entered) = scope.gate();
                            *fault.rejected.observer().lock().unwrap() = Some((fault.lease.clone(), gate));
                            assert!(release.release());
                            release = next_release;
                            entered = next_entered;
                        } else {
                            drop(fault);
                            assert!(release.release());
                            break;
                        }
                    }
                }
                runner.stopped_since(start, "user_forced").await;

                let persisted = runner.store.replay_from(&id, original.prefix).unwrap();
                let terminals: Vec<_> = persisted.iter()
                    .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                    .collect();
                assert_eq!(terminals.len(), 1);
                if let Some(frontier) = failed_frontier {
                    assert_eq!(terminals[0].seq, frontier + 1, "the first successful append must close the original sequence");
                }
                let stop = &terminals[0].metadata;
                if let Some(first_term) = first_term {
                    let at_term = bounded(first_term).await.unwrap().unwrap()
                        .expect("original owner received TERM before a terminal was durably readable");
                    assert_eq!(at_term.seq, terminals[0].seq);
                    assert!(matches!(at_term.event.as_ref(), Event::Stopped { reason, .. } if reason == "user_forced"));
                    assert_eq!(at_term.metadata.native_origin, Some(original.origin));
                    assert_eq!(at_term.metadata.stopped_prompt, original.scope.correlation());
                    assert_eq!(at_term.metadata.prompt_observation, Some(AcpPromptObservation::Written { window_id: original.window }));
                }
                if let Some(dials) = &mut dials {
                    // The terminal is downstream of successful resume or the final
                    // fallback decision. Subsequent replacement is not a reattach.
                    let mut attempts = 0;
                    while dials.try_recv().is_ok() {
                        attempts += 1;
                    }
                    assert_eq!(attempts, match reconnect.unwrap() {
                        Reconnect::Succeeds => 1,
                        Reconnect::BudgetRefused | Reconnect::BudgetRefusedWithLossAppendFault => 0,
                        Reconnect::Exhausted => 3,
                    }, "{reconnect:?}");
                }
                // The old implementation published an unscoped host terminal
                // and left the runner alive. Retire it through the public path
                // before reporting red, so the harness still proves cleanup.
                if stop.stopped_prompt.is_none() {
                    bounded(runner.client.stop_session()).await;
                }
                assert_eq!(stop.stopped_prompt, original.scope.correlation());
                assert_eq!(stop.scope, EventScope::OperationCurrent);
                assert_eq!(stop.native_origin, Some(original.origin));
                assert_eq!(stop.operation.unwrap().correlation, forced.correlation().unwrap());
                assert_eq!(stop.operation.unwrap().outcome, None);
                assert_eq!(stop.native_prompt_id, None);
                assert_eq!(stop.prompt_observation, Some(AcpPromptObservation::Written { window_id: original.window }));
                let folded = scope.state.session_service.fold_control_state(&id).await.unwrap();
                assert!(!folded.turn_active);
                assert!(!folded.cancelling);

                if rejected.is_some() {
                    use crate::acp::supervisor::test_support::{runner_record, wait_original_reaped};

                    runner.event_since(start, |event| matches!(event,
                        Event::SessionNotice { key: Some(key), .. } if key == "restart-budget"
                    )).await;
                    let owner = actual.connected_runner().unwrap();
                    assert_eq!(predecessor.physical.spawned_runner(), Some(owner));
                    let mut waited = predecessor.physical.test_child_wait_completed();
                    assert_eq!(*bounded(waited.wait_for(Option::is_some)).await.unwrap(), Some(true));
                    wait_original_reaped(owner.pid, owner.birth_fingerprint.unwrap()).await;
                    let native = scope.original_native_proof(&predecessor.physical);
                    assert_eq!(native.runner, owner);
                    wait_original_reaped(native.pid, crate::process::process_birth_fingerprint(&native.birth)).await;
                    bounded(async {
                        while scope.state.acp_supervisor.test_drain_restart_count(&id).await.is_some()
                            || runner_record(&id).await.is_some()
                        {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }).await;
                    assert!(scope.state.acp_supervisor.running_lease(&id).is_none());
                    assert_eq!(runner.native.requests(), ["initialize", "session/new", "session/prompt", "session/cancel"]);
                    assert!(replacement_peer.requests().is_empty(), "budget refusal must not dispatch Load or replay input");
                    let persisted = runner.store.replay_from(&id, original.prefix).unwrap();
                    assert_eq!(persisted.iter().filter(|stored|
                        matches!(stored.event.as_ref(), Event::Stopped { .. })
                    ).count(), 1);
                    if matches!(rejected, Some(RejectedAppend::ControlLoss)) {
                        assert!(persisted.iter().all(|stored| !matches!(stored.event.as_ref(),
                            Event::AcpConnectionUnavailable { source: AcpConnectionSource::Control, .. })));
                    }
                    return;
                }

                bounded(reconcile_until(&scope.state, &runner.client.lease, async {
                    loop {
                        let frame = frames.recv().await.unwrap();
                        if frame.session_id == id
                            && frame.worker_generation != Some(runner.client.lease.epoch())
                            && matches!(frame.event.as_ref(), Event::AcpSessionAssigned { connection_ready: true, .. })
                        {
                            break;
                        }
                    }
                })).await;
                let mut replacement = scope.observe_external_resume(id.clone(), frames).await;
                replacement.ready().await;
                let receipt = scope.observe_crash_replacement(&runner.client, &predecessor, &replacement).await;
                assert_eq!(receipt.session_id(), Some(runner.sid.as_str()));
                assert_eq!(replacement.selected_native_session(), runner.sid);

                // The retired turn's identity must not cancel or settle the
                // successor's distinct, still-unanswered native request.
                bounded(replacement.send_prompt("next explicit input in the retained conversation", &[])).await.unwrap();
                let next = bounded(next_requests.recv()).await.unwrap();
                bounded(async {
                    loop {
                        match replacement.next_event().await.unwrap() {
                            Event::ThinkingStarted => break,
                            Event::Stopped { reason, .. } => panic!("replacement settled before its native response: {reason}"),
                            _ => {}
                        }
                    }
                }).await;
                let next_turn = replacement.turns().current().unwrap();
                assert_ne!(next_turn, turn);
                assert!(matches!(
                    force_selection(&replacement.actual(), Some(turn)).await,
                    Err(AcpError::NotRunning)
                ));
                let folded = scope.state.session_service.fold_control_state(&id).await.unwrap();
                assert!(folded.turn_active);
                assert!(!folded.cancelling);
                assert_eq!(replacement.turns().current(), Some(next_turn));
                replacement_peer.send(json!({"jsonrpc":"2.0","id":next["id"],"result":{"stopReason":"end_turn"}})).await;
                bounded(async {
                    loop {
                        if let Event::Stopped { reason, .. } = replacement.next_event().await.unwrap() {
                            assert_eq!(reason, "prompt_complete");
                            break;
                        }
                    }
                }).await;
                replacement.shutdown().await.unwrap();
                let persisted = runner.store.replay_from(&id, original.prefix).unwrap();
                assert_eq!(persisted.iter().filter(|stored|
                    matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "user_forced")
                ).count(), 1);
                assert_eq!(replacement_peer.requests(), ["initialize", "session/load", "session/prompt"]);
            })
        }).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn cancel_grace_escalates_local_and_adopted_turns_after_pane_closes() {
    use crate::acp::acp_client::CancelOutcome;
    use crate::acp::establishment::{
        AcpEstablishment, EstablishmentDispatch, EstablishmentRefusal, EstablishmentTarget,
    };
    use crate::acp::runner_lifecycle::Lease;
    use crate::acp::state::AgentName;
    use crate::acp::supervisor::drain::{
        AdoptedRestartFlockObservation, ADOPTED_RESTART_FLOCK_OBSERVER,
    };
    use crate::process::worker_registry::{self, RegistryBusy};
    use crate::session::Storage;

    struct ClearAdoptedRestartObservation(Lease);
    impl Drop for ClearAdoptedRestartObservation {
        fn drop(&mut self) {
            let mut observer = ADOPTED_RESTART_FLOCK_OBSERVER.lock().unwrap();
            if observer.as_ref().is_some_and(|entry| entry.lease == self.0) {
                observer.take();
            }
        }
    }

    for (adopted, named) in [(false, false), (false, true), (true, false), (true, true)] {
        with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner.start("cancel ignored across pane closure").await;
            let predecessor = scope.capture_crash_predecessor(&runner.client);
            if adopted {
                runner = runner.adopt(scope, &original).await;
            }
            let state = runner.state();
            let actual = runner.actual();
            let turn = actual.turns().current().unwrap();
            let start = runner.events.len();
            let (sent, generation) = if named {
                let (gate, release, entered) = scope.gate();
                *state.cancel_after_send.lock().unwrap() = Some(gate);
                let supervisor = scope.state.acp_supervisor.clone();
                let id = runner.client.id.clone();
                let cancel = tokio::spawn(async move {
                    supervisor.cancel_prompt(&id, Some(turn)).await.unwrap()
                });
                bounded(entered).await.unwrap();
                let sent = runner.observe_cancel().await;
                assert!(state.cancel_deadline.lock().unwrap().is_none());
                let generation = runner.advance_tool_pane_generation(scope).await;
                assert!(release.release());
                assert_eq!(bounded(cancel).await.unwrap(), CancelOutcome::Requested);
                (sent, generation)
            } else {
                let sent = runner.cancel().await;
                runner
                    .event_since(start, |event| {
                        matches!(event, Event::CancelRequested { .. })
                    })
                    .await;
                (sent, runner.advance_tool_pane_generation(scope).await)
            };
            let grace = armed(&state).await;
            let accepted = grace.scope.as_ref().unwrap();
            assert_eq!(accepted.scope, sent);
            assert_eq!(accepted.origin(), Some(original.origin));
            assert_ne!(accepted.correlation(), original.scope.correlation());
            assert_eq!(grace.turn, state.terminal_claim.current_turn());

            assert!(generation > original.origin.generation);
            runner.barrier().await;
            bounded(async {
                loop {
                    match accepted.try_effect_guard() {
                        Err(error) if error.is::<RegistryBusy>() => {}
                        Err(error) => {
                            assert!(matches!(
                                error.downcast_ref::<EstablishmentRefusal>(),
                                Some(EstablishmentRefusal::Superseded)
                            ));
                            break;
                        }
                        Ok(_) => panic!("a stale Cancel cannot authorize another Native effect"),
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let owner = runner.assert_owner().await;
            assert_eq!(Some(owner), original.origin.owner);
            assert_eq!(actual.turns().current(), Some(turn));
            assert!(!state.terminal_claim.claimed());
            let mut durable = runner
                .store
                .control_cache()
                .seed(
                    &runner.store,
                    &runner.client.id,
                    AgentName("codex".into()),
                    None,
                )
                .unwrap()
                .state;
            assert!(durable.turn_active);
            if !named {
                assert!(durable.cancelling);
            }

            let sid = runner.sid.clone();
            let (report_load, mut loaded) = oneshot::channel();
            let mut report_load = Some(report_load);
            let (config, replacement_peer) = scope.native_peer(
                runner.directory.path().into(),
                "codex",
                "codex",
                move |request| {
                    let id = &request["id"];
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(json!({"jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":1,"agentCapabilities":{"loadSession":true}
                        }})),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], sid);
                            report_load.take().unwrap().send(id.clone()).unwrap();
                            None
                        }
                        method => panic!("unexpected replacement Native request: {method}"),
                    }
                },
            );
            let id = runner.client.id.clone();
            let mut frames = scope.bind_external_launch(&id, config);
            let adopted_restart = if adopted && named {
                let (before_lock, release, entered) = scope.gate();
                let (contended, observed) = oneshot::channel();
                let lease = runner.client.lease.clone();
                let mut observer = ADOPTED_RESTART_FLOCK_OBSERVER.lock().unwrap();
                assert!(observer.is_none());
                *observer = Some(AdoptedRestartFlockObservation {
                    lease: lease.clone(),
                    before_lock,
                    contended,
                });
                Some((release, entered, observed, ClearAdoptedRestartObservation(lease)))
            } else {
                None
            };

            // The peer never completed the prompt. Expire the original grace
            // only after the pane closure has committed.
            tokio::time::pause();
            let now = Instant::now();
            assert!(now < grace.deadline);
            tokio::time::advance(grace.deadline - now).await;
            tokio::time::resume();

            runner.stopped_since(start, "agent_unresponsive").await;
            let terminal = runner.assert_cancel_terminal(&grace, original.prefix);
            assert!(terminal.metadata.stopped_prompt.is_some());
            tokio::time::timeout(Duration::from_secs(15), actual.observe_sdk_task())
                .await
                .expect("the original SDK task closed after the durable Stop")
                .unwrap();

            if let Some((release, entered, observed, _observer)) = adopted_restart {
                // Drain has proved this adopted exit; the flock cannot block
                // the Native Cancel, terminal publication, or runner exit.
                bounded(entered).await.expect("adopted exit reached restart decision");
                let registry = worker_registry::registry_lock_until(&id, Instant::now() + BOUND)
                    .await
                    .expect("hold the exact session's registry flock");
                assert!(release.release());
                bounded(observed).await.expect("restart decision saw the busy flock");
                let supervisor = &scope.state.acp_supervisor;
                assert_eq!(supervisor.current_lease(&id).as_ref(), Some(&runner.client.lease));
                assert!(supervisor.is_running(&id).await);
                assert!(replacement_peer.requests().is_empty());
                drop(registry);

                // Do not let the reconciler's reaper retire the old handle or
                // independently requeue the retained Load.
                bounded(async {
                    while supervisor.is_running(&id).await {
                        tokio::task::yield_now().await;
                    }
                })
                .await;
            }
            let storage = Storage::open_unwatched("test").unwrap();
            let row = || {
                storage
                    .load_instances_complete()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap()
            };
            let (lease, attempt) = timeout(
                BOUND,
                Box::pin(reconcile_until(&scope.state, &runner.client.lease, async {
                    let load_id = loop {
                        tokio::select! {
                            result = &mut loaded => break result.expect("replacement issued retained Load"),
                            frame = frames.recv() => {
                                let frame = frame.unwrap();
                                if frame.session_id == id {
                                    if let Event::AgentStartupError { message, .. } = frame.event.as_ref() {
                                        panic!("retained Load was refused after Stop: {message}");
                                    }
                                }
                            }
                        }
                    };
                    let lease = scope.state.acp_supervisor.current_lease(&id).unwrap();
                    assert_ne!(lease, runner.client.lease);
                    let replacement_owner = lease.spawned_runner().expect("attested replacement");
                    assert_ne!(replacement_owner, owner);
                    let pending = row();
                    assert_eq!(pending.lifecycle_generation, generation);
                    assert_eq!(pending.acp_session_id.as_deref(), Some(runner.sid.as_str()));
                    let Some(AcpEstablishment::Pending {
                        attempt,
                        dispatch: Some(EstablishmentDispatch::MayHaveIssuedBy(dispatched_by)),
                    }) = pending.acp_establishment
                    else {
                        panic!("replacement must dispatch under its own durable Load attempt");
                    };
                    assert_eq!(dispatched_by, replacement_owner);
                    assert_ne!(attempt.id, original.origin.attempt_id);
                    assert_eq!(attempt.producer, Some(lease.producer_id()));
                    assert_eq!(attempt.generation, generation);
                    assert_eq!(
                        attempt.target,
                        EstablishmentTarget::Load {
                            session_id: runner.sid.clone(),
                            import: false,
                        }
                    );
                    replacement_peer
                        .send(json!({"jsonrpc":"2.0","id":load_id,"result":{}}))
                        .await;
                    loop {
                        let frame = frames.recv().await.unwrap();
                        if frame.session_id != id {
                            continue;
                        }
                        match frame.event.as_ref() {
                            Event::AgentStartupError { message, .. } => {
                                panic!("unexpected replacement startup failure: {message}");
                            }
                            Event::AcpSessionAssigned {
                                acp_session_id,
                                connection_ready: true,
                                ..
                            } if frame.worker_generation == Some(lease.epoch()) => {
                                assert_eq!(acp_session_id, &runner.sid);
                                break (lease, attempt);
                            }
                            _ => {}
                        }
                    }
                })),
            )
            .await
            .unwrap_or_else(|_| {
                let current = scope.state.acp_supervisor.current_lease(&id);
                panic!(
                    "retained successor did not become ready after SDK close (adopted={adopted}, named={named}): lease={}, original Child wait pending={}, replacement requests={:?}",
                    match current {
                        Some(lease) if lease == runner.client.lease => "original",
                        Some(_) => "replacement",
                        None => "none",
                    },
                    predecessor.physical.owned_child_wait_pending(),
                    replacement_peer.requests(),
                );
            });
            let replacement = scope.observe_external_resume(id.clone(), frames).await;
            assert_eq!(replacement.lease, lease);
            replacement.ready().await;
            let receipt = scope
                .observe_crash_replacement(&runner.client, &predecessor, &replacement)
                .await;
            assert_eq!(receipt.attempt.as_ref(), attempt.as_ref());
            assert_eq!(
                row().acp_establishment,
                Some(AcpEstablishment::Applied {
                    attempt_id: attempt.id,
                })
            );

            replacement.shutdown().await.unwrap();
            runner.drain_observer();
            runner.assert_cancel_terminal(&grace, original.prefix);
            let metadata = &terminal.metadata;
            assert_eq!(metadata.scope, EventScope::OperationCurrent);
            let origin = metadata.native_origin.unwrap();
            assert_eq!(origin.generation, generation);
            assert_eq!(origin.attempt_id, original.origin.attempt_id);
            assert_eq!(origin.producer, original.origin.producer);
            assert_eq!(origin.owner, original.origin.owner);
            assert_eq!(
                metadata.prompt_observation,
                Some(AcpPromptObservation::Written {
                    window_id: original.window
                })
            );
            durable
                .apply_scoped_event(terminal.seq, terminal.event.as_ref(), metadata)
                .unwrap();
            assert!(!durable.turn_active && !durable.cancelling);
            assert_eq!(
                runner.native.requests(),
                [
                    "initialize",
                    "session/new",
                    "session/prompt",
                    "session/cancel"
                ],
            );
            assert_eq!(replacement_peer.requests(), ["initialize", "session/load"]);
            })
        })
        .await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn captured_cancel_survives_physical_admission_contention() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            let original = runner
                .start("cancel across actual lifecycle exclusion")
                .await;
            let owner = runner.assert_owner().await;
            let state = runner.state();
            let connection = runner.actual().test_connection_state();
            let gate = state.cancel_send_gate.write().await;
            let start = runner.events.len();
            runner.client.cancel_prompt(None).await.unwrap();
            let grace = armed(&state).await;
            let (busy, observed) = oneshot::channel();
            *connection.test_prompt_admission_busy.lock().unwrap() = Some(busy);
            let storage = crate::session::Storage::open_reference("test").unwrap();
            let exclusion = storage
                .acquire_instance_lifecycle_lock(&runner.client.id)
                .unwrap();
            drop(gate);
            bounded(observed)
                .await
                .expect("captured cancel encounters physical contention");
            assert!(
                timeout(Duration::from_millis(100), async {
                    loop {
                        if runner
                            .native
                            .requests()
                            .iter()
                            .any(|method| method == "session/cancel")
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_err(),
                "no Native cancel while its physical fence is held"
            );
            drop(exclusion);
            runner
                .event_since(start, |event| {
                    matches!(event, Event::CancelRequested { .. })
                })
                .await;
            runner.assert_cancel_grace(&grace).await;
            assert_eq!(runner.assert_owner().await, owner);
            bounded(async {
                while !runner
                    .native
                    .requests()
                    .iter()
                    .any(|method| method == "session/cancel")
                {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let stored = runner
                .store
                .replay_from(&runner.client.id, original.prefix)
                .unwrap();
            let cancels: Vec<_> = stored
                .iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::CancelRequested { .. }))
                .collect();
            assert_eq!(cancels.len(), 1);
            assert_eq!(cancels[0].metadata.scope, EventScope::OperationCurrent);
            assert_eq!(
                cancels[0].metadata.operation.unwrap().correlation,
                grace.scope.as_ref().unwrap().correlation().unwrap()
            );
            assert_eq!(
                runner
                    .native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/cancel")
                    .count(),
                1
            );
            runner.reply(&original, "end_turn").await;
            runner.stopped_since(start, "prompt_complete").await;
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn local_cancel_escalates_after_registry_contention_clears() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            runner.start("local turn with an ignored cancel").await;
            let start = runner.events.len();
            runner.cancel().await;
            runner
                .event_since(start, |event| {
                    matches!(event, Event::CancelRequested { .. })
                })
                .await;
            let grace = armed(&runner.state()).await;
            let connection = runner.actual().test_connection_state();
            let registry =
                crate::process::worker_registry::acquire_registry_lock(&runner.client.id).unwrap();
            let (busy, observed) = oneshot::channel();
            *connection.test_prompt_admission_busy.lock().unwrap() = Some(busy);

            tokio::time::pause();
            tokio::time::advance(grace.deadline.saturating_duration_since(Instant::now())).await;
            tokio::time::resume();
            bounded(observed)
                .await
                .expect("escalation encounters registry contention");
            drop(registry);

            runner.stopped_since(start, "agent_unresponsive").await;
            assert_eq!(
                runner
                    .native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/cancel")
                    .count(),
                1
            );
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn resource_attachments_keep_their_text_or_binary_form_on_the_native_wire() {
    with_managed(|scope| {
        Box::pin(async move {
            let mut runner = Runner::new(scope).await;
            for (mime, data, field, value) in [
                ("text/markdown", b"# hi".as_slice(), "text", "# hi"),
                (
                    "application/json",
                    br#"{"a":1}"#.as_slice(),
                    "text",
                    "{\"a\":1}",
                ),
                ("text/plain", b"hello".as_slice(), "text", "hello"),
                ("text/plain", &[0xff, 0xfe], "blob", "//4="),
                (
                    "application/octet-stream",
                    b"hello".as_slice(),
                    "blob",
                    "aGVsbG8=",
                ),
            ] {
                let att = AttachmentBlob {
                    id: "att-native".into(),
                    kind: PromptAttachmentKind::Resource,
                    mime_type: mime.into(),
                    name: Some("notes".into()),
                    data: data.to_vec(),
                };
                let original = runner.start_with_attachments("", &[att]).await;
                let mut resource = json!({"uri": "attachment:///att-native", "mimeType": mime});
                resource[field] = json!(value);
                assert_eq!(
                    original.request["params"]["prompt"],
                    json!([{"type": "resource", "resource": resource}])
                );
                let start = runner.events.len();
                runner.reply(&original, "end_turn").await;
                runner.stopped_since(start, "prompt_complete").await;
            }
            assert_eq!(
                runner.native.requests(),
                [
                    "initialize",
                    "session/new",
                    "session/prompt",
                    "session/prompt",
                    "session/prompt",
                    "session/prompt",
                    "session/prompt"
                ]
            );
            runner.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn silent_initial_adoption_releases_its_watchdog_on_control_loss() {
    with_managed(|scope| Box::pin(async move {
        let mut runner = Runner::new(scope).await;
        let original = runner.start("actual original remains silent during initial adoption").await;
        runner = runner.adopt(scope, &original).await;
        let state = runner.state();
        let turn = state.terminal_claim.current_turn();
        let start = runner.events.len();
        runner.update(json!({"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"observed Native progress"}})).await;
        runner.event_since(start, |event| matches!(event, Event::AgentMessageChunk { text, .. } if text == "observed Native progress")).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(30)).await;
        runner.client.test_flush_commands().await;
        tokio::time::resume();
        assert!(state.cancel_deadline.lock().unwrap().is_none(), "Native silence does not arm the local orphan watchdog");
        assert!(!state.terminal_claim.claimed());
        assert_eq!(state.terminal_claim.current_turn(), turn);
        assert!(!runner.native.requests().iter().any(|method| method == "session/cancel"));
        let old = runner.close_control().await;
        assert!(old.control_loss().unwrap().turn_in_flight);
        runner.recover(&old).await;
        assert!(!state.terminal_claim.claimed());
        runner.reply(&original, "end_turn").await;
        runner.stopped_since(start, "prompt_complete").await;
        runner.assert_original(&original, AcpOriginalRequestResult::Succeeded, EventScope::HistoryOnly);
        assert_eq!(runner.events[start..].iter().filter(|event| matches!(event, Event::Stopped { .. })).count(), 1);
        assert!(!runner.native.requests().iter().any(|method| method == "session/cancel"));
        runner.shutdown().await;
    })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn recovered_completion_orders_updates_and_applies_rate_limit_parking() {
    with_managed(|scope| Box::pin(async move {
        for (report, stop_reason, reset_after, parked) in [
            ("rejected", "end_turn", 3600, false),
            ("rejected", "cancelled", 3600, false),
            ("allowed", "end_turn", 3600, false),
            ("rejected", "end_turn", -60, false),
            ("rejected", "error", 3600, true),
        ] {
            let mut runner = Runner::new(scope).await;
            let original = runner.start("original Native operation before quota recovery").await;
            let resets_at = crate::time::Timestamp::now().as_unix_secs() + reset_after;
            let usage_start = runner.events.len();
            runner.update(json!({"sessionUpdate":"usage_update","used":1,"size":2,
                "_meta":{"_claude/rateLimit":{"status":"rejected","rateLimitType":"five_hour","resetsAt":resets_at}}})).await;
            runner.event_since(usage_start, |event| matches!(event, Event::UsageUpdated { .. })).await;
            runner.barrier().await;
            let old = runner.close_control().await;
            runner.recover(&old).await;
            if report == "allowed" {
                let start = runner.events.len();
                runner.update(json!({"sessionUpdate":"usage_update","used":1,"size":2,
                    "_meta":{"_claude/rateLimit":{"status":"allowed"}}})).await;
                runner.event_since(start, |event| matches!(event, Event::UsageUpdated { .. })).await;
            }
            let start = runner.events.len();
            for index in 0..100 {
                runner.update(json!({"sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":format!("final-{index}")}})).await;
            }
            if stop_reason == "error" { runner.quota(&original).await; }
            else { runner.reply(&original, stop_reason).await; }
            let stop = runner.stopped_since(start,
                if parked { "rate_limited" } else if stop_reason == "cancelled" { "cancelled" } else { "prompt_complete" }).await;
            let events = &runner.events[start..=stop];
            let chunks: Vec<_> = events.iter().filter_map(|event| {
                if let Event::AgentMessageChunk { text, .. } = event { Some(text.clone()) } else { None }
            }).collect();
            assert_eq!(chunks, (0..100).map(|index| format!("final-{index}")).collect::<Vec<_>>());
            let limits: Vec<_> = events.iter().enumerate().filter_map(|(index, event)| {
                if let Event::RateLimit { info } = event { Some((index, info)) } else { None }
            }).collect();
            assert_eq!(limits.len(), usize::from(parked));
            if parked {
                assert_eq!(limits[0].1.resets_at.unwrap().as_unix_secs(), resets_at);
                assert!(limits[0].0 < events.len() - 1);
            }
            assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped { .. })).count(), 1);
            runner.assert_original(&original,
                if parked { AcpOriginalRequestResult::Failed } else { AcpOriginalRequestResult::Succeeded },
                EventScope::HistoryOnly);
            runner.barrier().await;
            assert!(runner.actual().connection_ready());
            runner.client.test_flush_commands().await;
            let follow_start = runner.events.len();
            let follow = runner.start("next explicit input uses the same actual Native").await;
            assert_ne!(follow.id(), original.id());
            assert_ne!(follow.scope.correlation(), original.scope.correlation());
            assert_ne!(follow.window, original.window);
            assert_eq!(follow.request["params"]["sessionId"], original.request["params"]["sessionId"]);
            runner.reply(&follow, "end_turn").await;
            runner.stopped_since(follow_start, "prompt_complete").await;
            runner.assert_original(&follow, AcpOriginalRequestResult::Succeeded, EventScope::OperationCurrent);
            assert!(!runner.events[follow_start..].iter().any(|event| matches!(event,
                Event::RateLimit { .. } | Event::AcpSessionAssigned { .. } | Event::SessionContextReset { .. })));
            let methods = runner.native.requests();
            assert_eq!(methods.iter().filter(|method| *method == "session/new").count(), 1);
            assert_eq!(methods.iter().filter(|method| *method == "session/prompt").count(), 2);
            assert!(!methods.iter().any(|method| matches!(method.as_str(), "session/load" | "session/fork")));
            runner.shutdown().await;
            assert!(bounded(runner.client.next_event()).await.is_none(), "explicit shutdown ends the actual observer stream");
        }
    })).await;
}
