use crate::acp::{
    acp_client::{control::*, AcpError},
    control_protocol::{self, ControlBody, PromptCompletedMarker},
    event_sender::EventScope,
    state::Event,
};
use agent_client_protocol::JsonRpcMessage as _;
use std::sync::{atomic::Ordering as AtomicOrdering, Arc};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
struct ManagedControlFixture {
    client: crate::server::managed::ManagedClient,
    native: crate::server::managed::NativePeer,
    prompts: mpsc::UnboundedReceiver<serde_json::Value>,
    store: Arc<crate::acp::event_store::EventStore>,
}

impl ManagedControlFixture {
    async fn new(scope: &mut crate::server::managed::ManagedScope) -> Self {
        Self::with_proxy(scope, &[]).await
    }

    async fn with_proxy(
        scope: &mut crate::server::managed::ManagedScope,
        handles: &'static [&'static str],
    ) -> Self {
        let directory = scope.tempdir();
        let session_id = format!("control-native-{}", uuid::Uuid::new_v4());
        let (seen, prompts) = mpsc::unbounded_channel();
        let (config, native) =
            scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                let id = request.get("id")?;
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        let mut result =
                            serde_json::json!({"protocolVersion":1,"agentCapabilities":{}});
                        if !handles.is_empty() {
                            result["_meta"] = serde_json::json!({"aoe":{"proxy":{
                                "plugin_id":"managed-quota-test","protocol_version":2,
                                "primitive_schema_version":4,"handles":handles
                            }}});
                        }
                        Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                    }
                    "session/new" => Some(serde_json::json!({
                        "jsonrpc":"2.0","id":id,"result":{"sessionId":session_id}
                    })),
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], session_id);
                        seen.send(request.clone()).unwrap();
                        None
                    }
                    "session/cancel" => None,
                    method => panic!("unexpected native operation: {method}"),
                }
            });
        let store = Arc::clone(&scope.state.acp_event_store);
        let client = scope.spawn(config, "control-contract").await.unwrap();
        client.ready().await;
        Self {
            client,
            native,
            prompts,
            store,
        }
    }

    async fn start_prompt(&mut self, text: &str) -> serde_json::Value {
        self.client.send_prompt(text, &[]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.prompts.recv())
            .await
            .expect("actual Native prompt received")
            .expect("Native peer remains live")
    }

    async fn adopt_in_flight(self, scope: &mut crate::server::managed::ManagedScope) -> Self {
        let Self {
            client,
            native,
            prompts,
            store,
        } = self;
        let client = scope.adopt(client, true).await;
        client.ready().await;
        Self {
            client,
            native,
            prompts,
            store,
        }
    }

    async fn next_event(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(10), self.client.next_event())
            .await
            .expect("actual SDK publication before deadline")
            .expect("observer remains live")
    }

    async fn complete(&self, request: &serde_json::Value, reason: &str) {
        self.native
            .send(serde_json::json!({
                "jsonrpc":"2.0","id":request["id"],"result":{"stopReason":reason}
            }))
            .await;
    }
}
use std::future::Future;

#[tokio::test]
#[serial_test::serial]
async fn managed_raw_prompt_auth_overrides_quota_before_and_after_adoption() {
    use crate::acp::state::StartupCause;
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            for adopt in [false, true] {
                let mut fixture = ManagedControlFixture::new(scope).await;
                let request = fixture.start_prompt("prompt while signed out").await;
                let mut fixture = if adopt {
                    fixture.adopt_in_flight(scope).await
                } else {
                    fixture
                };
                fixture
                    .native
                    .send(serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "error": {
                            "code": -32000, "message": "Authentication required",
                            "data": {"details": "Sign in to continue", "errorKind": "rate_limit"}
                        }
                    }))
                    .await;
                real_control_deadline(async {
                    let mut saw_auth = false;
                    loop {
                        match fixture.next_event().await {
                            Event::AgentStartupError {
                                cause: Some(StartupCause::AuthRequired),
                                message,
                                ..
                            } => {
                                assert!(message.contains("Sign in to continue"), "{message}");
                                saw_auth = true;
                            }
                            Event::RateLimit { .. } | Event::PromptRuntimeError { .. } => {
                                panic!("sign-in error rendered as quota or generic prompt failure");
                            }
                            Event::Stopped { reason, .. } => {
                                assert!(saw_auth, "prompt stopped without a sign-in diagnosis");
                                assert_eq!(
                                    reason,
                                    if adopt {
                                        "prompt_failed"
                                    } else {
                                        "prompt_rejected"
                                    }
                                );
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .await;
                fixture.client.shutdown().await.unwrap();
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn managed_initialize_auth_details_override_quota() {
    use crate::acp::state::StartupCause;
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let (config, _native) =
                scope.native_peer(directory.path().into(), "codex", "codex", |request| {
                    let id = request.get("id")?;
                    assert_eq!(request["method"], "initialize");
                    Some(serde_json::json!({
                        "jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603, "message": "Internal error",
                            "data": {"details": "Authentication required", "errorKind": "rate_limit"}
                        }
                    }))
                });
            let (session, mut events) = scope.create_observed(config, "startup-auth-details").await;
            real_control_deadline(async {
                loop {
                    let frame = events.recv().await.expect("observer remains live");
                    if frame.session_id != session {
                        continue;
                    }
                    match frame.event.as_ref() {
                        Event::AgentStartupError { cause, message, .. } => {
                            assert_eq!(cause.as_ref(), Some(&StartupCause::AuthRequired), "{message}");
                            assert!(message.contains("Authentication required"), "{message}");
                            break;
                        }
                        Event::RateLimit { .. } | Event::AcpSessionAssigned { .. } => {
                            panic!("startup refusal misclassified: {:?}", frame.event);
                        }
                        _ => {}
                    }
                }
            }).await;
        })
    })
    .await;
}

async fn real_control_deadline<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .expect("actual managed control operation completes")
}

fn observe_real_relay(
    control: &DaemonControlClient,
) -> mpsc::UnboundedReceiver<TestRelayObservation> {
    let (observer, observed) = mpsc::unbounded_channel();
    assert!(control
        .connection_state
        .test_relay_observer
        .lock()
        .unwrap()
        .replace(observer)
        .is_none());
    observed
}

async fn real_relay_observation(
    observed: &mut mpsc::UnboundedReceiver<TestRelayObservation>,
    stage: TestRelayStage,
    method: &str,
) -> serde_json::Value {
    real_control_deadline(async {
        loop {
            let observation = observed
                .recv()
                .await
                .expect("actual relay remains observed");
            if observation.stage == stage && observation.payload["method"] == method {
                return observation.payload;
            }
        }
    })
    .await
}

async fn real_completion_marker(
    observed: &mut mpsc::UnboundedReceiver<TestRelayObservation>,
    stage: TestRelayStage,
    request: &serde_json::Value,
) -> PromptCompletedMarker {
    let method = PromptCompletedMarker::default().method().to_owned();
    let payload = real_relay_observation(observed, stage, &method).await;
    let marker: PromptCompletedMarker = serde_json::from_value(payload["params"].clone()).unwrap();
    let id = marker
        .prompt_req_id
        .or_else(|| marker.adopted.as_ref().map(|adopted| adopted.prompt_req_id));
    assert_eq!(id, request["id"].as_i64());
    marker
}

async fn real_pending_scope(
    control: &DaemonControlClient,
    request: &serde_json::Value,
) -> (
    crate::acp::establishment::NativeRequestScope,
    crate::acp::protocol::AcpPromptWindowId,
) {
    let id = request["id"]
        .as_i64()
        .expect("actual native numeric request id");
    real_control_deadline(async {
        loop {
            let snapshot = {
                let completion = control.completion.lock().unwrap();
                match &*completion {
                    PromptCompletion::Pending {
                        prompt_req_id: Some(pending),
                        scope,
                        window_id: Some(window),
                        ..
                    } if *pending == id => Some((scope.clone(), *window)),
                    _ => None,
                }
            };
            if let Some(snapshot) = snapshot {
                assert_eq!(snapshot.0.owner(), Some(control.peer_identity()));
                assert!(snapshot.0.correlation().is_some());
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

#[tokio::test]
#[serial_test::serial]
async fn managed_prompt_admission_waits_for_the_same_frozen_native_scope() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut fixture = ManagedControlFixture::new(scope).await;
            let actual = fixture.client.actual();
            let state = actual.test_connection_state();
            let control = actual.test_control();
            let receipt = actual
                .establishment_projection()
                .unwrap()
                .receipt_snapshot()
                .unwrap();
            let (prepared, prepared_wait) = oneshot::channel();
            let (release, release_wait) = oneshot::channel();
            let (busy, busy_wait) = oneshot::channel();
            assert!(state
                .test_prompt_admission
                .lock()
                .unwrap()
                .replace((prepared, release_wait))
                .is_none());
            assert!(state
                .test_prompt_admission_busy
                .lock()
                .unwrap()
                .replace(busy)
                .is_none());
            fixture
                .client
                .send_prompt("one frozen original across actual contention", &[])
                .await
                .unwrap();
            real_control_deadline(prepared_wait).await.unwrap();
            let storage = crate::session::Storage::open_reference("test").unwrap();
            let exclusion = storage
                .acquire_instance_lifecycle_lock(&fixture.client.id)
                .unwrap();
            release.send(()).unwrap();
            real_control_deadline(busy_wait).await.unwrap();
            assert!(
                state.test_admission_available(),
                "no admission mutex is retained across the physical wait"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), fixture.prompts.recv())
                    .await
                    .is_err(),
                "actual RegistryBusy was observed before this no-write window"
            );
            assert_eq!(
                fixture
                    .native
                    .requests()
                    .iter()
                    .filter(|method| method.as_str() == "session/prompt")
                    .count(),
                0
            );
            drop(exclusion);
            let request = real_control_deadline(fixture.prompts.recv()).await.unwrap();
            let (original_scope, window) = real_pending_scope(&control, &request).await;
            assert_eq!(original_scope.owner(), Some(receipt.owner));
            assert_eq!(
                actual
                    .establishment_projection()
                    .unwrap()
                    .receipt_snapshot()
                    .unwrap()
                    .as_ref(),
                receipt.as_ref()
            );
            fixture.complete(&request, "end_turn").await;
            real_events_until_stopped(&mut fixture, "prompt_complete").await;
            assert_one_real_stopped(&fixture, 0, &request, &original_scope, window);
            let methods = fixture.native.requests();
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| method.as_str() == "session/new")
                    .count(),
                1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| method.as_str() == "session/prompt")
                    .count(),
                1
            );
            assert!(!methods.iter().any(|method| method == "session/load"));
            fixture.client.shutdown().await.unwrap();
        })
    })
    .await;
}

fn assert_real_settled(
    control: &DaemonControlClient,
    request: &serde_json::Value,
    scope: &crate::acp::establishment::NativeRequestScope,
    window: crate::acp::protocol::AcpPromptWindowId,
) {
    let settled = control.settled.lock().unwrap();
    let settled = settled
        .as_ref()
        .expect("actual correlated result is held for its marker");
    assert_eq!(Some(settled.prompt_req_id), request["id"].as_i64());
    assert_eq!(settled.correlation, scope.correlation());
    match &settled.result {
        ControlPromptResult::Outcome {
            evidence: Some(evidence),
            ..
        } => {
            assert_eq!(Some(evidence.prompt_req_id), request["id"].as_i64());
            assert_eq!(&evidence.scope, scope);
            assert_eq!(evidence.window_id, window);
            assert_eq!(evidence.receipt.owner, control.peer_identity());
            assert_eq!(
                evidence.receipt.session_id(),
                request["params"]["sessionId"].as_str()
            );
        }
        other => panic!("actual native result must retain real evidence: {other:?}"),
    }
}

async fn real_events_until_stopped(
    fixture: &mut ManagedControlFixture,
    expected_reason: &str,
) -> Vec<Event> {
    real_control_deadline(async {
        let mut events = Vec::new();
        loop {
            let event = fixture.next_event().await;
            assert!(
                !matches!(
                    &event,
                    Event::AgentStartupError { .. } | Event::AcpConnectionUnavailable { .. }
                ),
                "live native operation unexpectedly failed: {event:?}"
            );
            assert!(!serde_json::to_string(&event)
                .unwrap()
                .contains("privateTokenMarker"));
            let stopped = if let Event::Stopped { reason, .. } = &event {
                assert_eq!(reason, expected_reason);
                true
            } else {
                false
            };
            events.push(event);
            if stopped {
                return events;
            }
        }
    })
    .await
}

fn assert_one_real_stopped(
    fixture: &ManagedControlFixture,
    after: u64,
    request: &serde_json::Value,
    scope: &crate::acp::establishment::NativeRequestScope,
    window: crate::acp::protocol::AcpPromptWindowId,
) {
    let stored = fixture
        .store
        .replay_from(&fixture.client.id, after)
        .unwrap();
    let stops: Vec<_> = stored
        .iter()
        .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
        .collect();
    assert_eq!(
        stops.len(),
        1,
        "one publication belongs to this original request"
    );
    let metadata = &stops[0].metadata;
    assert_eq!(metadata.native_prompt_id, request["id"].as_i64());
    assert_eq!(
        metadata.operation.map(|operation| operation.correlation),
        scope.correlation()
    );
    assert_eq!(
        metadata.prompt_observation,
        Some(crate::acp::protocol::AcpPromptObservation::Written { window_id: window })
    );
    assert!(metadata.native_origin.is_some());
}

#[derive(Clone, Copy, Debug)]
enum RealAdoptedOutcome {
    Completed,
    Error,
    Quota,
}

impl RealAdoptedOutcome {
    fn reason(self) -> &'static str {
        match self {
            Self::Completed => "prompt_complete",
            Self::Error => "prompt_failed",
            Self::Quota => "rate_limited",
        }
    }

    async fn reply(self, fixture: &ManagedControlFixture, request: &serde_json::Value) {
        if matches!(self, Self::Quota) {
            fixture.native.send(serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/update", "params":{
                        "sessionId":request["params"]["sessionId"],
                        "update":{"sessionUpdate":"usage_update","used":100,"size":200,
                            "_meta":{"_claude/rateLimit":{
                                "status":"rejected","rateLimitType":"five_hour","resetsAt":4_102_444_800_i64
                            }}
                        }
                    }
                })).await;
        }
        let response = match self {
            Self::Completed => serde_json::json!({
                "jsonrpc":"2.0", "id":request["id"], "result":{"stopReason":"end_turn"}
            }),
            Self::Error => serde_json::json!({
                "jsonrpc":"2.0", "id":request["id"], "error":{
                    "code":-32603, "message":"original request failed",
                    "data":{"errorKind":"provider_error", "privateTokenMarker":"must-not-leak"}
                }
            }),
            Self::Quota => serde_json::json!({
                "jsonrpc":"2.0", "id":request["id"], "error":{
                    "code":-32000, "message":"rate limit exceeded",
                    "data":{"errorKind":"rate_limit", "privateTokenMarker":"must-not-leak"}
                }
            }),
        };
        fixture.native.send(response).await;
    }
}
#[tokio::test]
#[serial_test::serial]
async fn only_a_raw_end_turn_carries_prompt_validation_evidence() {
    use crate::acp::provider_switch::{
        PromptCandidate, PromptValidationKind, PromptValidationOrigin,
    };
    use crate::acp::state::TurnIdentity;
    use crate::server::managed::with_managed;

    #[derive(Debug)]
    enum Signal {
        None,
        TurnError(&'static str),
        Windows(&'static [&'static str]),
        Cancel,
    }

    with_managed(|scope| {
        Box::pin(async move {
            let user = PromptValidationKind::User;
            for adopted in [false, true] {
                for (kind, stop_reason, signal, valid) in [
                    (user, Some("end_turn"), Signal::None, true),
                    (
                        PromptValidationKind::DiffComments,
                        Some("end_turn"),
                        Signal::None,
                        true,
                    ),
                    (user, None, Signal::None, false),
                    (user, Some("cancelled"), Signal::None, false),
                    (user, Some("max_tokens"), Signal::None, false),
                    (user, Some("refusal"), Signal::None, false),
                    (
                        user,
                        Some("end_turn"),
                        Signal::TurnError("rate_limit"),
                        false,
                    ),
                    (
                        user,
                        Some("end_turn"),
                        Signal::TurnError("auth_required"),
                        false,
                    ),
                    (
                        user,
                        Some("end_turn"),
                        Signal::Windows(&["rejected"]),
                        false,
                    ),
                    // A later `allowed` report must not erase the rejected window.
                    (
                        user,
                        Some("end_turn"),
                        Signal::Windows(&["rejected", "allowed"]),
                        false,
                    ),
                    (user, Some("end_turn"), Signal::Cancel, false),
                ] {
                    let case = format!("adopted={adopted} {kind:?} {stop_reason:?} {signal:?}");
                    let origin = PromptValidationOrigin { seq: 42, kind };
                    let mut fixture =
                        ManagedControlFixture::with_proxy(scope, &["rate_limit", "turn_error"])
                            .await;
                    fixture
                        .client
                        .send_prompt_observing(
                            "validate",
                            "validate",
                            &[],
                            (!adopted).then_some(origin),
                        )
                        .await
                        .unwrap();
                    let request =
                        tokio::time::timeout(Duration::from_secs(10), fixture.prompts.recv())
                            .await
                            .expect("actual Native prompt received")
                            .expect("Native peer remains live");
                    let request_id = request["id"].as_i64().unwrap();
                    let restored_turn = TurnIdentity {
                        generation: 19,
                        ordinal: 3,
                    };
                    if adopted {
                        fixture = fixture.adopt_in_flight(scope).await;
                        fixture.client.seed_prompt_candidate(PromptCandidate {
                            request_id,
                            origin,
                            native_session_id: request["params"]["sessionId"]
                                .as_str()
                                .unwrap()
                                .into(),
                            turn: restored_turn,
                        });
                    }
                    let details: Vec<serde_json::Value> = match signal {
                        Signal::None => Vec::new(),
                        Signal::TurnError(kind) => vec![serde_json::json!({
                            "v":4,"key":kind,"turn_error":{"kind":kind}
                        })],
                        Signal::Windows(statuses) => statuses
                            .iter()
                            .map(|status| {
                                serde_json::json!({
                                    "v":4,"key":status,"rate_limit":{"status":status}
                                })
                            })
                            .collect(),
                        Signal::Cancel => {
                            fixture.client.cancel_prompt(None).await.unwrap();
                            Vec::new()
                        }
                    };
                    for detail in details {
                        fixture
                            .native
                            .send(serde_json::json!({
                                "jsonrpc":"2.0","method":"session/update","params":{
                                    "sessionId":request["params"]["sessionId"],
                                    "update":{"sessionUpdate":"agent_message_chunk",
                                        "content":{"type":"text","text":""},
                                        "_meta":{"aoe":detail}}
                                }
                            }))
                            .await;
                    }
                    match stop_reason {
                        Some(reason) => fixture.complete(&request, reason).await,
                        None => {
                            fixture
                                .native
                                .send(serde_json::json!({
                                    "jsonrpc":"2.0","id":request["id"],"result":{}
                                }))
                                .await
                        }
                    }
                    let evidence = loop {
                        if let Event::Stopped {
                            prompt_response, ..
                        } = fixture.next_event().await
                        {
                            break prompt_response;
                        }
                    };
                    assert_eq!(evidence.is_some(), valid, "{case}");
                    if let Some(evidence) = evidence {
                        assert_eq!(evidence.request_id, request_id, "{case}");
                        assert_eq!(evidence.origin, origin, "{case}");
                        assert_eq!(evidence.raw_stop_reason, "end_turn", "{case}");
                        if adopted {
                            assert_eq!(evidence.original_turn_identity, restored_turn, "{case}");
                        }
                    }
                    fixture.client.shutdown().await.unwrap();
                }
            }
        })
    })
    .await;
}
#[tokio::test]
#[serial_test::serial]
async fn managed_adopted_original_outcomes_preserve_the_next_explicit_input() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
            Box::pin(async move {
                for case in [
                    RealAdoptedOutcome::Completed,
                    RealAdoptedOutcome::Error,
                    RealAdoptedOutcome::Quota,
                ] {
                    let mut fixture = ManagedControlFixture::new(scope).await;
                    let request = fixture.start_prompt("real original before adoption").await;
                    let mut fixture = fixture.adopt_in_flight(scope).await;
                    let actual = fixture.client.actual();
                    let control = actual.test_control();
                    let state = actual.test_connection_state();
                    let terminal = state.test_terminal.get().unwrap().clone();
                    let in_flight = state.test_in_flight.get().unwrap().clone();
                    let head = match &*control.completion.lock().unwrap() {
                        PromptCompletion::Adopted(Some(head)) => head.clone(),
                        _ => panic!("actual adoption retains its genuine original head"),
                    };
                    assert_eq!(Some(head.prompt_req_id), request["id"].as_i64());
                    assert_eq!(head.scope.owner(), Some(control.peer_identity()));
                    assert!(head.scope.correlation().is_some());
                    assert_ne!(control.peer_identity().pid, std::process::id());
                    let turn = terminal.current_turn();
                    let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                    assert!(!terminal.claimed());
                    assert!(in_flight.load(AtomicOrdering::Acquire));
                    case.reply(&fixture, &request).await;
                    let events = real_events_until_stopped(&mut fixture, case.reason()).await;
                    let errors: Vec<_> = events
                        .iter()
                        .enumerate()
                        .filter(|(_, event)| matches!(event, Event::PromptRuntimeError { .. }))
                        .collect();
                    let quotas: Vec<_> = events
                        .iter()
                        .enumerate()
                        .filter(|(_, event)| matches!(event, Event::RateLimit { .. }))
                        .collect();
                    match case {
                        RealAdoptedOutcome::Completed => {
                            assert!(errors.is_empty() && quotas.is_empty())
                        }
                        RealAdoptedOutcome::Error => {
                            assert_eq!(errors.len(), 1);
                            assert!(quotas.is_empty());
                            assert!(errors[0].0 < events.len() - 1);
                            match errors[0].1 {
                                Event::PromptRuntimeError {
                                    message,
                                    evidence: Some(evidence),
                                    ..
                                } => {
                                    assert_eq!(message, "original request failed");
                                    assert_eq!(
                                        evidence.source,
                                        crate::session::ErrorEvidenceSource::RunnerCompletion
                                    );
                                    assert_eq!(
                                        evidence.runtime,
                                        crate::session::RuntimeEvidence::Unknown
                                    );
                                    assert_eq!(evidence.origin, None);
                                    assert_eq!(evidence.retryable, None);
                                }
                                event => panic!("expected bounded original diagnostic: {event:?}"),
                            }
                        }
                        RealAdoptedOutcome::Quota => {
                            assert!(errors.is_empty());
                            assert_eq!(quotas.len(), 1);
                            assert!(quotas[0].0 < events.len() - 1);
                            assert!(matches!(quotas[0].1, Event::RateLimit { info }
                            if info.resets_at.is_some_and(|at| at.as_unix_secs() == 4_102_444_800)));
                        }
                    }
                    assert_eq!(terminal.current_turn(), turn);
                    assert!(terminal.claimed());
                    assert!(!in_flight.load(AtomicOrdering::Acquire));
                    assert_one_real_stopped(
                        &fixture,
                        before,
                        &request,
                        &head.scope,
                        head.window_id,
                    );
                    let before_next = fixture.store.highest_seq(&fixture.client.id).unwrap();
                    let next = fixture
                        .start_prompt("next explicit original after native result")
                        .await;
                    assert_ne!(next["id"], request["id"]);
                    assert_eq!(next["params"]["sessionId"], request["params"]["sessionId"]);
                    let (next_scope, next_window) = real_pending_scope(&control, &next).await;
                    assert_ne!(next_scope.correlation(), head.scope.correlation());
                    assert_ne!(next_window, head.window_id);
                    fixture.complete(&next, "end_turn").await;
                    let events = real_events_until_stopped(&mut fixture, "prompt_complete").await;
                    assert!(!events.iter().any(|event| matches!(
                        event,
                        Event::PromptRuntimeError { .. }
                            | Event::RateLimit { .. }
                            | Event::SessionContextReset { .. }
                    )));
                    assert_one_real_stopped(&fixture, before_next, &next, &next_scope, next_window);
                    let methods = fixture.native.requests();
                    assert_eq!(
                        methods
                            .iter()
                            .filter(|method| *method == "session/new")
                            .count(),
                        1
                    );
                    assert_eq!(
                        methods
                            .iter()
                            .filter(|method| *method == "session/prompt")
                            .count(),
                        2
                    );
                    assert!(!methods.iter().any(|method| matches!(
                        method.as_str(),
                        "session/load" | "session/fork" | "session/cancel"
                    )));
                    fixture.client.shutdown().await.unwrap();
                }
            })
        })
        .await;
}
#[tokio::test]
#[serial_test::serial]
async fn managed_old_completion_markers_cannot_consume_the_next_local_outcome() {
    use crate::acp::event_sender::{EventScope, SdkEvent};
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            for adopt_original in [false, true] {
                let mut fixture = ManagedControlFixture::new(scope).await;
                let original = fixture.start_prompt("first real original").await;
                let mut fixture = if adopt_original { fixture.adopt_in_flight(scope).await } else { fixture };
                let actual = fixture.client.actual();
                let control = actual.test_control();
                let state = actual.test_connection_state();
                let terminal = state.test_terminal.get().unwrap().clone();
                let in_flight = state.test_in_flight.get().unwrap().clone();
                let mut observed = observe_real_relay(&control);
                fixture.complete(&original, "end_turn").await;
                let old_marker = real_completion_marker(&mut observed, TestRelayStage::Relayed, &original).await;
                assert_eq!(old_marker.adopted.is_some(), adopt_original);
                real_events_until_stopped(&mut fixture, "prompt_complete").await;
                let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                let next = fixture.start_prompt("second real original").await;
                let (next_scope, next_window) = real_pending_scope(&control, &next).await;
                let next_turn = terminal.current_turn();
                assert!(!terminal.claimed());
                assert!(in_flight.load(AtomicOrdering::Acquire));
                let shim = state.test_shim.get().unwrap().clone();
                let write = shim.lock().await;
                fixture.complete(&next, "end_turn").await;
                let next_marker = real_completion_marker(&mut observed, TestRelayStage::Prepared, &next).await;
                assert_real_settled(&control, &next, &next_scope, next_window);
                control.deliver_prompt_completion(old_marker.clone());
                assert_real_settled(&control, &next, &next_scope, next_window);
                if let Some(adopted) = old_marker.adopted {
                    let evidence = adopted.evidence.as_ref().expect("actual original evidence");
                    assert_eq!(Some(evidence.prompt_req_id), original["id"].as_i64());
                    let old_correlation = evidence.scope.correlation();
                    let old_window = evidence.window_id;
                    let (events, mut received) = mpsc::channel::<SdkEvent>(4);
                    let events: crate::acp::event_sender::EventSender = events.into();
                    let publication = publish_adopted_completion(
                        *adopted, &events, &control, &in_flight, &terminal, |_| Default::default(), None,
                    ).await;
                    assert!(matches!(publication, AdoptedCompletionPublication::Historical));
                    let data = match received.recv().await.unwrap() {
                        SdkEvent::Data(data) => data,
                        other => panic!("pure history consumer expects Data, got {other:?}"),
                    };
                    assert!(matches!(data.event.as_ref(), Event::Stopped {reason,..} if reason == "prompt_complete"));
                    assert_eq!(data.metadata.scope, EventScope::HistoryOnly);
                    assert_eq!(data.metadata.native_prompt_id, original["id"].as_i64());
                    assert_eq!(data.metadata.operation.map(|operation| operation.correlation), old_correlation);
                    assert_eq!(data.metadata.prompt_observation, Some(
                        crate::acp::protocol::AcpPromptObservation::Written { window_id: old_window }
                    ));
                    assert!(matches!(received.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                } else {
                    assert_ne!(old_marker.prompt_req_id, next_marker.prompt_req_id);
                    assert_ne!(old_marker.correlation, next_marker.correlation);
                }
                assert_real_settled(&control, &next, &next_scope, next_window);
                assert_eq!(terminal.current_turn(), next_turn);
                assert!(!terminal.claimed());
                assert!(in_flight.load(AtomicOrdering::Acquire));
                drop(write);
                real_completion_marker(&mut observed, TestRelayStage::Relayed, &next).await;
                real_events_until_stopped(&mut fixture, "prompt_complete").await;
                assert_one_real_stopped(&fixture, before, &next, &next_scope, next_window);
                assert_eq!(fixture.native.requests().iter().filter(|method| *method == "session/prompt").count(), 2);
                fixture.client.shutdown().await.unwrap();
            }
        })).await;
}
#[tokio::test]
#[serial_test::serial]
async fn managed_duplicate_local_prompt_preserves_the_real_first_waiter() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut fixture = ManagedControlFixture::new(scope).await;
            let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
            let request = fixture
                .start_prompt("only this original may reach native stdin")
                .await;
            let actual = fixture.client.actual();
            let control = actual.test_control();
            let (pending_scope, window) = real_pending_scope(&control, &request).await;
            let duplicate = control
                .prompt(request["params"].clone(), pending_scope.clone(), None)
                .await;
            assert!(matches!(duplicate, Err(AcpError::Protocol(_))));
            let (still_pending, still_window) = real_pending_scope(&control, &request).await;
            assert_eq!(still_pending, pending_scope);
            assert_eq!(still_window, window);
            assert_eq!(
                fixture
                    .native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            fixture.complete(&request, "cancelled").await;
            real_events_until_stopped(&mut fixture, "cancelled").await;
            assert_one_real_stopped(&fixture, before, &request, &pending_scope, window);
            assert_eq!(
                fixture
                    .native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            assert!(!fixture
                .native
                .requests()
                .iter()
                .any(|method| method == "session/cancel"));

            // A NUL takes six bytes on the JSON wire.
            let text = "\0".repeat(control_protocol::MAX_CONTROL_FRAME_BYTES as usize / 6 + 1);
            let mut oversized = request["params"].clone();
            oversized["prompt"] = serde_json::json!([{ "type": "text" }]);
            oversized["prompt"][0]["text"] = serde_json::Value::String(text);
            let refused = control.prompt(oversized, pending_scope, None).await;
            assert!(matches!(
                refused,
                Err(AcpError::Protocol(message)) if message == "prompt exceeds runner control capacity"
            ));
            let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
            let next = fixture.start_prompt("valid input after the size refusal").await;
            let (next_scope, next_window) = real_pending_scope(&control, &next).await;
            fixture.complete(&next, "end_turn").await;
            real_events_until_stopped(&mut fixture, "prompt_complete").await;
            assert_one_real_stopped(&fixture, before, &next, &next_scope, next_window);
            assert_eq!(
                fixture
                    .native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                2
            );
            fixture.client.shutdown().await.unwrap();
        })
    })
    .await;
}
#[derive(Clone, Copy, Debug)]
enum RealRelayTiming {
    MarkerWriteFails,
    LaterWriteFails,
    ControlEofBeforeResult,
}
async fn run_managed_prompt_relay(name: &'static str, timing: RealRelayTiming) {
    use crate::server::managed::with_managed;
    use tokio::io::AsyncWriteExt as _;
    if crate::process::runner::test_support::managed_runner::child_if_requested(name).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
                let inspection = scope.inspect_next_runner(name);
                let mut fixture = ManagedControlFixture::new(scope).await;
                let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                let request = fixture.start_prompt("real local original held for relay timing").await;
                let actual = fixture.client.actual();
                let control = actual.test_control();
                let state = actual.test_connection_state();
                let (pending_scope, window) = real_pending_scope(&control, &request).await;
                assert_ne!(control.peer_identity().pid, std::process::id());
                let mut observed = observe_real_relay(&control);
                let shim = state.test_shim.get().unwrap().clone();
                let mut update_release = None;
                if matches!(timing, RealRelayTiming::LaterWriteFails) {
                    let (gate, release, entered) = scope.gate();
                    actual.gate_next_update(gate);
                    fixture.native.send(serde_json::json!({
                        "jsonrpc":"2.0", "method":"session/update", "params":{
                            "sessionId":request["params"]["sessionId"], "update":{
                                "sessionUpdate":"agent_message_chunk",
                                "content":{"type":"text", "text":"real update before the original result"}
                            }
                        }
                    })).await;
                    real_control_deadline(entered).await.unwrap();
                    update_release = Some(release);
                }
                match timing {
                    RealRelayTiming::MarkerWriteFails => {
                        let mut write = shim.lock().await;
                        fixture.complete(&request, "cancelled").await;
                        real_completion_marker(&mut observed, TestRelayStage::Prepared, &request).await;
                        assert_real_settled(&control, &request, &pending_scope, window);
                        write.shutdown().await.unwrap();
                        drop(write);
                        real_completion_marker(&mut observed, TestRelayStage::Failed, &request).await;
                    }
                    RealRelayTiming::LaterWriteFails => {
                        fixture.complete(&request, "cancelled").await;
                        real_completion_marker(&mut observed, TestRelayStage::Relayed, &request).await;
                        assert_real_settled(&control, &request, &pending_scope, window);
                        let mut write = shim.lock().await;
                        fixture.native.send(serde_json::json!({
                            "jsonrpc":"2.0", "method":"session/update", "params":{
                                "sessionId":request["params"]["sessionId"], "update":{
                                    "sessionUpdate":"agent_message_chunk",
                                    "content":{"type":"text", "text":"the later relay whose real write must fail"}
                                }
                            }
                        })).await;
                        let later = real_relay_observation(&mut observed, TestRelayStage::Prepared, "session/update").await;
                        assert_eq!(later["params"]["update"]["content"]["text"],
                            "the later relay whose real write must fail");
                        write.shutdown().await.unwrap();
                        drop(write);
                        real_relay_observation(&mut observed, TestRelayStage::Failed, "session/update").await;
                    }
                    RealRelayTiming::ControlEofBeforeResult => { inspection.query("close-control").await; }
                }
                // A real loss may cancel the callback receiver before release.
                if let Some(release) = update_release { let _ = release.release(); }
                let events = real_control_deadline(async {
                    let mut events = Vec::new();
                    loop {
                        let event = fixture.next_event().await;
                        assert!(!matches!(&event, Event::AgentStartupError { .. }), "{event:?}");
                        let unavailable = matches!(&event, Event::AcpConnectionUnavailable { .. });
                        events.push(event);
                        if unavailable { break events; }
                    }
                }).await;
                let loss = state.loss().expect("a real relay/control endpoint ended");
                if matches!(timing, RealRelayTiming::ControlEofBeforeResult) {
                    assert_eq!(loss.source, crate::acp::state::AcpConnectionSource::Control);
                    assert_eq!(loss.cause, crate::acp::state::AcpConnectionCause::IncomingEnded);
                } else {
                    // The actual shim writer and SDK reader can race to observe
                    // this physical closure. Failed above proves the write I/O;
                    // the first real typed cause must remain sticky below.
                    assert!(matches!((loss.source, loss.cause),
                        (crate::acp::state::AcpConnectionSource::Control,
                         crate::acp::state::AcpConnectionCause::ForwardPumpEnded)
                        | (crate::acp::state::AcpConnectionSource::Sdk,
                           crate::acp::state::AcpConnectionCause::IncomingEnded)
                    ), "unexpected observed relay loss: {loss:?}");
                }
                assert!(!control.peer_process.exited().unwrap(), "control/shim EOF is not native owner death");
                let fatal = events.iter().position(|event| matches!(event,
                    Event::AcpConnectionUnavailable { .. }
                )).unwrap();
                assert_eq!(events.iter().filter(|event| matches!(event,
                    Event::AcpConnectionUnavailable { .. }
                )).count(), 1);
                if matches!(timing, RealRelayTiming::ControlEofBeforeResult) {
                    assert!(!events.iter().any(|event| matches!(event,
                        Event::Stopped {reason,..} if reason == "prompt_complete" || reason == "cancelled"
                    )));
                    let stored = fixture.store.replay_from(&fixture.client.id, before).unwrap();
                    assert!(!stored.iter().any(|stored|
                        matches!(stored.event.as_ref(), Event::Stopped { .. })
                            && stored.metadata.native_prompt_id == request["id"].as_i64()
                            && stored.metadata.operation.is_some_and(|operation| operation.outcome.is_some())
                    ), "an unanswered original has no native result evidence");
                } else {
                    let stopped = events.iter().position(|event| matches!(event,
                        Event::Stopped {reason,..} if reason == "cancelled"
                    )).expect("the actual original stop reason survives the failed route");
                    assert!(stopped < fatal);
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped { .. })).count(), 1);
                    assert!(!events.iter().any(|event| matches!(event,
                        Event::PromptRuntimeError { .. } | Event::RateLimit { .. }
                    )));
                    assert_one_real_stopped(&fixture, before, &request, &pending_scope, window);
                }
                let native_requests = fixture.native.requests();
                assert_eq!(native_requests.iter().filter(|method| *method == "session/prompt").count(), 1);
                assert!(matches!(control.cancel(pending_scope.clone()).await,
                    Err(AcpError::ConnectionUnavailable(observation)) if observation == loss));
                let refused = control
                    .prompt(request["params"].clone(), pending_scope.clone(), None)
                    .await;
                assert!(matches!(refused,
                    Err(AcpError::ConnectionUnavailable(observation)) if observation == loss));
                assert_eq!(fixture.native.requests(), native_requests);
                assert_eq!(state.loss(), Some(loss));
                fixture.client.refresh_after_control_loss().await;
                assert_eq!(fixture.client.connected_runner(), Some(control.peer_identity()));
                if !matches!(timing, RealRelayTiming::ControlEofBeforeResult) {
                    assert_one_real_stopped(&fixture, before, &request, &pending_scope, window);
                }
                fixture.client.stop_session().await;
                assert_eq!(fixture.native.requests(), native_requests,
                    "physical cleanup cannot send native input after observed loss");
                assert_eq!(state.loss(), Some(loss));
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn managed_prompt_relays_preserve_results_and_fence_eof() {
    run_managed_prompt_relay(
        "server::control_server_tests::managed_prompt_relays_preserve_results_and_fence_eof",
        RealRelayTiming::ControlEofBeforeResult,
    )
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn failed_marker_relay_preserves_completed_result_without_further_native_controls() {
    run_managed_prompt_relay(
            "server::control_server_tests::failed_marker_relay_preserves_completed_result_without_further_native_controls",
            RealRelayTiming::MarkerWriteFails,
        ).await;
}

#[tokio::test]
#[serial_test::serial]
async fn failed_relay_after_a_relayed_marker_preserves_completed_result() {
    run_managed_prompt_relay(
            "server::control_server_tests::failed_relay_after_a_relayed_marker_preserves_completed_result",
            RealRelayTiming::LaterWriteFails,
        ).await;
}

#[tokio::test]
#[serial_test::serial]
async fn deferred_original_error_pair_cannot_settle_the_next_real_prompt() {
    use crate::acp::event_sender::{EventScope, SdkEvent};
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let mut fixture = ManagedControlFixture::new(scope).await;
            let original = fixture.start_prompt("actual original before adoption").await;
            let mut fixture = fixture.adopt_in_flight(scope).await;
            let actual = fixture.client.actual();
            let control = actual.test_control();
            let state = actual.test_connection_state();
            let terminal = state.test_terminal.get().unwrap().clone();
            let in_flight = state.test_in_flight.get().unwrap().clone();
            let mut observed = observe_real_relay(&control);
            RealAdoptedOutcome::Error.reply(&fixture, &original).await;
            let marker = real_completion_marker(&mut observed, TestRelayStage::Relayed, &original).await;
            real_events_until_stopped(&mut fixture, "prompt_failed").await;
            let adopted = marker.adopted.expect("real adopted Native error marker");
            let evidence = adopted.evidence.as_ref().expect("real original result evidence");
            let old_correlation = evidence.scope.correlation();
            let old_window = evidence.window_id;
            let (events, mut received) = mpsc::channel::<SdkEvent>(2);
            let events: crate::acp::event_sender::EventSender = events.into();
            events.send(Event::AvailableCommandsUpdated { commands: vec![] }).await.unwrap();
            let publication = publish_adopted_completion(
                *adopted, &events, &control, &in_flight, &terminal, |_| Default::default(), None,
            );
            tokio::pin!(publication);
            assert!(futures_util::poll!(publication.as_mut()).is_pending());
            let next = fixture.start_prompt("distinct actual input while historical pair waits").await;
            let (next_scope, next_window) = real_pending_scope(&control, &next).await;
            let next_turn = terminal.current_turn();
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            assert!(matches!(received.recv().await, Some(SdkEvent::Data(data))
                if matches!(data.event.as_ref(), Event::AvailableCommandsUpdated { .. })));
            assert!(matches!(real_control_deadline(publication).await,
                AdoptedCompletionPublication::Historical));
            for diagnostic in [true, false] {
                let data = match real_control_deadline(received.recv()).await.unwrap() {
                    SdkEvent::Data(data) => data,
                    other => panic!("expected historical original component: {other:?}"),
                };
                assert_eq!(data.metadata.scope, EventScope::HistoryOnly);
                assert_eq!(data.metadata.native_prompt_id, original["id"].as_i64());
                assert_eq!(data.metadata.operation.map(|operation| operation.correlation), old_correlation);
                assert_eq!(data.metadata.prompt_observation, Some(
                    crate::acp::protocol::AcpPromptObservation::Written { window_id: old_window }));
                if diagnostic {
                    assert!(matches!(data.event.as_ref(), Event::PromptRuntimeError { .. }));
                } else {
                    assert!(matches!(data.event.as_ref(), Event::Stopped {reason,..} if reason == "prompt_failed"));
                }
            }
            assert!(matches!(received.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
            assert_eq!(real_pending_scope(&control, &next).await, (next_scope, next_window));
            assert_eq!(terminal.current_turn(), next_turn);
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            fixture.complete(&next, "end_turn").await;
            real_events_until_stopped(&mut fixture, "prompt_complete").await;
            assert_eq!(fixture.native.requests().iter().filter(|method| *method == "session/prompt").count(), 2);
            fixture.client.shutdown().await.unwrap();
        })).await;
}

async fn own_stop(fixture: &ManagedControlFixture, request: &serde_json::Value) {
    real_control_deadline(async {
                loop {
                    let events = fixture.store.replay_from(&fixture.client.id, 0).unwrap();
                    if events.iter().any(|stored| {
                        stored.metadata.scope == EventScope::OperationCurrent
                            && stored.metadata.native_prompt_id == request["id"].as_i64()
                            && matches!(stored.event.as_ref(), Event::Stopped {reason,..} if reason == "prompt_complete")
                    }) { break; }
                    tokio::task::yield_now().await;
                }
            }).await;
}

async fn drained_old_completion(
    fixture: &mut ManagedControlFixture,
    callback_id: &str,
    forbidden: &std::path::Path,
) {
    fixture.native.send(serde_json::json!({"jsonrpc":"2.0","id":callback_id,
                "method":"fs/write_text_file","params":{
                    "sessionId":"foreign-correlation-barrier","path":forbidden,"content":"must not be written"
                }})).await;
    let reply = real_control_deadline(fixture.native.reply()).await;
    assert_eq!(reply["id"], callback_id);
    assert_eq!(reply["error"]["code"], control_protocol::INVALID_PARAMS);
    assert!(!forbidden.exists());
    // A direct refusal proves reader progress, not SDK or parent application.
    let barrier = format!("parent-processed-{callback_id}");
    fixture
        .native
        .send(
            serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"foreign-correlation-barrier","update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":barrier}
                }
            }}),
        )
        .await;
    real_control_deadline(async {
        loop {
            let events = fixture.store.replay_from(&fixture.client.id, 0).unwrap();
            if let Some(stored) = events.iter().find(|stored| {
                matches!(stored.event.as_ref(),
                    Event::AgentMessageChunk { text, .. } if text == &barrier
                )
            }) {
                assert_eq!(stored.metadata.scope, EventScope::HistoryOnly);
                assert_eq!(
                    stored
                        .metadata
                        .reported_session_id
                        .as_ref()
                        .map(|id| id.0.as_ref()),
                    Some("foreign-correlation-barrier")
                );
                assert!(stored.metadata.operation.is_none());
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
}

async fn release_real_prompt_and_keep_the_next_owner(release_before_start: bool) {
    use crate::server::managed::with_managed;
    with_managed(move |scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let forbidden = directory.path().join("foreign-write");
            let mut fixture = ManagedControlFixture::new(scope).await;
            let actual = fixture.client.actual();
            let control = actual.test_control();
            let state = actual.test_connection_state();
            let terminal = state.test_terminal.get().unwrap().clone();
            let in_flight = state.test_in_flight.get().unwrap().clone();
            let shim = state.test_shim.get().unwrap().clone();
            let mut observed = observe_real_relay(&control);
            let relay_gate = if release_before_start {
                let write = shim.lock().await;
                fixture
                    .native
                    .send(serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":"release-before-start-barrier","update":{
                                "sessionUpdate":"agent_message_chunk",
                                "content":{"type":"text","text":"block the actual control reader"}
                            }
                        }
                    }))
                    .await;
                real_relay_observation(&mut observed, TestRelayStage::Prepared, "session/update")
                    .await;
                Some(write)
            } else {
                None
            };
            let old = fixture.start_prompt("real abandoned input").await;
            let (old_scope, old_window) = if release_before_start {
                let completion = control.completion.lock().unwrap();
                match &*completion {
                    PromptCompletion::Pending {
                        prompt_req_id: None,
                        scope,
                        window_id: None,
                        ..
                    } => (scope.clone(), None),
                    _ => panic!("reader must not have bound the abandoned start"),
                }
            } else {
                let (scope, window) = real_pending_scope(&control, &old).await;
                (scope, Some(window))
            };
            {
                let mut completion = control.completion.lock().unwrap();
                let PromptCompletion::Pending { prompt_req_id, .. } = &*completion else {
                    panic!("fixture must have a pending prompt to abandon");
                };
                if prompt_req_id.is_none() {
                    control
                        .abandoned_starts
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
                *completion = PromptCompletion::LocalIdle;
            }
            assert!(matches!(
                *control.completion.lock().unwrap(),
                PromptCompletion::LocalIdle
            ));
            assert_eq!(
                control.abandoned_starts.load(AtomicOrdering::Relaxed),
                usize::from(release_before_start),
            );
            let next = fixture.start_prompt("real next explicit input").await;
            assert_ne!(old["id"], next["id"]);
            // Both requests reached the Native peer before the delayed start is released.
            drop(relay_gate);
            let (next_scope, next_window) = real_pending_scope(&control, &next).await;
            assert_ne!(old_scope.correlation(), next_scope.correlation());
            if let Some(old_window) = old_window {
                assert_ne!(old_window, next_window);
            }
            assert_eq!(control.abandoned_starts.load(AtomicOrdering::Relaxed), 0);
            let turn = terminal.current_turn();
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            fixture.complete(&old, "end_turn").await;
            drained_old_completion(&mut fixture, "released-original-barrier", &forbidden).await;
            assert_eq!(
                real_pending_scope(&control, &next).await,
                (next_scope.clone(), next_window),
            );
            assert_eq!(terminal.current_turn(), turn);
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
            fixture.complete(&next, "end_turn").await;
            own_stop(&fixture, &next).await;
            assert_one_real_stopped(&fixture, before, &next, &next_scope, next_window);
            assert_eq!(terminal.current_turn(), turn);
            assert!(terminal.claimed());
            assert!(!in_flight.load(AtomicOrdering::Acquire));
            let methods = fixture.native.requests();
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| *method == "session/new")
                    .count(),
                1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                2
            );
            assert!(!methods.iter().any(|method| matches!(
                method.as_str(),
                "session/load" | "session/fork" | "session/cancel"
            )));
            fixture.client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn released_local_prompt_lets_the_next_prompt_through_and_ignores_the_late_completion() {
    release_real_prompt_and_keep_the_next_owner(false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn attached_prompt_errors_never_rebase_a_successfully_resumed_session() {
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
                let message = "Unsupported ACP session";
                let directory = scope.tempdir();
                let mut prompts = 0;
                let (config, native) = scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                    let id = request.get("id")?;
                    Some(match request["method"].as_str().unwrap() {
                        "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                        "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"sid-stored"}}),
                        "session/prompt" => {
                            assert_eq!(request["params"]["sessionId"], "sid-stored");
                            prompts += 1;
                            if prompts == 1 {
                                serde_json::json!({"jsonrpc":"2.0","id":id,"error":{
                                    "code":-32603,"message":message,
                                    "data":{"reason":"incoming_transport_closed","privateTokenMarker":"must-not-leak"}
                                }})
                            } else {
                                serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})
                            }
                        }
                        method => panic!("unexpected native operation after genuine retained New: {method}"),
                    })
                });
                let original = scope.spawn(config, "resumed-request-error").await.unwrap();
                original.ready().await;
                let mut client = scope.adopt(original, false).await;
                client.ready().await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    for (text, expected_reason) in [
                        ("continue", "prompt_rejected"),
                        ("explicit next request", "prompt_complete"),
                    ] {
                        client.send_prompt(text, &[]).await.unwrap();
                        let mut diagnostics = 0;
                        loop {
                            let event = client.next_event().await.expect("same real SDK connection remains live");
                            assert!(!serde_json::to_string(&event).unwrap().contains("privateTokenMarker"));
                            match event {
                                Event::SessionContextReset { .. } => panic!("ordinary request prose must not rebase"),
                                Event::AgentStartupError { message, .. } => panic!("{message}"),
                                Event::AcpConnectionUnavailable { .. } => panic!("peer data is not an EOF observation"),
                                Event::PromptRuntimeError { message: error, .. } => {
                                    assert_eq!(expected_reason, "prompt_rejected");
                                    assert_eq!(error, message);
                                    diagnostics += 1;
                                }
                                Event::Stopped {reason,..} => {
                                    assert_eq!(reason, expected_reason);
                                    assert_eq!(diagnostics, usize::from(expected_reason == "prompt_rejected"));
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }).await.expect("same-runtime request recovery completes");
                client.shutdown().await.unwrap();
                let requests = native.requests();
                assert_eq!(requests.iter().filter(|method| *method == "initialize").count(), 1);
                assert_eq!(requests.iter().filter(|method| *method == "session/new").count(), 1);
                assert_eq!(requests.iter().filter(|method| *method == "session/prompt").count(), 2);
                assert!(!requests.iter().any(|method| matches!(method.as_str(), "session/load" | "session/fork")));
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn native_identity_reattach_uses_runner_id_and_drains_adopted_updates() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let directory = scope.tempdir();
            let own_file = directory.path().join("own");
            let foreign_file = directory.path().join("foreign");
            let (config, mut native) = scope.native_peer(directory.path().into(), "codex", "codex", |request| {
                let id = request.get("id")?;
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                    "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"actual"}}),
                    other => panic!("adoption must not issue another native session operation: {other}"),
                })
            });
            let original = scope.spawn(config, "native-resume").await.unwrap();
            original.ready().await;
            let storage = crate::session::Storage::open_unwatched("test").unwrap();
            let before = storage.load().unwrap().into_iter().find(|row| row.id == original.id).unwrap();
            let (fence, release, entered) = scope.gate();
            let (observed, mut control) = mpsc::unbounded_channel();
            scope.configure_sdk(SdkTestOptions { bootstrap_fence: Some(fence), control_output: Some(observed), ..Default::default() });
            let mut client = scope.adopt(original, false).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                entered.await.unwrap();
                loop {
                    match control.recv().await.unwrap() {
                        ControlBody::Initialize { .. } => {}
                        ControlBody::ResumeSession => break,
                        other => panic!("unexpected actual adoption request: {other:?}"),
                    }
                }
                let update = |text: &str| serde_json::json!({
                    "sessionUpdate":"agent_message_chunk",
                    "content":{"type":"text","text":text}
                });
                for index in 0..200 {
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"actual","update":update(&format!("own-{index}"))
                    }})).await;
                }
                native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"stale","update":update("FOREIGN")
                }})).await;
                for params in [
                    serde_json::Value::Null,
                    serde_json::json!(7),
                    serde_json::json!([]),
                    serde_json::json!({"update":update("INVALID")}),
                    serde_json::json!({"notification":{"sessionId":"actual","update":update("INVALID")},"__aoe_control_frame_bytes":0}),
                    serde_json::json!(["actual", update("INVALID"), null, 0]),
                ] {
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":params})).await;
                }
                let deep = (0..124).fold(serde_json::Value::Null, |value, _| serde_json::Value::Array(vec![value]));
                for params in [
                    serde_json::json!(["actual",update("own-200"),{"deep":deep}]),
                    serde_json::json!({"sessionId":"actual","update":update("own-201"),"__aoe_control_frame_bytes":{"untrusted":true}}),
                    serde_json::json!({"sessionId":"actual","update":update("own-202"),"__aoe_control_frame_bytes":u64::MAX}),
                    serde_json::json!(["actual", update("own-203")]),
                ] {
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":params})).await;
                }
                native.send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"fs/write_text_file","params":{
                    "sessionId":"stale","path":foreign_file,"content":"owned"
                }})).await;
                let denied = native.reply().await;
                assert_eq!(denied["id"], 2);
                assert_eq!(denied["error"]["code"], -32602);
                assert!(release.release());
                client.ready().await;
                native.send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{
                    "sessionId":"actual","path":own_file,"content":"owned"
                }})).await;
                let accepted = native.reply().await;
                assert_eq!(accepted["id"], 1);
                assert!(accepted.get("error").is_none(), "{accepted}");
                let mut chunks = Vec::new();
                let mut resets = 0;
                let mut assigned = false;
                while chunks.len() < 205 || !assigned {
                    match client.next_event().await.unwrap() {
                        Event::AgentMessageChunk { text, .. } => chunks.push(text),
                        Event::SessionContextReset { .. } => resets += 1,
                        Event::AcpSessionAssigned { .. } => assigned = true,
                        Event::AgentStartupError { message, .. } => panic!("{message}"),
                        Event::AcpConnectionUnavailable { .. } => panic!("actual native owner remains live"),
                        _ => {}
                    }
                }
                assert_eq!(resets, 0, "certified adoption cannot replace a different durable selection");
                assert_eq!(chunks.remove(200), "FOREIGN");
                assert_eq!(chunks, (0..204).map(|index| format!("own-{index}")).collect::<Vec<_>>());
                let events = client.app_state().acp_event_store.replay_from(&client.id, 0).unwrap();
                let foreign = events.iter().find(|event| matches!(&*event.event,
                    Event::AgentMessageChunk { text, .. } if text == "FOREIGN"
                )).expect("foreign neutral output remains visible as history");
                assert_eq!(foreign.metadata.scope, crate::acp::event_sender::EventScope::HistoryOnly);
                assert_eq!(foreign.metadata.reported_session_id.as_ref().map(|id| id.0.as_ref()), Some("stale"));
                assert!(foreign.metadata.operation.is_none());
                assert_eq!(std::fs::read_to_string(&own_file).unwrap(), "owned");
                assert!(!foreign_file.exists());
                let after = storage.load().unwrap().into_iter().find(|row| row.id == client.id).unwrap();
                assert_eq!(after.acp_session_id, before.acp_session_id);
                assert_eq!(after.resume_binding, before.resume_binding);
                assert_eq!(after.acp_establishment, before.acp_establishment);
                client.shutdown().await.unwrap();
            }).await.expect("actual adopted callbacks and complete identity backlog finish");
        })).await;
}
#[tokio::test]
#[serial_test::serial]
async fn reattach_admits_wire_sized_replay_only_after_bootstrap_commit() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let directory = scope.tempdir();
            let own_file = directory.path().join("own");
            let (config, mut native) = scope.native_peer(directory.path().into(), "codex", "codex", |request| {
                let id = request.get("id")?;
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                    "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"s"}}),
                    other => panic!("no native RPC on read-only adoption: {other}"),
                })
            });
            let original = scope.spawn(config, "byte-backlog").await.unwrap();
            original.ready().await;
            let (fence, release, entered) = scope.gate();
            let (native_seen, received_native) = oneshot::channel();
            scope.configure_sdk(SdkTestOptions {
                bootstrap_fence: Some(fence), native_session_seen: Some(native_seen),
                ..Default::default()
            });
            let mut client = scope.adopt(original, false).await;
            tokio::time::timeout(Duration::from_secs(120), async {
                entered.await.unwrap();
                received_native.await.unwrap();
                let ingress = Arc::clone(&client.actual().test_control().ingress);
                let state = client.actual().test_connection_state();
                for (index, id) in ["a", "b", "c"].into_iter().enumerate() {
                    // Typed f64 expansion exceeds the budget, but genuine wire
                    // provenance and all three native updates still fit.
                    let body = ControlBody::Notify { method: "session/update".into(), params: serde_json::json!({
                        "sessionId":"s",
                        "update":{"sessionUpdate":"tool_call","toolCallId":id,"title":"t",
                            "content":vec![serde_json::json!({"type":"content","content":{
                                "type":"text","text":"x","annotations":{"priority":1}}});20_000]},
                        "_meta":{"pad":""}
                    }), replay: None, evidence: crate::acp::control_protocol::NativeNotifyEvidence::default() };
                    let frame = control_protocol::encode_frame(&body).unwrap();
                    let padding = (control_protocol::MAX_CONTROL_QUEUE_BYTES - 65_536) / 3 - frame.len();
                    drop(frame);
                    let ControlBody::Notify { mut params, .. } = body else { unreachable!() };
                    params["_meta"]["pad"] = serde_json::Value::String("x".repeat(padding));
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":params})).await;
                    loop {
                        let pending = ingress.test_pending_footprint(false);
                        let loss = state.loss();
                        assert!(loss.is_none(), "native byte admission {index}: loss={loss:?}; pending={pending:?}");
                        let (failed, updates, wire_bytes, _) = pending.expect("actual bootstrap still owns pending replay");
                        assert!(!failed, "native byte admission {index}: updates={updates}, wire_bytes={wire_bytes}");
                        if updates == index + 1 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }
                native.send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{
                    "sessionId":"unknown","path":own_file
                }})).await;
                let denied = native.reply().await;
                assert_eq!(denied["id"], 1);
                assert_eq!(denied["error"]["code"], -32602, "{denied}");
                let (failed, updates, wire_bytes, typed_bytes) = ingress
                    .test_pending_footprint(true).expect("bootstrap remains fenced");
                assert!(!failed, "native ingress failed before bootstrap release");
                assert_eq!(updates, 3);
                assert!(wire_bytes <= control_protocol::MAX_CONTROL_QUEUE_BYTES);
                assert!(typed_bytes > control_protocol::MAX_CONTROL_QUEUE_BYTES);
                while let Ok(event) = client.try_recv() {
                    assert!(!matches!(event, Event::AcpSessionAssigned { .. } | Event::ToolCallStarted { .. }),
                        "publication crossed the actual SDK bootstrap fence: {event:?}");
                }
                assert!(release.release());
                client.ready().await;
                native.send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"fs/write_text_file","params":{
                    "sessionId":"s","path":own_file,"content":"owned"
                }})).await;
                let accepted = native.reply().await;
                assert_eq!(accepted["result"], serde_json::json!({}), "{accepted}");
                let mut calls = Vec::new();
                while calls.len() < 3 {
                    match client.next_event().await.unwrap() {
                        Event::ToolCallStarted { tool_call } => calls.push(tool_call.id),
                        Event::AgentStartupError { message, .. } => panic!("{message}"),
                        Event::AcpConnectionUnavailable { .. } => panic!("producer-admitted byte backlog must remain live"),
                        _ => {}
                    }
                }
                assert_eq!(calls, ["a", "b", "c"]);
                assert_eq!(std::fs::read_to_string(&own_file).unwrap(), "owned");
                client.shutdown().await.unwrap();
            }).await.expect("full real wire-byte backlog survives actual SDK admission");
        })).await;
}

/// Actual SDK Load replay and prompt completion wait for preceding update application.
#[tokio::test]
#[serial_test::serial]
async fn barriers_wait_for_updates_applied_by_the_crate() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::server::managed::with_managed;
    use futures_util::FutureExt as _;
    with_managed(|scope| Box::pin(async move {
            let directory = scope.tempdir();
            let (prime_config, _) = scope.native_peer(directory.path().into(), "codex", "codex", |request| {
                let id = request.get("id")?;
                Some(match request["method"].as_str().unwrap() {
                    "initialize" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                    "session/new" => serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"s"}}),
                    other => panic!("unexpected original native operation: {other}"),
                })
            });
            let original = scope.spawn(prime_config, "replay-prime").await.unwrap();
            original.ready().await;
            let (load_id, load_requested) = oneshot::channel();
            let (prompt_id, mut prompt_requested) = mpsc::unbounded_channel();
            let mut load_id = Some(load_id);
            let (config, native) = scope.native_peer(directory.path().into(), "codex", "codex", move |request| {
                let id = request.get("id")?;
                match request["method"].as_str().unwrap() {
                    "initialize" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{
                        "protocolVersion":1,"agentCapabilities":{"loadSession":true}
                    }})),
                    "session/load" => {
                        assert_eq!(request["params"]["sessionId"], "s");
                        load_id.take().unwrap().send(id.clone()).unwrap();
                        None
                    }
                    "session/prompt" => {
                        assert_eq!(request["params"]["sessionId"], "s");
                        prompt_id.send(id.clone()).unwrap();
                        None
                    }
                    other => panic!("no implicit New or retry in a real retained Load: {other}"),
                }
            });
            let (update_gate, release_update, entered_update) = scope.gate();
            scope.configure_sdk(SdkTestOptions { update: Some(update_gate), ..Default::default() });
            let mut client = scope.retained_after(original, config, "replayed").await;
            tokio::time::timeout(Duration::from_secs(15), async {
                let id = load_requested.await.unwrap();
                native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"s","update":{
                        "sessionUpdate":"subagent_update","sessionId":"replayed-child",
                        "state":{"state":"running"}
                    }
                }})).await;
                native.send(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                entered_update.await.unwrap();
                let control = client.actual().test_control();
                let replayed = control.session_replayed();
                tokio::pin!(replayed);
                assert!(replayed.as_mut().now_or_never().is_none(), "Load cannot count as replayed mid-handler");
                let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
                loop {
                    match tokio::time::timeout_at(deadline, client.next_event()).await {
                        Err(_) => break,
                        Ok(None) => panic!("retained Load closed while its update handler was held"),
                        Ok(Some(event)) => assert!(!matches!(event, Event::AcpSessionAssigned { .. }),
                            "assignment crossed the actual held SDK update handler"),
                    }
                }
                assert!(release_update.release());
                assert!(replayed.await);
                client.ready().await;
                let mut published_child = false;
                loop {
                    match client.next_event().await.expect("actual parent publishes the replay") {
                        Event::AcpSessionAssigned { .. } => break,
                        Event::SubagentUpdated { subagent, .. }
                            if subagent.session_id == "replayed-child" =>
                        {
                            assert!(!published_child);
                            assert!(!subagent.state.is_active());
                            assert!(!subagent.cancel_capable);
                            assert_eq!(subagent.stop_reason.as_deref(), Some("cancelled"));
                            published_child = true;
                        }
                        Event::AgentStartupError { message, .. } => panic!("{message}"),
                        Event::AcpConnectionUnavailable { .. } => panic!("retained Load remains live"),
                        _ => {}
                    }
                }
                assert!(published_child, "the replayed child publishes before assignment");
                for limited in [false, true] {
                    let (update_gate, release_update, entered_update) = scope.gate();
                    client.actual().gate_next_update(update_gate);
                    client.send_prompt("apply usage before settling", &[]).await.unwrap();
                    let id = prompt_requested.recv().await.unwrap();
                    for (session, used, resets_at) in [("s", 100, 4_102_444_800_i64), ("foreign", 999, 4_102_444_900_i64)] {
                        native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":session,"update":{
                                "sessionUpdate":"usage_update","used":used,"size":200,
                                "_meta":{"_claude/rateLimit":{
                                    "status":"rejected","rateLimitType":"five_hour","resetsAt":resets_at
                                }}
                            }
                        }})).await;
                    }
                    let outcome = if limited {
                        serde_json::json!({"jsonrpc":"2.0","id":id,"error":{
                            "code":-32000,"message":"actual native quota refusal","data":{"errorKind":"rate_limit"}
                        }})
                    } else {
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})
                    };
                    native.send(outcome).await;
                    entered_update.await.unwrap();
                    while control.settled.lock().unwrap().is_none() {
                        while let Ok(event) = client.try_recv() {
                            assert!(!matches!(event, Event::Stopped { .. } | Event::RateLimit { .. }),
                                "prompt settled before its actual SDK update handler: {event:?}");
                        }
                        tokio::task::yield_now().await;
                    }
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
                    loop {
                        match tokio::time::timeout_at(deadline, client.next_event()).await {
                            Err(_) => break,
                            Ok(None) => panic!("original native request remains live until update application"),
                            Ok(Some(event)) => assert!(!matches!(event, Event::Stopped { .. } | Event::RateLimit { .. }),
                                "native outcome crossed the held SDK update handler: {event:?}"),
                        }
                    }
                    assert!(release_update.release());
                    let mut events = Vec::new();
                    loop {
                        let event = client.next_event().await.unwrap();
                        let stopped = matches!(event, Event::Stopped { .. });
                        events.push(event);
                        if stopped { break; }
                    }
                    let usage = events.iter().position(|event| matches!(event,
                        Event::UsageUpdated { usage } if usage.used == 100)).unwrap();
                    let stopped = events.iter().position(|event| matches!(event, Event::Stopped { .. })).unwrap();
                    assert!(usage < stopped);
                    let quotas: Vec<_> = events.iter().enumerate().filter(|(_, event)| matches!(event, Event::RateLimit { .. })).collect();
                    assert_eq!(quotas.len(), usize::from(limited), "usage metadata cannot invent a Native quota outcome");
                    if limited {
                        assert!(usage < quotas[0].0 && quotas[0].0 < stopped);
                        assert!(matches!(quotas[0].1, Event::RateLimit { info }
                            if info.resets_at.is_some_and(|at| at.as_unix_secs() == 4_102_444_800)));
                    }
                    let expected = if limited { "rate_limited" } else { "prompt_complete" };
                    assert!(matches!(&events[stopped], Event::Stopped {reason,..} if reason == expected));
                }
                assert_eq!(native.requests().iter().filter(|method| *method == "session/load").count(), 1);
                assert_eq!(native.requests().iter().filter(|method| *method == "session/prompt").count(), 2);
                assert!(!native.requests().iter().any(|method| method == "session/new"));
                client.shutdown().await.unwrap();
            }).await.expect("actual SDK replay and prompt barriers settle in order");
        })).await;
}

/// A resume keeps what the agent says after its replay, even with no prompt yet, and none
/// of the replay (#8560).
#[tokio::test]
#[serial_test::serial]
async fn a_resume_stores_the_agents_own_turn_and_none_of_the_replay() {
    use crate::server::managed::{with_managed, ManagedScope};
    use serde_json::json;
    let update = |update| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}});
    let says = move |text: &str| {
        update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}))
    };
    let usage =
        move |used: u64| update(json!({"sessionUpdate":"usage_update","used":used,"size":1000}));
    for (agent, stored) in [
        ("codex", vec!["after the load", "after the prompt"]),
        // It can replay after its reply, so nothing before the first prompt is trusted.
        ("gemini", vec!["after the prompt"]),
    ] {
        with_managed(|scope| Box::pin(async move {
            let directory = scope.tempdir();
            let (load_id, mut load_requested) = mpsc::unbounded_channel();
            let peer = |scope: &mut ManagedScope| {
                let load_id = load_id.clone();
                scope.native_peer(directory.path().into(), agent, agent, move |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                        "session/load" => {
                            load_id.send(id.clone()).unwrap();
                            return None;
                        }
                        "session/prompt" => json!({"stopReason":"end_turn"}),
                        _ => json!({"sessionId":"s"}),
                    };
                    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
                })
            };
            let (config, _) = peer(scope);
            let original = scope.spawn(config, "resume-prime").await.unwrap();
            original.ready().await;
            let (config, native) = peer(scope);
            let mut client = scope.retained_after(original, config, "resumed").await;
            tokio::time::timeout(Duration::from_secs(15), async {
                let id = load_requested.recv().await.unwrap();
                native.send(says("replayed")).await;
                native.send(json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                let mut said = Vec::new();
                for (used, text) in [(1, "after the load"), (2, "after the prompt")] {
                    if used == 2 {
                        client.ready().await;
                        client.send_prompt("go on", &[]).await.unwrap();
                        while !matches!(client.next_event().await.unwrap(), Event::Stopped { .. }) {}
                    }
                    native.send(says(text)).await;
                    native.send(usage(used)).await;
                    loop {
                        match client.next_event().await.unwrap() {
                            Event::AgentMessageChunk { text, .. } => said.push(text),
                            Event::UsageUpdated { usage } if usage.used == used => break,
                            _ => {}
                        }
                    }
                }
                assert_eq!(said, stored, "{agent}");
                client.shutdown().await.unwrap();
            }).await.expect("the resumed session reports each usage update");
        })).await;
    }
}

async fn send_adopted_backlog(
    native: &crate::server::managed::NativePeer,
    prompt_id: &serde_json::Value,
) {
    for index in 0..12 {
        native
            .send(
                serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"sid-adopted","update":{
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":format!("prior output {index}\n")}
                    }
                }}),
            )
            .await;
    }
    native
        .send(serde_json::json!({"jsonrpc":"2.0","id":prompt_id,"error":{
            "code":-32603,"message":"adopted request failed",
            "data":{"privateTokenMarker":"must-not-leak"}
        }}))
        .await;
}

#[tokio::test]
#[serial_test::serial]
async fn fresh_initialize_refusal_never_assigns_or_applies() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            // A genuine retained owner cannot change its cached successful
            // initialize into failure. Keep Fresh refusal separate from adoption.
            let directory = scope.tempdir();
            let (config, native) =
                scope.native_peer(directory.path().into(), "gemini", "gemini", |request| {
                    let id = request.get("id")?;
                    assert_eq!(request["method"], "initialize");
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32603,"message":"initialize failed",
                        "data":{"privateTokenMarker":"must-not-leak"}
                    }}))
                });
            let (id, mut observed) = scope.create_observed(config, "initialize-refused").await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let frame = observed
                        .recv()
                        .await
                        .expect("pre-factory observer must not lag");
                    if frame.session_id != id {
                        continue;
                    }
                    assert!(!serde_json::to_string(&frame.event)
                        .unwrap()
                        .contains("privateTokenMarker"));
                    assert!(!matches!(&*frame.event, Event::AcpSessionAssigned { .. }));
                    if matches!(&*frame.event, Event::AgentStartupError { .. }) {
                        break;
                    }
                }
            })
            .await
            .expect("real native initialize refusal reaches its actual creator");
            assert_eq!(
                native
                    .requests()
                    .iter()
                    .filter(|method| *method == "initialize")
                    .count(),
                1
            );
            assert!(!native
                .requests()
                .iter()
                .any(|method| method == "session/new"));
            let rows = crate::session::Storage::open_unwatched("test")
                .unwrap()
                .load()
                .unwrap();
            assert!(rows.iter().filter(|row| row.id == id).all(|row| !matches!(
                row.acp_establishment,
                Some(crate::acp::establishment::AcpEstablishment::Applied { .. })
            )));
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn adopted_original_failure_keeps_one_terminal_across_commit_and_eof() {
    use crate::acp::acp_client::SdkTestOptions;
    use crate::process::runner::test_support::managed_runner::child_if_requested;
    use crate::server::managed::with_managed;
    use futures_util::FutureExt as _;
    const TEST_NAME: &str = "server::control_server_tests::adopted_original_failure_keeps_one_terminal_across_commit_and_eof";
    if child_if_requested(TEST_NAME).await {
        return;
    }
    with_managed(|scope| Box::pin(async move {
            for (case_index, (cached_before_initialize, close_control, established_first)) in [
                (true, false, false),
                (false, false, false),
                (false, false, true),
                (true, true, false),
                (false, true, false),
                (false, true, true),
            ].into_iter().enumerate() {
                let directory = scope.tempdir();
                let inspection = scope.inspect_next_runner(TEST_NAME);
                let (first_prompt, prompt_started) = oneshot::channel();
                let mut first_prompt = Some(first_prompt);
                let (config, mut native) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                    let id = request.get("id")?;
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{}}})),
                        "session/new" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"sid-adopted"}})),
                        "session/prompt" => {
                            assert_eq!(request["params"]["sessionId"], "sid-adopted");
                            if let Some(started) = first_prompt.take() {
                                started.send(id.clone()).unwrap();
                                None
                            } else {
                                Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}))
                            }
                        }
                        other => panic!("no implicit native establishment during adoption: {other}"),
                    }
                });
                let original = scope.spawn(config, "adopted-barrier").await.unwrap();
                original.ready().await;
                original.send_prompt("genuine in-flight original", &[]).await.unwrap();
                let prompt_id = tokio::time::timeout(Duration::from_secs(10), prompt_started).await.unwrap().unwrap();
                let (fence, release, entered) = scope.gate();
                let (native_seen, received_native) = oneshot::channel();
                scope.configure_sdk(SdkTestOptions {
                    bootstrap_fence: (!established_first).then_some(fence),
                    native_session_seen: Some(native_seen),
                    ..Default::default()
                });
                let mut client = scope.adopt_with(original, true, || async {
                    if cached_before_initialize {
                        tokio::time::timeout(Duration::from_secs(10), async {
                            // Detach joins the SDK, but the real runner still
                            // has to observe that socket's EOF. No original
                            // writer may consume this before-init backlog.
                            loop {
                                let snapshot = inspection.query("snapshot").await;
                                if snapshot["attached"] == false {
                                    assert_eq!(snapshot["queued_frames"], 0, "the original SDK left no earlier queue frames");
                                    assert_eq!(snapshot["retained_bytes"], 0, "the original prompt has not completed yet");
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            send_adopted_backlog(&native, &prompt_id).await;
                            loop {
                                let snapshot = inspection.query("snapshot").await;
                                let completions = snapshot["queued_prompt_completions"].as_array().unwrap();
                                if let Some(completion) = completions.iter().find(|entry| entry[0] == prompt_id) {
                                    assert_eq!(snapshot["attached"], false, "no second SDK has initialized");
                                    assert_eq!(completion[1], 12, "native chunks precede their cached outcome");
                                    assert_eq!(completion[2], 12, "all twelve native notifications are cached");
                                    assert_eq!(completion[3], true, "the cached original result is the native error");
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }).await.expect("the genuine native outcome is cached before the new SDK initializes");
                    }
                }).await;
                let actual = client.actual();
                let control = actual.test_control();
                let state = actual.test_connection_state();
                let terminal = state.test_terminal.get().unwrap().clone();
                let in_flight = state.test_in_flight.get().unwrap().clone();
                let task = actual.observe_sdk_task();
                let adopted_turn = terminal.current_turn();
                let retain = |events: &mut Vec<Event>, event: Event| {
                    if matches!(&event, Event::AcpSessionAssigned { connection_ready: true, .. }) {
                        assert!(actual.establishment_projection().and_then(|projection| projection.applied()).is_some(),
                            "a ready assignment requires the actual Applied projection");
                    }
                    events.push(event);
                };
                let mut events = Vec::new();
                const PHASES: &[&str] = &[
                    "bootstrap_gate",
                    "native_seen",
                    "ready_before_pressure",
                    "assignment_before_pressure",
                    "drain_receive_pause",
                    "backlog_written",
                    "ordered_reverse_denial",
                    "control_close_requested",
                    "control_rx_closed",
                    "gate_released",
                    "failed_stopped",
                    "fatal_observed",
                    "foreground_finished",
                    "eof_cancel_refusal",
                    "eof_prompt_refusal",
                    "prepare_original_retirement",
                    "sdk_task_joined",
                    "retired",
                    "forged_call_written",
                    "forged_call_rejected",
                    "plan_written",
                    "plan_observed",
                    "ready_before_next_prompt",
                    "next_prompt_sent",
                    "next_prompt_stopped",
                ];
                let phase = std::sync::atomic::AtomicUsize::new(0);
                let completed = tokio::time::timeout(Duration::from_secs(10), async {
                    if !established_first { entered.await.unwrap(); }
                    phase.store(1, AtomicOrdering::Relaxed);
                    received_native.await.unwrap();
                    if established_first {
                        phase.store(2, AtomicOrdering::Relaxed);
                        client.ready().await;
                        phase.store(3, AtomicOrdering::Relaxed);
                        loop {
                            let event = client.next_event().await.unwrap();
                            let assigned = matches!(event, Event::AcpSessionAssigned { .. });
                            retain(&mut events, event);
                            if assigned { break; }
                        }
                    }
                    // Fill the real SDK lane while its sole drain is paused.
                    phase.store(4, AtomicOrdering::Relaxed);
                    let pause = client.pause_drain().await;
                    let sender = actual.test_event_queue().upgrade().unwrap();
                    while let Some(result) = sender.historical().send(
                        Event::AuthStatusUpdated { status: None },
                    ).now_or_never() {
                        result.expect("actual SDK event lane remains open");
                    }
                    assert_eq!(sender.capacity(), 0, "public queue is full before adopted publication");
                    phase.store(5, AtomicOrdering::Relaxed);
                    if !cached_before_initialize { send_adopted_backlog(&native, &prompt_id).await; }
                    phase.store(6, AtomicOrdering::Relaxed);
                    let barrier_id = 10_000_i64 + case_index as i64;
                    let barrier_path = directory.path().join("denied-ordering-barrier");
                    assert!(!barrier_path.exists());
                    native.send(serde_json::json!({
                        "jsonrpc": "2.0", "id": barrier_id,
                        "method": "fs/write_text_file",
                        "params": {
                            "sessionId": "not-the-selected-session",
                            "path": barrier_path,
                            "content": "must not be written"
                        }
                    })).await;
                    let denied = native.reply().await;
                    assert_eq!(denied["id"], barrier_id);
                    assert_eq!(denied["error"]["code"], -32602);
                    assert!(!barrier_path.exists());
                    assert_eq!(sender.capacity(), 0);
                    assert!(!terminal.claimed(), "receipt is not publication under backpressure");
                    assert_eq!(terminal.current_turn(), adopted_turn);
                    assert!(in_flight.load(AtomicOrdering::Acquire));
                    let operation_scope = match &*control.completion.lock().unwrap() {
                        PromptCompletion::Adopted(Some(head)) => head.scope.clone(),
                        _ => panic!("unpublished completion must retain its actual adopted head"),
                    };
                    while let Ok(event) = client.try_recv() {
                        assert!(!matches!(&event,
                            Event::PromptRuntimeError { .. }
                                | Event::Stopped { .. }
                                | Event::AcpConnectionUnavailable { .. }
                                | Event::AgentStartupError { .. }),
                            "completion crossed the actual publication boundary: {event:?}");
                        retain(&mut events, event);
                    }
                    if close_control {
                        phase.store(7, AtomicOrdering::Relaxed);
                        inspection.query("close-control").await;
                        phase.store(8, AtomicOrdering::Relaxed);
                        loop {
                            let ended = control.handshake_rx.lock().await.is_closed();
                            if ended { break; }
                            tokio::task::yield_now().await;
                        }
                    }
                    phase.store(9, AtomicOrdering::Relaxed);
                    if !established_first { assert!(release.release()); }
                    drop(pause);
                    drop(sender);
                    phase.store(10, AtomicOrdering::Relaxed);
                    loop {
                        let event = client.next_event().await.unwrap();
                        let stopped = matches!(event, Event::Stopped { .. });
                        retain(&mut events, event);
                        if stopped { break; }
                    }
                    let diagnostic = events.iter().position(|event| matches!(event, Event::PromptRuntimeError { .. })).unwrap();
                    assert_eq!(events[..diagnostic].iter().filter(|event| matches!(event, Event::AgentMessageChunk { .. })).count(), 12);
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped { .. })).count(), 1);
                    assert!(matches!(events.last(), Some(Event::Stopped {reason,..}) if reason == "prompt_failed"));
                    assert_eq!(terminal.current_turn(), adopted_turn, "buffered output cannot invent a main-turn epoch");
                    assert!(!in_flight.load(AtomicOrdering::Acquire));
                    assert!(!serde_json::to_string(&events).unwrap().contains("privateTokenMarker"));
                    if close_control {
                        phase.store(11, AtomicOrdering::Relaxed);
                        loop {
                            let event = client.next_event().await.unwrap();
                            let fatal = matches!(event, Event::AcpConnectionUnavailable { .. });
                            retain(&mut events, event);
                            if fatal { break; }
                        }
                        phase.store(12, AtomicOrdering::Relaxed);
                        let state = actual.test_connection_state();
                        while !state.test_driver_finished() {
                            tokio::task::yield_now().await;
                        }
                        let expected = actual.connection_unavailable().expect("actual sticky Control EOF");
                        assert!(matches!(expected, crate::acp::state::AcpConnectionUnavailability {
                            source: crate::acp::state::AcpConnectionSource::Control,
                            cause: crate::acp::state::AcpConnectionCause::IncomingEnded, ..
                        }));
                        assert!(!control.peer_process.exited().unwrap());
                        assert_eq!(actual.connected_runner(), Some(control.peer_identity()), "SDK EOF preserves the captured Native owner");
                        phase.store(13, AtomicOrdering::Relaxed);
                        // The wire request count below verifies that cancel did not reach Native.
                        _ = control.cancel(operation_scope.clone()).await;
                        let request: agent_client_protocol::v1::schema::PromptRequest =
                            serde_json::from_value(serde_json::json!({
                                "sessionId":"sid-adopted",
                                "prompt":[{"type":"text","text":"must be refused after observed EOF"}]
                            })).unwrap();
                        phase.store(14, AtomicOrdering::Relaxed);
                        let error = match control.prompt(serde_json::to_value(request).unwrap(), operation_scope, None).await {
                            Err(error) => error,
                            Ok(_) => panic!("known Control EOF admitted a native prompt"),
                        };
                        assert!(matches!(&error, AcpError::ConnectionUnavailable(observation) if *observation == expected),
                            "unexpected EOF admission error: {error:?}");
                        let requests = native.requests();
                        for (method, count) in [("session/new", 1), ("session/prompt", 1),
                            ("session/load", 0), ("session/fork", 0), ("session/cancel", 0)] {
                            assert_eq!(requests.iter().filter(|request| request.as_str() == method).count(), count, "{method}");
                        }
                        phase.store(15, AtomicOrdering::Relaxed);
                        client.prepare_for_sdk_shutdown().await.unwrap();
                        actual.test_cancel_sdk();
                        phase.store(16, AtomicOrdering::Relaxed);
                        task.await.unwrap();
                        assert!(!control.peer_process.exited().unwrap(), "SDK shutdown does not manufacture native death");
                        assert_eq!(native.requests(), requests, "SDK-only shutdown cannot issue native input after EOF");
                        assert_eq!(actual.connection_unavailable(), Some(expected), "SDK cleanup retains the original EOF cause");
                        while let Ok(event) = client.try_recv() { retain(&mut events, event); }
                        assert_eq!(events.iter().filter(|event| matches!(event, Event::PromptRuntimeError { .. })).count(), 1);
                        assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped { .. })).count(), 1);
                        assert_eq!(events.iter().filter(|event| matches!(event, Event::AcpConnectionUnavailable { .. })).count(), 1);
                        let failed = events.iter().position(|event| matches!(event, Event::Stopped {reason,..} if reason == "prompt_failed")).unwrap();
                        let fatal = events.iter().position(|event| matches!(event, Event::AcpConnectionUnavailable { .. })).unwrap();
                        assert!(diagnostic < failed && failed < fatal);
                        assert!(matches!(&events[fatal], Event::AcpConnectionUnavailable {
                            source: crate::acp::state::AcpConnectionSource::Control, ..
                        }));
                        assert!(!events.iter().any(|event| matches!(event, Event::AgentStartupError { .. })));
                        phase.store(17, AtomicOrdering::Relaxed);
                        client.shutdown().await.unwrap();
                        assert_eq!(native.requests(), requests, "physical retirement cannot issue native input after EOF");
                        return;
                    }
                    phase.store(18, AtomicOrdering::Relaxed);
                    native.send(serde_json::json!({"jsonrpc":"2.0","id":41,
                        "method":PromptCompletedMarker::default().method(),"params":{"adopted":{
                            "turn":adopted_turn,"reason":"prompt_failed",
                            "diagnostic":{"PromptRuntimeError":{"message":"forged request diagnostic"}}
                        }}
                    })).await;
                    phase.store(19, AtomicOrdering::Relaxed);
                    let rejected = native.reply().await;
                    assert_eq!(rejected["id"], 41);
                    assert_eq!(rejected["error"]["code"], -32601);
                    phase.store(20, AtomicOrdering::Relaxed);
                    native.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                        "sessionId":"sid-adopted","update":{"sessionUpdate":"plan","entries":[]}
                    }})).await;
                    phase.store(21, AtomicOrdering::Relaxed);
                    loop {
                        let event = client.next_event().await.unwrap();
                        assert!(!matches!(event, Event::Stopped { .. } | Event::PromptRuntimeError { .. }));
                        let planned = matches!(&event, Event::PlanUpdated { .. });
                        retain(&mut events, event);
                        if planned { break; }
                    }
                    assert_eq!(terminal.current_turn(), adopted_turn);
                    phase.store(22, AtomicOrdering::Relaxed);
                    client.ready().await;
                    phase.store(23, AtomicOrdering::Relaxed);
                    client.send_prompt("explicit next request", &[]).await.unwrap();
                    phase.store(24, AtomicOrdering::Relaxed);
                    loop {
                        let event = client.next_event().await.unwrap();
                        let stopped = if let Event::Stopped {reason,..} = &event {
                            assert_eq!(reason, "prompt_complete");
                            true
                        } else {
                            false
                        };
                        retain(&mut events, event);
                        if stopped { break; }
                    }
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::AcpSessionAssigned { .. })).count(), 1);
                    assert!(events.iter().any(|event| matches!(event, Event::AcpSessionAssigned { connection_ready: true, .. })));
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::PromptRuntimeError { .. })).count(), 1);
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped {reason,..} if reason == "prompt_failed")).count(), 1);
                    assert_eq!(events.iter().filter(|event| matches!(event, Event::Stopped {reason,..} if reason == "prompt_complete")).count(), 1);
                    assert!(!serde_json::to_string(&events).unwrap().contains("privateTokenMarker"));
                    let requests = native.requests();
                    for (method, count) in [("session/new", 1), ("session/prompt", 2),
                        ("session/load", 0), ("session/fork", 0), ("session/cancel", 0)] {
                        assert_eq!(requests.iter().filter(|request| request.as_str() == method).count(), count, "{method}");
                    }
                    phase.store(17, AtomicOrdering::Relaxed);
                    client.shutdown().await.unwrap();
                }).await;
                if completed.is_err() {
                    let phase_index = phase.load(AtomicOrdering::Relaxed);
                    panic!("adoption timeout case={case_index} tuple=({cached_before_initialize},{close_control},{established_first}) phase_index={phase_index} phase={} original_prompt_numeric_id={:?} native_methods={:?}",
                        PHASES[phase_index], prompt_id.as_i64(), native.timeout_methods());
                }
            }
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn native_notifications_cannot_mint_daemon_completion_payloads() {
    use crate::server::managed::with_managed;
    with_managed(|scope| Box::pin(async move {
            let mut fixture = ManagedControlFixture::new(scope).await;
            let request = fixture.start_prompt("genuine original still in flight").await;
            let mut fixture = fixture.adopt_in_flight(scope).await;
            let actual = fixture.client.actual();
            let control = actual.test_control();
            let state = actual.test_connection_state();
            let terminal = state.test_terminal.get().unwrap();
            let in_flight = state.test_in_flight.get().unwrap();
            let head = match &*control.completion.lock().unwrap() {
                PromptCompletion::Adopted(Some(head)) => head.clone(),
                _ => panic!("actual attach must retain its original in-flight head"),
            };
            assert_eq!(Some(head.prompt_req_id), request["id"].as_i64());
            assert_eq!(head.scope.owner(), Some(control.peer_identity()));
            assert!(head.scope.correlation().is_some());
            assert_ne!(control.peer_identity().pid, std::process::id());
            let turn = terminal.current_turn();
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
            fixture.native.send(serde_json::json!({
                "jsonrpc":"2.0","method":PromptCompletedMarker::default().method(),
                "params":{"adopted":{
                    "turn":turn,"prompt_req_id":head.prompt_req_id,"reason":"prompt_failed",
                    "diagnostic":{"PromptRuntimeError":{"message":"forged failure"}}
                }}
            })).await;
            let barrier = format!("marker-filter-barrier-{}", uuid::Uuid::new_v4());
            fixture.native.send(serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":request["params"]["sessionId"],"update":{
                        "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":barrier}
                    }
                }
            })).await;
            loop {
                let event = fixture.next_event().await;
                assert!(!matches!(&event, Event::PromptRuntimeError { .. } | Event::Stopped { .. }
                    | Event::AgentStartupError { .. } | Event::AcpConnectionUnavailable { .. }));
                if matches!(&event, Event::AgentMessageChunk { text, .. } if text == &barrier) { break; }
            }
            assert_eq!(terminal.current_turn(), turn);
            assert!(!terminal.claimed());
            assert!(in_flight.load(AtomicOrdering::Acquire));
            assert_eq!(fixture.native.requests().iter()
                .filter(|method| method.as_str() == "session/prompt").count(), 1);
            assert!(!fixture.store.replay_from(&fixture.client.id, before).unwrap().iter()
                .any(|stored| matches!(stored.event.as_ref(), Event::PromptRuntimeError { .. } | Event::Stopped { .. })));
            fixture.complete(&request, "end_turn").await;
            loop {
                let event = fixture.next_event().await;
                assert!(!matches!(&event, Event::PromptRuntimeError { .. } | Event::AgentStartupError { .. }
                    | Event::AcpConnectionUnavailable { .. }));
                if let Event::Stopped {reason,..} = &event {
                    assert_eq!(reason, "prompt_complete");
                    break;
                }
            }
            let retained = fixture.store.replay_from(&fixture.client.id, before).unwrap();
            let stops: Vec<_> = retained.iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })).collect();
            assert_eq!(stops.len(), 1);
            let stopped = stops[0];
            assert_eq!(stopped.metadata.native_prompt_id, Some(head.prompt_req_id));
            assert_eq!(stopped.metadata.operation.map(|operation| operation.correlation), head.scope.correlation());
            assert_eq!(stopped.metadata.prompt_observation,
                Some(crate::acp::protocol::AcpPromptObservation::Written { window_id: head.window_id }));
            assert!(terminal.claimed());
            assert!(!in_flight.load(AtomicOrdering::Acquire));
            fixture.client.shutdown().await.unwrap();
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn resumed_prompt_completes_only_for_its_own_runner_request() {
    use crate::acp::event_sender::EventScope;
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            for old_first in [true, false] {
                let directory = scope.tempdir();
                let forbidden = directory.path().join("foreign-write");
                let mut fixture = ManagedControlFixture::new(scope).await;
                let old = fixture
                    .start_prompt("actual original before reattachment")
                    .await;
                let mut fixture = fixture.adopt_in_flight(scope).await;
                let actual = fixture.client.actual();
                let control = actual.test_control();
                let state = actual.test_connection_state();
                let terminal = state.test_terminal.get().unwrap().clone();
                let in_flight = state.test_in_flight.get().unwrap().clone();
                let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                let new = fixture.start_prompt("actual new local request").await;
                assert_ne!(old["id"], new["id"]);
                let (new_scope, new_window) = real_pending_scope(&control, &new).await;
                let turn = terminal.current_turn();
                if old_first {
                    fixture.complete(&old, "cancelled").await;
                    drained_old_completion(&mut fixture, "old-first-barrier", &forbidden).await;
                    let still_pending = real_pending_scope(&control, &new).await;
                    assert_eq!(still_pending, (new_scope.clone(), new_window));
                    assert_eq!(terminal.current_turn(), turn);
                    assert!(!terminal.claimed());
                    assert!(in_flight.load(AtomicOrdering::Acquire));
                }
                fixture.complete(&new, "max_tokens").await;
                own_stop(&fixture, &new).await;
                assert_eq!(terminal.current_turn(), turn);
                assert!(terminal.claimed());
                assert!(!in_flight.load(AtomicOrdering::Acquire));
                if !old_first {
                    fixture.complete(&old, "cancelled").await;
                    drained_old_completion(&mut fixture, "new-first-barrier", &forbidden).await;
                    assert_eq!(terminal.current_turn(), turn);
                    assert!(terminal.claimed());
                    assert!(!in_flight.load(AtomicOrdering::Acquire));
                }
                let following = fixture.start_prompt("following real local request").await;
                let (following_scope, following_window) =
                    real_pending_scope(&control, &following).await;
                assert_ne!(following["id"], new["id"]);
                assert_ne!(following_scope.correlation(), new_scope.correlation());
                assert_ne!(following_window, new_window);
                fixture.complete(&following, "end_turn").await;
                own_stop(&fixture, &following).await;
                let stored = fixture
                    .store
                    .replay_from(&fixture.client.id, before)
                    .unwrap();
                let current: Vec<_> = stored
                    .iter()
                    .filter(|stored| {
                        stored.metadata.scope == EventScope::OperationCurrent
                            && matches!(stored.event.as_ref(), Event::Stopped { .. })
                    })
                    .collect();
                assert_eq!(
                    current.len(),
                    2,
                    "only the two actual local requests own current completion"
                );
                for (stored, request, scope, window) in [
                    (current[0], &new, &new_scope, new_window),
                    (current[1], &following, &following_scope, following_window),
                ] {
                    assert_eq!(stored.metadata.native_prompt_id, request["id"].as_i64());
                    assert_eq!(
                        stored
                            .metadata
                            .operation
                            .map(|operation| operation.correlation),
                        scope.correlation()
                    );
                    assert_eq!(
                        stored.metadata.prompt_observation,
                        Some(crate::acp::protocol::AcpPromptObservation::Written {
                            window_id: window
                        })
                    );
                }
                assert!(!stored.iter().any(|stored| stored.metadata.scope
                    == EventScope::OperationCurrent
                    && stored.metadata.native_prompt_id == old["id"].as_i64()
                    && matches!(stored.event.as_ref(), Event::Stopped { .. })));
                let methods = fixture.native.requests();
                assert_eq!(
                    methods
                        .iter()
                        .filter(|method| *method == "session/new")
                        .count(),
                    1
                );
                assert_eq!(
                    methods
                        .iter()
                        .filter(|method| *method == "session/prompt")
                        .count(),
                    3
                );
                assert!(!methods.iter().any(|method| matches!(
                    method.as_str(),
                    "session/load" | "session/fork" | "session/cancel"
                )));
                fixture.client.shutdown().await.unwrap();
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn managed_historical_quota_keeps_only_its_written_window() {
    use crate::acp::event_sender::EventScope;
    use crate::acp::protocol::AcpPromptObservation;
    use crate::server::managed::with_managed;

    with_managed(|scope| Box::pin(async move {
            for report_next in [false, true] {
                let mut fixture = ManagedControlFixture::new(scope).await;
                let original = fixture.start_prompt("original quota before adoption").await;
                let mut fixture = fixture.adopt_in_flight(scope).await;
                let actual = fixture.client.actual();
                let control = actual.test_control();
                let state = actual.test_connection_state();
                let terminal = state.test_terminal.get().unwrap().clone();
                let in_flight = state.test_in_flight.get().unwrap().clone();
                let head = match &*control.completion.lock().unwrap() {
                    PromptCompletion::Adopted(Some(head)) => head.clone(),
                    _ => panic!("actual adoption retains the original head"),
                };
                let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                fixture.native.send(serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/update", "params":{
                        "sessionId":original["params"]["sessionId"],
                        "update":{"sessionUpdate":"usage_update", "used":100, "size":200,
                            "_meta":{"_claude/rateLimit":{
                                "status":"rejected", "rateLimitType":"weekly",
                                "resetsAt":4_102_444_800_i64
                            }}
                        }
                    }
                })).await;
                real_control_deadline(async {
                    loop {
                        if matches!(fixture.next_event().await,
                            Event::UsageUpdated { usage } if usage.used == 100)
                        {
                            break;
                        }
                    }
                }).await;

                let next = fixture.start_prompt("next explicit input while original is pending").await;
                let (next_scope, next_window) = real_pending_scope(&control, &next).await;
                let next_turn = terminal.current_turn();
                assert_ne!(next_window, head.window_id);
                assert!(!terminal.claimed());
                assert!(in_flight.load(AtomicOrdering::Acquire));

                // Both requests are physically outstanding, so this report is Ambiguous.
                fixture.native.send(serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/update", "params":{
                        "sessionId":original["params"]["sessionId"],
                        "update":{"sessionUpdate":"usage_update", "used":101, "size":200,
                            "_meta":{"_claude/rateLimit":{
                                "status":"rejected", "rateLimitType":"weekly",
                                "resetsAt":4_102_445_000_i64
                            }}
                        }
                    }
                })).await;
                real_control_deadline(async {
                    loop {
                        if matches!(fixture.next_event().await,
                            Event::UsageUpdated { usage } if usage.used == 101)
                        {
                            break;
                        }
                    }
                }).await;
                fixture.native.send(serde_json::json!({
                    "jsonrpc":"2.0", "id":original["id"], "error":{
                        "code":-32000, "message":"original quota refusal",
                        "data":{"errorKind":"rate_limit"}
                    }
                })).await;
                let original_events = real_events_until_stopped(&mut fixture, "rate_limited").await;
                let original_quotas: Vec<_> = original_events.iter().filter_map(|event| {
                    match event { Event::RateLimit { info } => Some(info), _ => None }
                }).collect();
                assert_eq!(original_quotas.len(), 1);
                assert_eq!(original_quotas[0].kind, "weekly");
                assert_eq!(original_quotas[0].resets_at.unwrap().as_unix_secs(), 4_102_444_800);
                assert_eq!(terminal.current_turn(), next_turn);
                assert!(!terminal.claimed());
                assert!(in_flight.load(AtomicOrdering::Acquire));
                assert_eq!(real_pending_scope(&control, &next).await, (next_scope.clone(), next_window));
                let stored = fixture.store.replay_from(&fixture.client.id, before).unwrap();
                let quota = stored.iter().find(|stored| {
                    matches!(stored.event.as_ref(), Event::RateLimit { .. })
                        && stored.metadata.native_prompt_id == original["id"].as_i64()
                }).expect("historical original quota was published");
                assert_eq!(quota.metadata.scope, EventScope::HistoryOnly);
                assert_eq!(quota.metadata.operation.unwrap().correlation, head.scope.correlation().unwrap());
                assert_eq!(quota.metadata.prompt_observation, Some(
                    AcpPromptObservation::Written { window_id: head.window_id }
                ));
                assert!(stored.iter().any(|stored| {
                    matches!(stored.event.as_ref(), Event::UsageUpdated { usage } if usage.used == 101)
                        && stored.metadata.prompt_observation == Some(AcpPromptObservation::Ambiguous)
                }));

                if report_next {
                    fixture.native.send(serde_json::json!({
                        "jsonrpc":"2.0", "method":"session/update", "params":{
                            "sessionId":next["params"]["sessionId"],
                            "update":{"sessionUpdate":"usage_update", "used":102, "size":200,
                                "_meta":{"_claude/rateLimit":{
                                    "status":"rejected", "rateLimitType":"five_hour",
                                    "resetsAt":4_102_444_900_i64
                                }}
                            }
                        }
                    })).await;
                    real_control_deadline(async {
                        loop {
                            if matches!(fixture.next_event().await,
                                Event::UsageUpdated { usage } if usage.used == 102)
                            {
                                break;
                            }
                        }
                    }).await;
                }
                fixture.native.send(serde_json::json!({
                    "jsonrpc":"2.0", "id":next["id"], "error":{
                        "code":-32000, "message":"next quota refusal",
                        "data":{"errorKind":"rate_limit"}
                    }
                })).await;
                let next_events = real_events_until_stopped(&mut fixture, "rate_limited").await;
                let next_quotas: Vec<_> = next_events.iter().filter_map(|event| {
                    match event { Event::RateLimit { info } => Some(info), _ => None }
                }).collect();
                assert_eq!(next_quotas.len(), 1);
                if report_next {
                    assert_eq!(next_quotas[0].kind, "five_hour");
                    assert_eq!(next_quotas[0].resets_at.unwrap().as_unix_secs(), 4_102_444_900);
                } else {
                    assert_eq!(next_quotas[0].kind, "rate_limit");
                    assert_eq!(next_quotas[0].resets_at, None);
                }
                assert_eq!(fixture.native.requests().iter().filter(|method| *method == "session/prompt").count(), 2);
                fixture.client.shutdown().await.unwrap();
            }
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn managed_proxy_quota_parks_a_successful_written_result_without_leaking_to_next_prompt() {
    use crate::acp::event_store::ControlKnowledge;
    use crate::acp::protocol::{AcpOriginalRequestResult, AcpPromptObservation};
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            let mut fixture = ManagedControlFixture::with_proxy(scope, &["rate_limit"]).await;
            let control = fixture.client.actual().test_control();
            let after = fixture.store.highest_seq(&fixture.client.id).unwrap();
            let prompt = fixture.start_prompt("bounded by proxy quota").await;
            let (request_scope, window_id) = real_pending_scope(&control, &prompt).await;
            let quota_update = serde_json::json!({
                "jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":prompt["params"]["sessionId"],
                    "update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"Starting the task."},
                        "_meta":{"aoe":{"v":4,"key":"quota-1","rate_limit":{
                            "status":"rejected","resets_at":"2100-01-01T00:00:00Z",
                            "window":"5h","overage":"rejected"
                        }}}
                    }
                }
            });
            fixture.native.send(quota_update.clone()).await;
            fixture.complete(&prompt, "end_turn").await;
            real_events_until_stopped(&mut fixture, "rate_limited").await;
            assert_one_real_stopped(&fixture, after, &prompt, &request_scope, window_id);

            let stored = fixture
                .store
                .replay_from(&fixture.client.id, after)
                .unwrap();
            let quota = stored
                .iter()
                .find(|row| matches!(row.event.as_ref(), Event::RateLimit { .. }))
                .expect("proxy quota must be durable");
            let stop = stored
                .iter()
                .find(|row| matches!(row.event.as_ref(), Event::Stopped { .. }))
                .expect("correlated stop must be durable");
            assert!(quota.seq < stop.seq);
            assert_eq!(
                quota.metadata.native_prompt_id,
                stop.metadata.native_prompt_id
            );
            assert_eq!(quota.metadata.native_origin, stop.metadata.native_origin);
            assert_eq!(quota.metadata.operation, stop.metadata.operation);
            assert_eq!(
                quota.metadata.operation.unwrap().outcome,
                Some(AcpOriginalRequestResult::Succeeded)
            );
            assert_eq!(
                quota.metadata.prompt_observation,
                Some(AcpPromptObservation::Written { window_id })
            );
            let ControlKnowledge::Known(Some(park)) =
                fixture.store.rate_limit_park(&fixture.client.id).unwrap()
            else {
                panic!("successful RPC with a declared quota must still park");
            };
            let info = park.info.expect("park must retain quota info");
            assert_eq!(info.kind, "5h");
            assert_eq!(info.resets_at.unwrap().as_unix_secs(), 4_102_444_800);
            // The live structured view folds the broadcast before serializing
            // the snapshot, so its private result identity must survive that hop.
            use crate::acp::state::{AcpSessionId, AcpState, AgentName};
            let mut view = AcpState::new(
                AcpSessionId(fixture.client.id.clone()),
                AgentName("codex".into()),
                None,
            );
            for row in &stored {
                let frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
                    fixture.client.id.clone(),
                    row.seq,
                    Arc::clone(&row.event),
                    &row.metadata,
                    None,
                    None,
                    None,
                );
                view.apply_scoped_event(frame.seq, &frame.event, &frame.view_metadata())
                    .unwrap();
            }
            assert_eq!(
                view.rate_limit.as_ref().and_then(|limit| limit.resets_at),
                info.resets_at
            );

            let next = fixture.start_prompt("explicit next input").await;
            let (_, next_window) = real_pending_scope(&control, &next).await;
            assert_ne!(window_id, next_window);
            // Replaying the same declared frame in a different Written window
            // must not turn the next successful result into another quota stop.
            fixture.native.send(quota_update).await;
            fixture.complete(&next, "end_turn").await;
            let events = real_events_until_stopped(&mut fixture, "prompt_complete").await;
            assert!(!events
                .iter()
                .any(|event| matches!(event, Event::RateLimit { .. })));
            assert_eq!(
                fixture
                    .native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                2
            );
            fixture.client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn managed_quota_hints_keep_physical_custody_and_normalize_unnamed_windows() {
    use crate::acp::state::NativePhysicalSource;
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            for rebased in [false, true] {
                for adopted in [false, true] {
                    for named in [false, true] {
                        let mut fixture = ManagedControlFixture::new(scope).await;
                        let receipt = fixture
                            .client
                            .actual()
                            .establishment_projection()
                            .unwrap()
                            .receipt_snapshot()
                            .unwrap();
                        let physical = NativePhysicalSource::from_receipt(&receipt).unwrap();

                        if rebased {
                            let mut row = scope
                                .state
                                .instances
                                .read()
                                .await
                                .iter()
                                .find(|row| row.id == fixture.client.id)
                                .unwrap()
                                .clone();
                            let generation = row.lifecycle_generation;
                            {
                                let storage =
                                    crate::session::Storage::open_reference(&row.source_profile)
                                        .unwrap();
                                let _native =
                                    storage.acquire_instance_lifecycle_lock(&row.id).unwrap();
                                row.advance_auxiliary_generation_in(&storage).unwrap();
                                assert!(row.lifecycle_generation > generation);
                            }
                            // Refresh only from the genuinely persisted lifecycle mutation.
                            let mut rows = scope.state.instances.write().await;
                            *rows
                                .iter_mut()
                                .find(|current| current.id == fixture.client.id)
                                .unwrap() = row;
                        }

                        let before = fixture.store.highest_seq(&fixture.client.id).unwrap();
                        let request = fixture
                            .start_prompt("quota hint after genuine admission")
                            .await;
                        let control = fixture.client.actual().test_control();
                        let (original_scope, window) = real_pending_scope(&control, &request).await;
                        let origin = original_scope.origin(Some(&receipt)).unwrap();
                        assert_eq!(origin.owner, Some(control.peer_identity()));
                        assert_eq!(origin.attempt_id, physical.witness.attempt_id);
                        assert_eq!(origin.producer, physical.witness.producer);
                        assert_eq!(origin == physical.witness, !rebased);
                        assert_eq!(origin.generation == physical.witness.generation, !rebased);
                        if adopted {
                            fixture = fixture.adopt_in_flight(scope).await;
                        }

                        let mut report = serde_json::json!({
                            "status":"rejected", "resetsAt":4_102_444_800_i64
                        });
                        if named {
                            report["rateLimitType"] = serde_json::json!("weekly");
                        }
                        fixture.native.send(serde_json::json!({
                            "jsonrpc":"2.0", "method":"session/update", "params":{
                                "sessionId":request["params"]["sessionId"],
                                "update":{"sessionUpdate":"usage_update", "used":100, "size":200,
                                    "_meta":{"_claude/rateLimit":report}}
                            }
                        })).await;
                        fixture
                            .native
                            .send(serde_json::json!({
                                "jsonrpc":"2.0", "id":request["id"], "error":{
                                    "code":-32000, "message":"genuine original quota refusal",
                                    "data":{"errorKind":"rate_limit"}
                                }
                            }))
                            .await;
                        let events = real_events_until_stopped(&mut fixture, "rate_limited").await;
                        let quotas: Vec<_> = events
                            .iter()
                            .filter_map(|event| match event {
                                Event::RateLimit { info } => Some(info),
                                _ => None,
                            })
                            .collect();
                        assert_eq!(quotas.len(), 1);
                        assert_eq!(quotas[0].kind, if named { "weekly" } else { "rate_limit" });
                        assert_eq!(quotas[0].resets_at.unwrap().as_unix_secs(), 4_102_444_800);
                        assert_one_real_stopped(
                            &fixture,
                            before,
                            &request,
                            &original_scope,
                            window,
                        );
                        let stored = fixture
                            .store
                            .replay_from(&fixture.client.id, before)
                            .unwrap();
                        let quota = stored
                            .iter()
                            .find(|entry| {
                                matches!(entry.event.as_ref(), Event::RateLimit { .. })
                                    && entry.metadata.native_prompt_id == request["id"].as_i64()
                            })
                            .unwrap();
                        assert_eq!(quota.metadata.native_origin, Some(origin));
                        assert_eq!(
                            quota.metadata.operation.unwrap().correlation,
                            original_scope.correlation().unwrap()
                        );
                        assert_eq!(
                            quota.metadata.prompt_observation,
                            Some(crate::acp::protocol::AcpPromptObservation::Written {
                                window_id: window,
                            })
                        );
                        assert_eq!(
                            fixture
                                .native
                                .requests()
                                .iter()
                                .filter(|method| *method == "session/new")
                                .count(),
                            1
                        );
                        assert_eq!(
                            fixture
                                .native
                                .requests()
                                .iter()
                                .filter(|method| *method == "session/prompt")
                                .count(),
                            1
                        );
                        fixture.client.shutdown().await.unwrap();
                    }
                }
            }
        })
    })
    .await;
}
