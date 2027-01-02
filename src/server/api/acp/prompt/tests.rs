use std::time::Duration;

use super::*;
use crate::acp::state::Event;

async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn structured_instance(id: &str, idle: bool) -> crate::session::Instance {
    let mut inst = crate::session::Instance::new(id, &format!("/tmp/aoe-{id}"));
    inst.id = id.to_string();
    inst.source_profile = "default".into();
    inst.runtime = crate::session::View::Structured;
    crate::server::test_support::select_retained_for_test(&mut inst);
    if idle {
        inst.status = crate::session::Status::Idle;
    }
    inst
}

async fn seed_native_row(state: &Arc<AppState>) {
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let row = state.instances.read().await[0].clone();
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(state).await;
}

/// A previous run reported the agent's capabilities, so attachments are accepted.
fn seed_capabilities(state: &AppState, id: &str) {
    let capabilities = Event::PromptCapabilities {
        image: true,
        audio: true,
        embedded_context: true,
        load_session: None,
        steering: false,
    };
    let metadata = crate::acp::event_sender::EventMetadata::history();
    let store = &state.acp_event_store;
    store.record(id, 1, &capabilities, &metadata).unwrap();
    state.acp_supervisor.hydrate_seqs([(id.to_string(), 1)]);
}

async fn bind_turn_fixture(state: &AppState, id: &str) {
    let supervisor = &state.acp_supervisor;
    let lease = supervisor.running_lease(id).expect("fixture installed");
    let instances = state.instances.read().await;
    let row = instances
        .iter()
        .find(|row| row.id == id)
        .expect("fixture row");
    supervisor.test_bind_native_scope(&lease, row);
}

async fn structured_state(id: &str, idle: bool) -> Arc<AppState> {
    let state =
        crate::server::test_support::build_test_app_state(vec![structured_instance(id, idle)]);
    seed_native_row(&state).await;
    state
}

async fn established_prompt_state(id: &str) -> Arc<AppState> {
    let mut row = structured_instance(id, true);
    crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    seed_native_row(&state).await;
    state
}

fn prompt_req(text: &str) -> Result<Json<PromptRequest>, axum::extract::rejection::JsonRejection> {
    Ok(Json(PromptRequest {
        text: text.to_string(),
        attachments: Vec::new(),
        prompt_id: None,
        no_revive: false,
        queued_prompt_id: None,
        recovery_expected: None,
    }))
}

fn send_now_req(
    text: &str,
    queued_prompt_id: &str,
) -> Result<Json<PromptRequest>, axum::extract::rejection::JsonRejection> {
    Ok(Json(PromptRequest {
        text: text.to_string(),
        attachments: Vec::new(),
        prompt_id: None,
        no_revive: false,
        queued_prompt_id: Some(queued_prompt_id.to_string()),
        recovery_expected: None,
    }))
}

fn no_revive_prompt_req(
    text: &str,
) -> Result<Json<PromptRequest>, axum::extract::rejection::JsonRejection> {
    Ok(Json(PromptRequest {
        text: text.to_string(),
        attachments: Vec::new(),
        prompt_id: None,
        no_revive: true,
        queued_prompt_id: None,
        recovery_expected: None,
    }))
}

fn diff_req(
    markdown: &str,
) -> Result<Json<DiffCommentsPromptRequest>, axum::extract::rejection::JsonRejection> {
    Ok(Json(DiffCommentsPromptRequest {
        intro: String::new(),
        outro: String::new(),
        is_multi_repo: false,
        comments: Vec::new(),
        assembled_markdown: markdown.to_string(),
    }))
}

fn published(state: &AppState, id: &str, pred: impl Fn(&Event) -> bool) -> bool {
    state
        .acp_event_store
        .replay_from(id, 0)
        .unwrap()
        .iter()
        .any(|stored| pred(stored.event.as_ref()))
}

async fn rename(state: &Arc<AppState>, id: &str) -> Response {
    crate::server::api::rename_session(
        State(state.clone()),
        Path(id.to_string()),
        Default::default(),
        Ok(Json(crate::daemon::RenameSessionBody {
            title: Some("after".into()),
            group: None,
            profile: None,
            rename_branch: false,
            cli: None,
        })),
    )
    .await
    .into_response()
}

async fn send_now_with_a_blocked_receipt_save(
    id: &str,
) -> (
    Arc<AppState>,
    Arc<std::sync::Mutex<Vec<String>>>,
    tokio::sync::oneshot::Sender<()>,
) {
    let mut row = structured_instance(id, true);
    row.default_instructions_sent = true;
    crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    seed_native_row(&state).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(&state.instances.read().await[0])
        .await;
    state
        .session_service
        .enqueue_prompt(
            id,
            "stable".into(),
            "once".into(),
            vec![],
            None,
            QueueSender::default(),
        )
        .await
        .unwrap();
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    state.acp_supervisor.test_gate_prompt_publish(gate.clone());
    let Ok(Json(mut req)) = send_now_req("once", "stable") else {
        unreachable!()
    };
    req.prompt_id = Some("stable".into());
    // Boxed: on the stack it leaves the calling test almost no room.
    let mut send = Box::pin(acp_prompt(
        State(state.clone()),
        Path(id.to_string()),
        dashboard_headers(),
        Ok(Json(req)),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = &mut send => panic!("answered before the handoff"),
            _ = gate.wait() => {}
        }
    })
    .await
    .unwrap();
    let while_sending = tokio::time::timeout(Duration::from_secs(5), rename(&state, id))
        .await
        .expect("the rename waited for a prompt that is still being sent");
    assert_eq!(while_sending.status(), StatusCode::CONFLICT);
    let release_receipt = state.session_service.arm_receipt_save_gate();
    let (response, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(&mut send, gate.wait())
    })
    .await
    .expect("the 202 waited for the receipt save");
    assert_eq!(response.into_response().status(), StatusCode::ACCEPTED);
    (state, prompts, release_receipt)
}

#[tokio::test]
async fn a_send_now_is_answered_before_its_receipt_is_saved() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "receipt-save-blocked";
    let (state, prompts, release_receipt) = send_now_with_a_blocked_receipt_save(id).await;
    assert!(state
        .session_service
        .queued_prompt_views(id)
        .await
        .is_empty());
    tokio::time::timeout(
        Duration::from_secs(5),
        state.acp_supervisor.test_flush_worker_commands(id),
    )
    .await
    .unwrap();
    assert_eq!(*prompts.lock().unwrap(), ["once"]);
    let mut drain = std::pin::pin!(state.runtime.work.drain());
    assert!(futures_util::poll!(drain.as_mut()).is_pending());
    assert!(state
        .session_service
        .try_prompt_submission(id)
        .await
        .is_none());

    release_receipt.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .unwrap();
    let rows = crate::session::Storage::new_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert!(rows[0].queued_prompts.is_empty());
    let receipts: Vec<_> = rows[0].prompt_receipts.iter().flatten().collect();
    assert!(matches!(
        receipts[..],
        [(_, crate::acp::dispatch::PromptReceipt::Delivered)]
    ));
}

#[tokio::test]
async fn a_rename_waits_out_a_running_receipt_save() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "rename-during-receipt-save";
    let (state, _prompts, release_receipt) = send_now_with_a_blocked_receipt_save(id).await;
    let mut rename = std::pin::pin!(rename(&state, id));
    assert!(
        tokio::time::timeout(Duration::from_millis(600), &mut rename)
            .await
            .is_err(),
        "the rename gave up on the receipt save"
    );

    release_receipt.send(()).unwrap();
    let renamed = tokio::time::timeout(Duration::from_secs(5), rename)
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    let rows = crate::session::Storage::new_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(rows[0].title, "after");
}

struct PendingInitialSession {
    client: crate::server::managed::ManagedClient,
    native: crate::server::managed::NativePeer,
    state: Arc<AppState>,
    requests: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    new_request: serde_json::Value,
    sid: String,
}

impl PendingInitialSession {
    async fn new(scope: &mut crate::server::managed::ManagedScope, label: &str) -> Self {
        let project = scope.tempdir();
        let store = crate::session::get_app_dir().unwrap().join(label);
        std::fs::create_dir_all(&store).unwrap();
        scope.save_environment(&["CLAUDE_CONFIG_DIR"]);
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);
        let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (config, native) =
            scope.native_peer(project.path().into(), "claude", "claude", move |request| {
                match request["method"].as_str().unwrap() {
                    "initialize" => Some(serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}
                    })),
                    "session/new" | "session/prompt" | "session/cancel" => {
                        sent.send(request.clone()).unwrap();
                        None
                    }
                    other => panic!("unexpected actual Native method: {other}"),
                }
            });
        let client = scope.spawn(config, label).await.unwrap();
        let new_request = tokio::time::timeout(Duration::from_secs(10), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_request["method"], "session/new");
        let state = scope.state.clone();
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if state
                    .instances
                    .read()
                    .await
                    .iter()
                    .any(|row| row.id == client.id && row.launch_is_finalized())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual creation is finalized while Native New remains held");
        drop(
            tokio::time::timeout(
                Duration::from_secs(10),
                state.session_service.prompt_submission(&client.id),
            )
            .await
            .expect("actual creator releases its submission"),
        );
        assert_ne!(
            client.lease.spawned_runner().unwrap().pid,
            std::process::id()
        );
        Self {
            client,
            native,
            state,
            requests,
            new_request,
            sid: format!("{label}-native"),
        }
    }

    async fn release_new(&mut self) {
        self.native
            .send(serde_json::json!({
                "jsonrpc": "2.0", "id": self.new_request["id"],
                "result": {"sessionId": self.sid}
            }))
            .await;
        self.client.ready().await;
    }

    async fn next_request(&mut self, method: &str) -> serde_json::Value {
        let request = tokio::time::timeout(Duration::from_secs(10), self.requests.recv())
            .await
            .expect("actual Native FIFO advances")
            .unwrap();
        assert_eq!(request["method"], method);
        request
    }

    async fn finish(&mut self, request: &serde_json::Value) {
        self.native
            .send(serde_json::json!({
                "jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}
            }))
            .await;
        self.wait_stopped("prompt_complete").await;
    }

    async fn wait_stopped(&mut self, reason: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = self
                    .client
                    .next_event()
                    .await
                    .expect("actual drain remains open");
                if matches!(&event, Event::Stopped { reason: got, .. } if got == reason) {
                    break;
                }
                assert!(!matches!(
                    event,
                    Event::AgentStartupError { .. } | Event::AcpConnectionUnavailable { .. }
                ));
            }
        })
        .await
        .expect("actual publication settles this turn");
    }

    async fn submit(&self, mode: u8, text: &str) {
        let response = acp_prompt(
            State(self.state.clone()),
            Path(self.client.id.clone()),
            axum::http::HeaderMap::new(),
            prompt_req(text),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "mode {mode}, prompt {text:?}: {}",
            String::from_utf8_lossy(&body)
        );
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["disposition"], "sent");
        assert!(body["queued_id"].is_null());
    }

    async fn cancel(&self, intent: Option<uuid::Uuid>) -> StatusCode {
        let body = intent
            .map(|id| {
                axum::body::Bytes::from(
                    serde_json::to_vec(&serde_json::json!({"host_prompt_intent": id})).unwrap(),
                )
            })
            .unwrap_or_default();
        acp_cancel(
            State(self.state.clone()),
            Path(self.client.id.clone()),
            body,
        )
        .await
        .into_response()
        .status()
    }
}

#[tokio::test]
#[serial_test::serial]
async fn initial_host_intent_obeys_applied_and_stop_before_native_issue() {
    use crate::server::managed::with_managed;
    for mode in 0..3 {
        with_managed(|scope| Box::pin(async move {
            let gate = if mode == 2 {
                let (gate, release, entered) = scope.gate();
                scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
                    prompt_admission: Some(gate), ..Default::default()
                });
                Some((release, entered))
            } else { None };
            let mut live = PendingInitialSession::new(scope, "initial-host-intent").await;
            let owner = live.client.lease.spawned_runner().unwrap();
            live.submit(mode, "original first host intent").await;
            let reduced = live.state.session_service.fold_control_state(&live.client.id).await.unwrap();
            let projected = live.state.session_service.native_control_projection(
                &live.client.id, None, reduced.last_seq).await;
            assert!(!projected.ready);
            let original_intent = projected.host_prompt_intent.expect("live host-only cancellation identity");
            assert_eq!(live.client.initial_prompt_identity(), Some(original_intent));
            assert!(!live.native.requests().iter().any(|method|
                method == "session/prompt" || method == "session/cancel"));
            assert!(live.state.instances.read().await.iter().find(|row|
                row.id == live.client.id).unwrap().pending_initial_turn.is_none());
            if mode == 1 {
                assert_eq!(live.cancel(Some(original_intent)).await, StatusCode::ACCEPTED);
                live.wait_stopped("user_stopped").await;
            }
            live.release_new().await;
            if let Some((release, entered)) = gate {
                tokio::time::timeout(Duration::from_secs(10), entered).await.unwrap().unwrap();
                assert_eq!(live.cancel(Some(original_intent)).await, StatusCode::ACCEPTED);
                live.wait_stopped("user_stopped").await;
                release.release();
            }
            if mode == 0 {
                let original = live.next_request("session/prompt").await;
                assert_eq!(original["params"]["sessionId"], live.sid);
                assert_eq!(original["params"]["prompt"][0]["text"], "original first host intent");
                live.finish(&original).await;
                let replacement = "replacement-native-attempt";
                {
                    let reset = live.client.reset_session("/clear");
                    tokio::pin!(reset);
                    let request = tokio::select! {
                        request = live.requests.recv() => request.unwrap(),
                        result = &mut reset => panic!("reset answered before its actual Native New: {result:?}"),
                    };
                    assert_eq!(request["method"], "session/new");
                    live.native.send(serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "result": {"sessionId": replacement}
                    })).await;
                    reset.await.unwrap();
                }
                live.sid = replacement.into();
                // Reset returns after enqueueing its events, not after the drain persists them.
                live.wait_stopped("session_reset").await;
            }
            assert_eq!(live.client.initial_prompt_identity(), None);
            live.submit(mode, "explicit replacement input").await;
            let replacement = live.next_request("session/prompt").await;
            assert_eq!(replacement["params"]["sessionId"], live.sid);
            assert_eq!(replacement["params"]["prompt"][0]["text"], "explicit replacement input");
            assert_eq!(live.cancel(Some(original_intent)).await, StatusCode::CONFLICT);
            assert_eq!(live.client.lease.spawned_runner(), Some(owner));
            assert_eq!(live.cancel(None).await, StatusCode::ACCEPTED);
            let cancel = live.next_request("session/cancel").await;
            assert_eq!(cancel["params"]["sessionId"], live.sid);
            let requests = live.native.requests();
            assert_eq!(requests.iter().filter(|method| *method == "session/prompt").count(),
                if mode == 0 { 2 } else { 1 });
            assert_eq!(requests.iter().filter(|method| *method == "session/cancel").count(), 1);
            let replay = live.state.acp_event_store.replay_from(&live.client.id, 0).unwrap();
            assert_eq!(replay.iter().filter(|stored| matches!(stored.event.as_ref(),
                Event::Stopped { reason, .. } if reason == "user_stopped")).count(),
                if mode == 0 { 0 } else { 1 });
            live.finish(&replacement).await;
            live.client.shutdown().await.unwrap();
        })).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn queued_follow_up_waits_for_the_carried_prompt_after_two_fresh_restarts() {
    use crate::acp::dispatch::PromptReceipt;
    use crate::acp::establishment::{
        AcpEstablishment, EstablishmentDispatch, EstablishmentExpected,
        EstablishmentRecoveryAction, EstablishmentRecoveryRequest, EstablishmentTarget,
    };
    use crate::server::api::acp::worker::{restart_acp, SpawnAcpRequest};
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};
    use crate::server::managed::with_managed;
    use crate::server::session_service::PromptAdmission;
    use serde_json::json;

    const CARRIED: &str = "Typed during the stalled start.";
    const QUEUED: &str = "Follow up after the stalled start.";
    const QUEUE_ID: &str = "stalled-start-follow-up";

    with_managed(|scope| {
        Box::pin(async move {
            let mut live = PendingInitialSession::new(scope, "stalled-queue-follow-up").await;
            live.submit(0, CARRIED).await;
            let state = live.state.clone();
            let id = live.client.id.clone();
            let service = &state.session_service;
            let initial_admission = live.client.lease.admission().expect("initial admission");
            let storage =
                crate::session::Storage::open_reference(initial_admission.store.storage().profile())
                    .unwrap();
            let load_row = || {
                storage
                    .load_instances_complete()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap()
            };
            let assert_queued = || {
                let row = load_row();
                assert!(matches!(row.queued_prompts.as_slice(), [queued]
                    if queued.id == QUEUE_ID && queued.text == QUEUED));
                assert!(row.prompt_receipts.is_none());
            };
            let (gate, release, entered) = scope.gate();
            let mut gate = Some(gate);
            let mut previous_revision = None;
            for generation in 1..=2 {
                // The peer has received New without replying, so the runner has already
                // recorded dispatch on disk. The managed host has no active file watcher.
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                let row = load_row();
                let Some(AcpEstablishment::Pending {
                    attempt,
                    dispatch: Some(EstablishmentDispatch::MayHaveIssued),
                }) = &row.acp_establishment
                else {
                    panic!("Fresh {generation} must replace an issued, unsettled Native New");
                };
                assert_eq!(attempt.target, EstablishmentTarget::New);
                assert_eq!(attempt.producer, Some(live.client.lease.producer_id()));
                let expected = EstablishmentExpected::capture(&row, &storage).unwrap();
                let cached = crate::server::api::find_instance(&state, &id).await.unwrap();
                assert!(expected.matches(&cached, &storage).unwrap());

                // Use the canonical observation that supplies the dashboard worker snapshot.
                let reduced = service.fold_control_state(&id).await.unwrap();
                let observation = service
                    .native_control_observation(
                        &id,
                        reduced.native_availability,
                        reduced.native_control_seq,
                    )
                    .await;
                let (projected, revision) =
                    service.settle_native_control_observation(&id, observation).await;
                assert!(!projected.ready);
                let revision = revision.expect("stalled Native New offers explicit Fresh");
                assert_eq!(revision, expected.revision().unwrap());
                assert_ne!(Some(revision), previous_revision);
                previous_revision = Some(revision);

                if generation == 2 {
                    scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
                        prompt_admission: gate.take(),
                        ..Default::default()
                    });
                }
                let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(
                    row.project_path.into(),
                    "claude",
                    "claude",
                    move |request| match request["method"].as_str().unwrap() {
                        "initialize" => Some(json!({
                            "jsonrpc": "2.0", "id": request["id"],
                            "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}
                        })),
                        "session/new" | "session/prompt" => {
                            sent.send(request.clone()).unwrap();
                            None
                        }
                        method => panic!("unexpected Native method: {method}"),
                    },
                );
                let events = scope.bind_external_launch(&id, config);
                let response = restart_acp(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SpawnAcpRequest {
                        agent: None,
                        model: None,
                        recovery: Some(EstablishmentRecoveryRequest {
                            revision,
                            action: EstablishmentRecoveryAction::Fresh,
                        }),
                        additional_dirs: Vec::new(),
                        provider_env: Vec::new(),
                    })),
                )
                .await
                .into_response();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "Fresh {generation}: {}",
                    body_text(response).await
                );
                assert_eq!(
                    live.native.requests(),
                    ["initialize", "session/new"],
                    "superseded runner must not issue a Native prompt before Fresh {generation}"
                );
                let client = scope.observe_external_resume(id.clone(), events).await;
                assert_ne!(
                    client.lease.spawned_runner().expect("replacement owner"),
                    live.client.lease.spawned_runner().expect("superseded owner")
                );
                let new_request = tokio::time::timeout(Duration::from_secs(10), requests.recv())
                    .await
                    .expect("replacement issues Native New")
                    .unwrap();
                assert_eq!(new_request["method"], "session/new");
                live = PendingInitialSession {
                    client,
                    native,
                    state: state.clone(),
                    requests,
                    new_request,
                    sid: format!("stalled-queue-fresh-{generation}"),
                };

                if generation == 1 {
                    let response = queue_enqueue(
                        State(state.clone()),
                        Path(id.clone()),
                        axum::http::HeaderMap::new(),
                        Ok(Json(EnqueueRequest {
                            id: QUEUE_ID.into(),
                            text: QUEUED.into(),
                            origin_device: None,
                            attachments: Vec::new(),
                        })),
                    )
                    .await
                    .into_response();
                    assert_eq!(
                        response.status(),
                        StatusCode::OK,
                        "{}",
                        body_text(response).await
                    );
                    assert_queued();
                }
            }

            assert_queued();
            live.release_new().await;
            tokio::time::timeout(Duration::from_secs(10), entered)
                .await
                .expect("carried prompt leaves the carrier before admission")
                .unwrap();
            assert!(service
                .fold_control_state(&id)
                .await
                .unwrap()
                .accepts_queue_drain());

            // The carrier is empty, but the actor has not published the carried turn's admission.
            service.drain_queued_prompts_once(&id).await;
            assert_queued();
            assert_eq!(live.native.requests(), ["initialize", "session/new"]);
            assert!(!state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .iter()
                .any(|entry| matches!(entry.event.as_ref(), Event::UserPromptSent { text, .. }
                    if text == QUEUED)));

            assert!(release.release(), "the carried prompt is still paused");
            let carried = live.next_request("session/prompt").await;
            assert_eq!(carried["params"]["sessionId"], live.sid);
            assert_eq!(carried["params"]["prompt"][0]["text"], CARRIED);
            service.drain_queued_prompts_once(&id).await;
            assert_queued();
            assert_eq!(
                live.native.requests(),
                ["initialize", "session/new", "session/prompt"]
            );

            live.finish(&carried).await;
            live.client.test_flush_commands().await;
            service.drain_queued_prompts_once(&id).await;
            let queued = live.next_request("session/prompt").await;
            assert_eq!(queued["params"]["sessionId"], live.sid);
            assert_eq!(queued["params"]["prompt"][0]["text"], QUEUED);
            live.finish(&queued).await;
            live.client.test_flush_commands().await;
            let delivered = load_row();
            assert!(delivered.queued_prompts.is_empty());
            assert!(delivered
                .prompt_receipts
                .iter()
                .flat_map(|receipts| receipts.values().copied())
                .eq([PromptReceipt::Delivered]));
            assert!(matches!(
                service.prompt_admission(&id, QUEUE_ID).await,
                Some(PromptAdmission::Recorded(PromptReceipt::Delivered))
            ));
            assert_eq!(
                live.native.requests(),
                ["initialize", "session/new", "session/prompt", "session/prompt"]
            );
            live.client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn first_message_stop_keeps_its_exact_prompt_after_a_pane_closes() {
    use crate::acp::event_sender::EventScope;
    use crate::acp::protocol::AcpPromptObservation;
    use crate::server::recovery_tests::reconcile_until;
    use serde_json::json;

    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let mut live = PendingInitialSession::new(scope, "issued-first-stop").await;
            let id = live.client.id.clone();
            let store = live.state.acp_event_store.clone();
            let prefix = store.highest_seq(&id).unwrap();
            live.submit(0, "original first message").await;
            let intent = live.client.initial_prompt_identity().unwrap();
            live.release_new().await;
            let prompt = live.next_request("session/prompt").await;
            assert_eq!(prompt["params"]["sessionId"], live.sid);
            assert_eq!(prompt["params"]["prompt"][0]["text"], "original first message");
            let predecessor = scope.capture_crash_predecessor(&live.client);
            let actual = live.client.actual();
            let owner = actual.connected_runner().unwrap();
            let original = store
                .replay_from(&id, prefix)
                .unwrap()
                .into_iter()
                .find(|stored| matches!(stored.event.as_ref(), Event::ThinkingStarted))
                .expect("causal journal admission precedes the first Native prompt");
            let prompt_correlation = original.metadata.operation.unwrap().correlation;
            let original_origin = original.metadata.native_origin.unwrap();
            assert_eq!(original_origin.owner, Some(owner));

            let store_state = Arc::clone(&live.state);
            let advance_pane_generation = || async {
                let mut row = store_state.instances.read().await.iter().find(|row| row.id == id).unwrap().clone();
                let storage = crate::session::Storage::open_reference(&row.source_profile).unwrap();
                let generation = {
                    let _guard = storage.acquire_instance_lifecycle_lock(&id).unwrap();
                    row.advance_auxiliary_generation_in(&storage).unwrap()
                };
                *store_state.instances.write().await.iter_mut().find(|row| row.id == id).unwrap() = row;
                generation
            };
            assert!(advance_pane_generation().await > original_origin.generation);
            assert_eq!(live.cancel(Some(uuid::Uuid::new_v4())).await, StatusCode::CONFLICT);
            assert_eq!(live.cancel(Some(intent)).await, StatusCode::ACCEPTED);
            let cancel = live.next_request("session/cancel").await;
            assert_eq!(cancel["params"]["sessionId"], live.sid);
            let state = actual.test_session_state();
            let grace = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(grace) = state.cancel_deadline.lock().unwrap().clone() {
                        break grace;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("Cancel arms the first prompt's grace");
            let stop = grace.scope.as_ref().unwrap();
            assert_ne!(stop.correlation(), Some(prompt_correlation));

            let generation = advance_pane_generation().await;
            let cwd = live.state.instances.read().await.iter().find(|row| row.id == id).unwrap().project_path.clone();
            let sid = live.sid.clone();
            let (config, replacement_peer) = scope.native_peer(
                cwd.into(), "claude", "claude", move |request| {
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], sid);
                            json!({})
                        }
                        method => panic!("unexpected successor Native method: {method}"),
                    };
                    Some(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                },
            );
            let mut events = scope.bind_external_launch(&id, config);
            tokio::time::pause();
            let now = tokio::time::Instant::now();
            assert!(now < grace.deadline);
            tokio::time::advance(grace.deadline - now).await;
            tokio::time::resume();
            live.wait_stopped("agent_unresponsive").await;

            let history = store.replay_from(&id, prefix).unwrap();
            let mut terminals = history.iter().filter(|stored|
                matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "agent_unresponsive"));
            let terminal = terminals.next().unwrap();
            assert!(terminals.next().is_none());
            assert_eq!(terminal.metadata.scope, EventScope::OperationCurrent);
            assert_eq!(terminal.metadata.stopped_prompt, Some(prompt_correlation));
            let operation = terminal.metadata.operation.unwrap();
            assert_eq!(Some(operation.correlation), stop.correlation());
            assert_eq!(operation.outcome, None);
            let origin = terminal.metadata.native_origin.unwrap();
            assert_eq!(origin.generation, generation);
            assert_eq!(origin.owner, Some(owner));
            assert!(matches!(terminal.metadata.prompt_observation, Some(AcpPromptObservation::Written { .. })));

            let next_epoch = tokio::time::timeout(
                Duration::from_secs(15),
                Box::pin(reconcile_until(&live.state, &live.client.lease, async {
                    loop {
                        let frame = events.recv().await.unwrap();
                        if frame.session_id != id {
                            continue;
                        }
                        match frame.event.as_ref() {
                            Event::AgentStartupError { message, .. } => {
                                panic!("replacement could not load the first conversation: {message}");
                            }
                            Event::AcpSessionAssigned { acp_session_id, connection_ready: true, .. }
                                if frame.worker_generation.is_some_and(|epoch| epoch != live.client.lease.epoch()) =>
                            {
                                assert_eq!(acp_session_id, &live.sid);
                                break frame.worker_generation.unwrap();
                            }
                            _ => {}
                        }
                    }
                })),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "exact successor did not commit a ready retained conversation: {:?}",
                    replacement_peer.requests(),
                )
            });
            let replacement = scope.observe_external_resume(id, events).await;
            assert_eq!(replacement.lease.epoch(), next_epoch);
            replacement.ready().await;
            let receipt = scope
                .observe_crash_replacement(&live.client, &predecessor, &replacement)
                .await;
            assert_eq!(receipt.session_id(), Some(live.sid.as_str()));
            assert_eq!(live.native.requests(), ["initialize", "session/new", "session/prompt", "session/cancel"]);
            assert_eq!(replacement_peer.requests(), ["initialize", "session/load"]);
            replacement.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn constructor_setup_admits_send_to_the_queue_but_not_to_native() {
    use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch};
    use serde_json::json;

    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let project = scope.tempdir();
            let (gate, release, entered) = scope.gate();
            scope.configure_sdk(crate::acp::acp_client::SdkTestOptions {
                initialize_response_application: Some(gate),
                ..Default::default()
            });
            let (observed, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let (config, peer) =
                scope.native_peer(project.path().into(), "gemini", "gemini", move |request| {
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => json!({"sessionId":"setup-native"}),
                        "session/prompt" => {
                            observed.send(request.clone()).unwrap();
                            json!({"stopReason":"end_turn"})
                        }
                        method => panic!("unexpected Native request during setup: {method}"),
                    };
                    Some(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
            let (id, events) = scope
                .create_observed(config, "first-start-before-install")
                .await;
            tokio::time::timeout(Duration::from_secs(10), entered)
                .await
                .unwrap()
                .unwrap();
            let state = scope.state.clone();
            assert!(state
                .acp_supervisor
                .current_native_availability(&id)
                .await
                .is_none());
            let lease = state.acp_supervisor.current_lease(&id).unwrap();
            let storage = crate::session::Storage::open_unwatched("test").unwrap();
            let load_row = || {
                storage
                    .load_instances_complete()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap()
            };
            let row = load_row();
            assert!(matches!(
                row.acp_establishment.as_ref(),
                Some(AcpEstablishment::Pending {
                    attempt, dispatch: Some(EstablishmentDispatch::Unissued)
                }) if attempt.producer == Some(lease.producer_id())
            ));
            crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
            let service = &state.session_service;
            let projection = service.native_control_projection(&id, None, 0).await;
            assert!(projection.prompt_wake_eligible);
            assert!(!projection.ready && projection.host_prompt_intent.is_none());
            assert!(projection.unavailable.is_none());

            let response = tokio::time::timeout(
                Duration::from_secs(10),
                acp_prompt(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::http::HeaderMap::new(),
                    prompt_req("send while setup is held"),
                ),
            )
            .await
            .expect("queue admission does not wait for Initialize")
            .into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let payload = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            let queued = load_row().queued_prompts;
            assert_eq!(queued.len(), 1);
            assert_eq!(payload["queued_id"].as_str(), Some(queued[0].id.as_str()));
            assert_eq!(queued[0].text, "send while setup is held");
            assert_eq!(peer.requests(), ["initialize"]);

            assert!(release.release());
            let live = scope.observe_external_resume(id.clone(), events).await;
            live.ready().await;
            service.drain_queued_prompts_once(&id).await;
            let prompt = tokio::time::timeout(Duration::from_secs(10), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(prompt["params"]["sessionId"], "setup-native");
            assert_eq!(
                prompt["params"]["prompt"][0]["text"],
                "send while setup is held"
            );
            assert!(load_row().queued_prompts.is_empty());
            assert_eq!(
                peer.requests(),
                ["initialize", "session/new", "session/prompt"]
            );
            live.stop_and_forget().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn initial_host_admission_waits_without_retargeting() {
    use crate::acp::establishment::AcpEstablishment;
    use crate::server::managed::with_managed;
    for replace_permit in [false, true] {
        with_managed(|scope| {
            Box::pin(async move {
                let live = PendingInitialSession::new(scope, "contended-initial-host-intent").await;
                let id = &live.client.id;
                let supervisor = &live.state.acp_supervisor;
                let actor = supervisor.current_native_availability(id).await.unwrap();
                let owner = actor.owner.unwrap();
                assert_eq!(Some(owner), live.client.lease.spawned_runner());
                assert!(owner.birth_fingerprint.is_some());
                let permit = actor.lease.admission().unwrap().establishment.unwrap();
                let fence = actor.scope.fence.lock_observation().unwrap();
                let admission = supervisor.prepare_initial_prompt(id, "held host input", &[]);
                tokio::pin!(admission);
                assert!(
                    futures_util::poll!(&mut admission).is_pending(),
                    "a contended Native fence is not a conversation refusal"
                );
                drop(fence);

                let result = if replace_permit {
                    let storage = crate::session::Storage::open_reference(&permit.profile).unwrap();
                    let original = storage
                        .update(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == *id).unwrap();
                            let original = row.acp_establishment.clone();
                            let Some(AcpEstablishment::Pending { attempt, .. }) =
                                &mut row.acp_establishment
                            else {
                                panic!("original session/new remains in flight");
                            };
                            attempt.producer = None;
                            Ok(original)
                        })
                        .unwrap();
                    let result = admission.await;
                    storage
                        .update(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == *id).unwrap();
                            row.acp_establishment = original;
                            Ok(())
                        })
                        .unwrap();
                    result
                } else {
                    admission.await
                };
                if replace_permit {
                    let Err(error) = result else {
                        panic!("contention must not permit a changed creation attempt");
                    };
                    assert_eq!(
                        resume_failed_response(&error, false).status(),
                        StatusCode::CONFLICT
                    );
                } else {
                    assert!(result.unwrap().is_some());
                }
                assert_eq!(Some(owner), live.client.lease.spawned_runner());
                assert_eq!(live.client.initial_prompt_identity(), None);
                assert!(!published(&live.state, id, |event| matches!(
                    event,
                    Event::UserPromptSent { .. }
                )));
                assert!(!live
                    .native
                    .requests()
                    .iter()
                    .any(|method| method == "session/prompt"));
                live.client.shutdown().await.unwrap();
            })
        })
        .await;
    }
}

/// A structured session whose worker starts fail: on the provider limit when
/// `rate_limited`, otherwise as a generic launch failure. The count proves a
/// case reached the start it forced.
async fn failing_start_state(
    id: &str,
    rate_limited: bool,
) -> (Arc<AppState>, Arc<std::sync::atomic::AtomicUsize>) {
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_config, _session_id| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            Err::<crate::acp::acp_client::AcpClient, _>(if rate_limited {
                AcpError::RateLimited(Box::new(crate::acp::state::RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(3)),
                    kind: "usage".into(),
                }))
            } else {
                AcpError::Spawn("forced launch failure".into())
            })
        })
    });
    let inst = structured_instance(id, false);
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(vec![inst], launcher);
    seed_native_row(&state).await;
    (state, launches)
}

/// The setting turned on after the prompt was admitted: the resume's own refusal is named.
#[tokio::test]
#[serial_test::serial]
async fn a_launch_refused_after_the_prompt_check_answers_sandbox_required() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-refused-launch";
    let (state, launches) = failing_start_state(id, false).await;
    assert!(matches!(
        state
            .session_service
            .touch_and_wake_on_prompt(id, false)
            .await,
        PromptTouch::Touched { .. }
    ));
    for (config, refusal) in [
        ("[sandbox]\nrequired = true\n", Some("sandbox_required")),
        ("not toml", Some("sandbox_config_unreadable")),
        ("", None),
    ] {
        std::fs::write(crate::session::config::config_path().unwrap(), config).unwrap();
        let sent = state
            .session_service
            .send_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_reservation: None,
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    text: "wake up",
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin: crate::daemon::PromptOrigin::Unknown,
                    origin_session: None,
                    no_revive: false,
                },
            )
            .await;
        let code = match &sent {
            Err(SendTurnError::Sandbox(refused)) => Some(refused.code().as_str()),
            Err(SendTurnError::WorkerNotReady) => None,
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("sent without a worker"),
        };
        assert_eq!(code, refusal, "config={config:?}");
        assert_eq!(
            launches.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(refusal.is_none())
        );
    }
}

/// With `sandbox.required` on, a host session takes a queued or scheduled message only while
/// a worker can deliver it.
#[tokio::test]
#[serial_test::serial]
async fn sandbox_required_refuses_messages_no_worker_can_deliver() {
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};
    use crate::server::api::scheduled_prompts::scheduled_prompts_update;
    let _app_dir = crate::session::test_support::isolate_app_dir();
    // Already due, so Send now has nothing to change on it.
    const DUE: &str = "2020-01-01T00:00:00Z";
    let id = "sess-undeliverable";
    let state = structured_state(id, true).await;
    let enqueue = |prompt: &str| {
        let request = serde_json::from_value::<EnqueueRequest>(
            serde_json::json!({ "id": prompt, "text": "later" }),
        );
        let (state, id) = (State(state.clone()), Path(id.to_string()));
        async { queue_enqueue(state, id, dashboard_headers(), Ok(Json(request.unwrap()))).await }
    };
    let schedule = |action: &str, prompt: &str| {
        let action = serde_json::json!({
            "action": action, "id": prompt, "text": "later", "due_at": DUE,
            "expected_text": "later", "expected_due_at": DUE,
        });
        let (state, id) = (State(state.clone()), Path(id.to_string()));
        async {
            scheduled_prompts_update(state, id, Json(serde_json::from_value(action).unwrap())).await
        }
    };
    let ok = |response: Response| assert_eq!(response.status(), StatusCode::OK);
    let refused = |response: Response, expected: &str| {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            expected
        );
    };

    ok(schedule("create", "saved").await.into_response());
    let config = crate::session::config::config_path().unwrap();
    for (contents, code) in [
        ("[sandbox]\nrequired = true\n", "sandbox_required"),
        ("not toml", "sandbox_config_unreadable"),
    ] {
        std::fs::write(&config, contents).unwrap();
        refused(enqueue("q1").await.into_response(), code);
        refused(schedule("create", "new").await.into_response(), code);
        refused(schedule("send_now", "saved").await.into_response(), code);
        // A retry of the save made before either refusal.
        ok(schedule("create", "saved").await.into_response());
    }
    ok(schedule("cancel", "saved").await.into_response());
    std::fs::write(&config, "[sandbox]\nrequired = true\n").unwrap();
    // A reachable registry entry without Native custody does not lift the policy.
    {
        let _runner = crate::acp::supervisor::test_support::save_agent_record(id, "claude", true);
        refused(enqueue("q1").await.into_response(), "sandbox_required");
        crate::process::worker_registry::delete(id).unwrap();
    }
    state.acp_supervisor.test_insert_worker(id).await;
    // A Running slot without exact Native custody does not lift the policy.
    refused(enqueue("q1").await.into_response(), "sandbox_required");
    refused(
        schedule("create", "new").await.into_response(),
        "sandbox_required",
    );
    let service = &state.session_service;
    assert!(service.queued_prompts_snapshot(id).await.is_empty());
    assert!(service.scheduled_prompts(id).await.unwrap().is_empty());
}

/// #3172: an idle-dormant wake must release `instance_lock` before awaiting
/// the worker (the spawn needs it), and must not publish a prompt no worker
/// received. A held reservation stands in for a spawn in flight.
#[tokio::test]
async fn wake_prompt_frees_instance_lock_and_publishes_nothing_without_a_worker() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    use crate::acp::supervisor::ResumeKind;

    let id = "sess-3172".to_string();
    let state = structured_state(&id, false).await;
    let seeded = crate::session::PendingInitialTurn {
        error: None,
        error_code: None,
        text: "queued before the park".to_string(),
        attachments: Vec::new(),
        synthesized: true,
        id: String::new(),
        origin: crate::daemon::PromptOrigin::Unknown,
        origin_session: None,
    };
    state.instances.write().await[0].pending_initial_turn = Some(seeded.clone());
    seed_native_row(&state).await;
    let reservation = match state
        .acp_supervisor
        .begin_resume(
            &id,
            ResumeKind::Spawn,
            crate::process::worker_registry::ResumeAuthority::Automatic,
        )
        .await
        .expect("begin_resume must not error under capacity")
    {
        Some(r) => r,
        None => panic!("expected a fresh reservation"),
    };

    let mut waits = state.acp_supervisor.watch_worker_waits();
    let handler = tokio::spawn({
        let state = Arc::clone(&state);
        let id = id.clone();
        async move {
            acp_prompt(
                State(state),
                Path(id),
                axum::http::HeaderMap::new(),
                prompt_req("lgtm"),
            )
            .await
            .into_response()
        }
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), waits.recv())
            .await
            .expect("worker readiness reached")
            .expect("worker wait observation"),
        id
    );

    let inst_lock = state.instance_lock(&id).await;
    let acquired = tokio::time::timeout(Duration::from_secs(2), inst_lock.lock()).await;
    assert!(
        acquired.is_ok(),
        "acp_prompt must not hold instance_lock while it waits for the worker"
    );
    drop(acquired);

    drop(reservation);
    let response = tokio::time::timeout(Duration::from_secs(30), handler)
        .await
        .expect("handler must finish once the reservation drops")
        .expect("handler task must not panic");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!published(&state, &id, |e| matches!(
        e,
        Event::UserPromptSent { .. }
    )));
    assert_eq!(
        state.instances.read().await[0].pending_initial_turn,
        Some(seeded.clone()),
        "a prompt refused before publication must keep the pending initial turn (#5253)"
    );
    assert_eq!(persisted_pending_turn(&state, &id).await, Some(seeded));
}

/// #5253: a prompt that dispatch queues supersedes a pending continuation only once
/// the enqueue succeeds; a rejected one leaves it in place.
#[tokio::test]
#[serial_test::serial]
async fn a_rejected_enqueue_keeps_the_pending_turn_and_an_accepted_one_clears_it() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "sess-5253-enqueue",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            let _active_request = live.start_prompt("actual active input").await;
            state
                .session_service
                .set_pending_initial_turn(
                    &id,
                    "queued before the park".to_owned(),
                    Vec::new(),
                    crate::daemon::PromptOrigin::Unknown,
                )
                .await;
            let seeded = persisted_pending_turn(&state, &id)
                .await
                .expect("continuation stored");
            let oversized = "x".repeat(300 * 1024);
            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.clone()),
                axum::http::HeaderMap::new(),
                prompt_req(&oversized),
            )
            .await
            .into_response();
            assert!(response.status().is_client_error(), "{}", response.status());
            assert_eq!(
                state.instances.read().await[0].pending_initial_turn,
                Some(seeded.clone())
            );
            assert_eq!(persisted_pending_turn(&state, &id).await, Some(seeded));
            crate::session::update_config(|config| config.sandbox.required = true).unwrap();
            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.clone()),
                axum::http::HeaderMap::new(),
                prompt_req("follow up"),
            )
            .await
            .into_response();
            assert!(response.status().is_success(), "{}", response.status());
            assert_eq!(
                state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .len(),
                1
            );
            assert!(state.instances.read().await[0]
                .pending_initial_turn
                .is_none());
            // One durable write: queue row and continuation removal remain inseparable.
            let profile = state.instances.read().await[0].source_profile.clone();
            let on_disk = crate::server::test_support::load_instances_from_disk_for_test(&profile)
                .into_iter()
                .find(|row| row.id == id)
                .expect("the session row must be on disk");
            assert_eq!(on_disk.queued_prompts.len(), 1);
            assert_eq!(on_disk.queued_prompts[0].text, "follow up");
            assert!(on_disk.pending_initial_turn.is_none());

            use crate::server::api::queue::{queue_enqueue, EnqueueRequest};
            use crate::server::api::scheduled_prompts::scheduled_prompts_update;
            let enqueued = queue_enqueue(
                State(state.clone()),
                Path(id.clone()),
                dashboard_headers(),
                Ok(Json(
                    serde_json::from_value::<EnqueueRequest>(
                        serde_json::json!({"id": "explicit", "text": "later"}),
                    )
                    .unwrap(),
                )),
            )
            .await
            .into_response();
            assert_eq!(enqueued.status(), StatusCode::OK);
            let scheduled = scheduled_prompts_update(
                State(state.clone()),
                Path(id),
                Json(
                    serde_json::from_value(serde_json::json!({
                        "action": "create", "id": "saved", "text": "later", "due_at": null,
                    }))
                    .unwrap(),
                ),
            )
            .await
            .into_response();
            assert_eq!(scheduled.status(), StatusCode::OK);
            live.client.shutdown().await.unwrap();
        })
    })
    .await;
}

/// An unavailable host cannot take new intent, displace the continuation, or publish a card.
#[tokio::test]
#[serial_test::serial]
async fn sandbox_policy_does_not_consume_pending_prompt_intent() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-sandbox-5253";
    let state = structured_state(id, true).await;
    state
        .session_service
        .set_pending_initial_turn(
            id,
            "queued before the park".to_owned(),
            Vec::new(),
            crate::daemon::PromptOrigin::Unknown,
        )
        .await;
    let seeded = persisted_pending_turn(&state, id)
        .await
        .expect("continuation stored");
    for (config, code) in [
        ("[sandbox]\nrequired = true\n", "sandbox_required"),
        ("not toml", "sandbox_config_unreadable"),
    ] {
        std::fs::write(crate::session::config::config_path().unwrap(), config).unwrap();
        let response = acp_prompt(
            State(state.clone()),
            Path(id.to_owned()),
            dashboard_headers(),
            prompt_req("follow up"),
        )
        .await
        .into_response();
        let diff = acp_prompt_diff_comments(
            State(state.clone()),
            Path(id.to_owned()),
            diff_req("review this"),
        )
        .await
        .into_response();
        for response in [response, diff] {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(response.headers()[crate::daemon::ERROR_CODE_HEADER], code);
        }
        assert!(state
            .session_service
            .queued_prompts_snapshot(id)
            .await
            .is_empty());
        assert_eq!(
            persisted_pending_turn(&state, id).await,
            Some(seeded.clone())
        );
        assert!(!published(&state, id, |event| matches!(
            event,
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
        )));
    }
}

/// A Stop pressed right after Enter must wait out the prompt submission rather
/// than reach the agent before the prompt it names.
#[tokio::test]
async fn cancel_waits_for_an_in_flight_prompt_submission() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-order".to_string();
    let state = structured_state(&id, false).await;
    let submission = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
        .expect("seeded session must admit a submission");
    let mut claims = state.session_service.watch_submission_claims();

    let cancel = {
        let state = Arc::clone(&state);
        let id = id.clone();
        async move {
            acp_cancel(State(state), Path(id), axum::body::Bytes::new())
                .await
                .into_response()
        }
    };
    tokio::pin!(cancel);
    assert!(futures_util::poll!(&mut cancel).is_pending());
    assert_eq!(claims.try_recv().expect("contender reached claim"), id);

    drop(submission);
    tokio::time::timeout(Duration::from_secs(10), cancel)
        .await
        .expect("cancel must finish once the guard drops");
}

/// A session whose log holds a running turn that began at seq 2.
async fn state_with_live_turn(id: &str) -> Arc<AppState> {
    state_with_turn(id, 1, 7).await
}

async fn state_with_turn(id: &str, generation: u64, ordinal: u64) -> Arc<AppState> {
    let state = structured_state(id, false).await;
    seed_turn(&state, id, generation, ordinal);
    state
}

fn seed_turn(state: &AppState, id: &str, generation: u64, ordinal: u64) {
    crate::acp::event_store::test_support::record_projection(
        &state.acp_event_store,
        id,
        1,
        [
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: "go".into(),
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
            },
            Event::TurnStarted {
                generation,
                ordinal,
            },
        ],
    );
}

async fn json_body(response: Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn if_turn_seq(seq: u64) -> axum::body::Bytes {
    serde_json::to_vec(&serde_json::json!({ "if_turn_seq": seq }))
        .unwrap()
        .into()
}

/// A cancel or stop naming a turn that is not the live one is a 409
/// `stale_target` that reaches nothing: no worker is asked and no event lands.
#[tokio::test]
async fn conditional_cancel_and_stop_refuse_a_turn_that_is_not_live() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stale-target".to_string();
    let state = state_with_live_turn(&id).await;
    let before = state.acp_event_store.highest_seq(&id).unwrap();
    let pending_restart = state
        .acp_supervisor
        .try_begin_restart_with_reason(&id)
        .await
        .expect("claim the restart lane");
    let responses = [
        acp_cancel(State(state.clone()), Path(id.clone()), if_turn_seq(1))
            .await
            .into_response(),
        acp_cancel_turn(State(state.clone()), Path((id.clone(), 1)))
            .await
            .into_response(),
        crate::server::api::stop_session(State(state.clone()), Path(id.clone()), if_turn_seq(1))
            .await
            .into_response(),
        shutdown_acp(
            State(state.clone()),
            Path(id.clone()),
            axum::extract::Query(super::TurnCondition {
                if_turn_seq: Some(1),
            }),
        )
        .await
        .into_response(),
    ];
    for response in responses {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            crate::daemon::ApiErrorCode::StaleTarget.as_str()
        );
        let body = json_body(response).await;
        assert_eq!(body["error"], "stale_target");
        assert_eq!(body["turn_seq"], 2);
        assert_eq!(body["highest_seq"], before);
    }
    assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), before);
    assert!(!published(&state, &id, |e| matches!(
        e,
        Event::CancelRequested { .. }
    )));
    assert!(
        !pending_restart.cancellation().is_cancelled(),
        "a stale stop leaves a pending restart alone"
    );
}

/// A conditional stop queued for the submission guard has not claimed its turn,
/// so a named cancel of that turn is not answered `cancelling` by a stop that
/// may yet be refused, and the refused stop restores the phase it found.
#[tokio::test]
async fn a_conditional_stop_claims_its_turn_only_under_the_submission_guard() {
    use crate::acp::acp_client::CancelClaim;
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-claim-order".to_string();
    let state = structured_state(&id, false).await;
    state.acp_supervisor.test_insert_worker(&id).await;
    bind_turn_fixture(&state, &id).await;
    let turns = state.acp_supervisor.test_turns(&id).await;
    let live = turns.begin_for_test();
    state
        .acp_event_store
        .record_at(
            &id,
            1,
            &Event::TurnStarted {
                generation: live.generation,
                ordinal: live.ordinal,
            },
            crate::time::Timestamp::now().as_millis(),
        )
        .unwrap();
    let submission = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
        .expect("seeded session must admit a submission");
    let mut claims = state.session_service.watch_submission_claims();

    let stop = tokio::spawn(shutdown_acp(
        State(state.clone()),
        Path(id.clone()),
        axum::extract::Query(super::TurnCondition {
            if_turn_seq: Some(1),
        }),
    ));
    let reached = tokio::time::timeout(Duration::from_secs(10), claims.recv())
        .await
        .expect("the stop reaches the submission claim");
    assert_eq!(reached.as_deref(), Some(id.as_str()));
    // The cancel that holds the guard is not shadowed by the queued stop.
    assert_eq!(turns.begin_cancel(Some(live)), CancelClaim::Proceed);
    drop(submission);

    // The fake worker has no lease, so the capture refuses the stop.
    let response = tokio::time::timeout(Duration::from_secs(10), stop)
        .await
        .expect("the stop finishes once the guard drops")
        .unwrap()
        .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        turns.is_cancelling(live),
        "a refused stop restores the phase the cancel left, not Stopping"
    );
}

/// A turn the claim accepts but the captured worker does not own is refused at
/// the capture, and the stop has cancelled no pending restart by then.
#[tokio::test]
async fn a_conditional_stop_refused_at_the_worker_capture_cancels_nothing() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-capture".to_string();
    let state = structured_state(&id, false).await;
    state.acp_supervisor.test_insert_worker(&id).await;
    bind_turn_fixture(&state, &id).await;
    let turns = state.acp_supervisor.test_turns(&id).await;
    let live = turns.begin_for_test();
    state
        .acp_event_store
        .record_at(
            &id,
            1,
            &Event::TurnStarted {
                generation: live.generation,
                ordinal: live.ordinal,
            },
            crate::time::Timestamp::now().as_millis(),
        )
        .unwrap();
    let pending_restart = state
        .acp_supervisor
        .try_begin_restart_with_reason(&id)
        .await
        .expect("claim the restart lane");

    // The claim holds, but the fake worker has no lease, so the capture refuses.
    let response = shutdown_acp(
        State(state.clone()),
        Path(id.clone()),
        axum::extract::Query(super::TurnCondition {
            if_turn_seq: Some(1),
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::StaleTarget.as_str()
    );
    assert!(
        !pending_restart.cancellation().is_cancelled(),
        "a stop refused at the capture leaves a pending restart alone"
    );
}

/// A named cancel whose runner write fails is a retryable 503, never the 409
/// that says the turn is gone: the turn is still live.
#[tokio::test]
async fn a_named_cancel_whose_runner_write_fails_is_a_503_not_a_stale_target() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-cancel-write-fails".to_string();
    let state = established_prompt_state(&id).await;
    state
        .acp_supervisor
        .test_insert_worker_cancel_write_fails(&state.instances.read().await[0])
        .await;
    let live = state.acp_supervisor.test_turns(&id).await.begin_for_test();
    seed_turn(&state, &id, live.generation, live.ordinal);
    let responses = [
        acp_cancel(State(state.clone()), Path(id.clone()), if_turn_seq(2))
            .await
            .into_response(),
        acp_cancel_turn(State(state.clone()), Path((id.clone(), 2)))
            .await
            .into_response(),
    ];
    for response in responses {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&body).starts_with("worker_not_ready"),
            "{body:?}"
        );
    }
}

/// A misspelled condition is refused, never downgraded to an unconditional
/// cancel or stop of whichever turn is live.
#[tokio::test]
async fn a_misspelled_turn_condition_is_refused_and_leaves_the_turn_live() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-misspelled-condition".to_string();
    let state = state_with_live_turn(&id).await;
    let before = state.acp_event_store.highest_seq(&id).unwrap();
    let body = || axum::body::Bytes::from_static(br#"{"ifTurnSeq":2}"#);
    let responses = [
        acp_cancel(State(state.clone()), Path(id.clone()), body())
            .await
            .into_response(),
        crate::server::api::stop_session(State(state.clone()), Path(id.clone()), body())
            .await
            .into_response(),
    ];
    for response in responses {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let uri: axum::http::Uri = "/acp?ifTurnSeq=2".parse().unwrap();
    assert!(axum::extract::Query::<super::TurnCondition>::try_from_uri(&uri).is_err());
    assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), before);
    assert_eq!(
        state
            .session_service
            .fold_control_state(&id)
            .await
            .unwrap()
            .turn_seq,
        Some(2)
    );
}

/// #4081 review: `no_revive` must refuse a prompt to a fully stopped worker
/// (`WorkerDown`) rather than queue it, since queuing still hands the prompt
/// off once something else revives the worker. An idle-dormant session is
/// refused without waking it. Neither refusal may discard a pending initial
/// turn on the way.
#[tokio::test]
async fn no_revive_refuses_a_stopped_or_dormant_worker_without_side_effects() {
    for dormant in [false, true] {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = format!("sess-no-revive-dormant-{dormant}");
        let state = structured_state(&id, false).await;
        {
            let mut instances = state.instances.write().await;
            if dormant {
                instances[0].mark_idle_dormant();
            }
            instances[0].pending_initial_turn = Some(crate::session::PendingInitialTurn {
                text: "queued before the park".to_string(),
                attachments: Vec::new(),
                synthesized: true,
                error: None,
                error_code: None,
                id: String::new(),
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
            });
        }
        seed_native_row(&state).await;

        let response = acp_prompt(
            State(Arc::clone(&state)),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            no_revive_prompt_req("hello"),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT, "dormant={dormant}");
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(crate::daemon::ApiErrorCode::NoRevive),
            "dormant={dormant}"
        );
        let inst = state.instances.read().await[0].clone();
        assert!(
            inst.pending_initial_turn.is_some(),
            "dormant={dormant}: no_revive refusal must not clear the pending initial turn"
        );
        if dormant {
            assert!(
                inst.last_accessed_at.is_none(),
                "no_revive must refuse before the wake touches the session"
            );
            assert!(inst.is_idle_dormant());
        }
        assert!(state
            .session_service
            .queued_prompts_snapshot(&id)
            .await
            .is_empty());
        assert!(!published(&state, &id, |e| matches!(
            e,
            Event::UserPromptSent { .. }
        )));
    }
}

/// #3688 and the armed park: a prompt or review on a rate-limit park drives a
/// resume instead of queueing or refusing, so the prompt is the recovery the
/// user reaches for rather than RESUME NOW, which re-sends the rate-limited
/// turn before theirs can go. Each start is forced: one refused on the
/// still-live limit re-parks without a startup error, which would bury the
/// park, and any other failure reports one. The park stands either way until
/// a turn lands. No reservation is held: one would make `is_running` true and
/// skip the park probe.
#[tokio::test]
#[serial_test::serial]
async fn turn_on_a_park_attaches_the_retained_actor_then_delivers_only_new_explicit_input() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            for diff_comments in [false, true] {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    if diff_comments {
                        "quota-explicit-review"
                    } else {
                        "quota-explicit-text"
                    },
                    "claude",
                    None,
                )
                .await;
                live.park("old interrupted input must not replay").await;
                let id = live.id().to_owned();
                let original = live
                    .state
                    .acp_supervisor
                    .current_native_availability(&id)
                    .await
                    .unwrap()
                    .owner;
                let frontier = live.state.acp_event_store.highest_seq(&id).unwrap();
                live.client = scope
                    .reconcile_after(live.client, |state, id| async move {
                        let response = if diff_comments {
                            acp_prompt_diff_comments(
                                State(state),
                                Path(id),
                                diff_req("please address these"),
                            )
                            .await
                            .into_response()
                        } else {
                            acp_prompt(
                                State(state),
                                Path(id),
                                axum::http::HeaderMap::new(),
                                prompt_req("a distinct new input"),
                            )
                            .await
                            .into_response()
                        };
                        assert_eq!(response.status(), StatusCode::ACCEPTED);
                    })
                    .await;
                live.client.ready().await;
                live.state = live.client.app_state();
                let request = live.next_prompt().await;
                assert_eq!(request["params"]["sessionId"], live.sid);
                let expected = if diff_comments {
                    "please address these"
                } else {
                    "a distinct new input"
                };
                assert_eq!(request["params"]["prompt"][0]["text"], expected);
                let events = live
                    .state
                    .acp_event_store
                    .replay_from(&id, frontier)
                    .unwrap();
                assert!(!events.iter().any(|stored| matches!(
                    stored.event.as_ref(),
                    Event::RateLimitAutoResumed { .. }
                )));
                assert!(live
                    .state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .is_empty());
                assert_eq!(
                    live.state
                        .acp_supervisor
                        .current_native_availability(&id)
                        .await
                        .unwrap()
                        .owner,
                    original
                );
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/new")
                        .count(),
                    1
                );
                assert!(!live
                    .native
                    .requests()
                    .iter()
                    .any(|method| method == "session/load"));
                live.finish_prompt(&request, None).await;
            }
        })
    })
    .await;
}

/// #4081 review: a prompt into either park dispatches `Sent` (see
/// `turn_on_a_park_resumes_instead_of_queueing`), so `no_revive` is enforced
/// by `send_turn`'s resume decision. The refusal must start no worker and
/// leave the park, the queue, and a pending initial turn as they were.
#[tokio::test]
#[serial_test::serial]
async fn no_revive_preserves_workerless_parked_or_active_work_without_side_effects() {
    use crate::acp::event_store::ControlKnowledge::Known;
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            for parked in [false, true] {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    if parked {
                        "no-revive-park"
                    } else {
                        "no-revive-active"
                    },
                    "claude",
                    None,
                )
                .await;
                let active = live.start_prompt("original governed work").await;
                if parked {
                    live.finish_prompt(&active, Some("rate_limit")).await;
                }
                let id = live.id().to_owned();
                live.state
                    .session_service
                    .set_pending_initial_turn(
                        &id,
                        "existing continuation".into(),
                        Vec::new(),
                        crate::daemon::PromptOrigin::Unknown,
                    )
                    .await;
                let native_methods = live.native.requests();
                live.client = scope
                    .reconcile_after(live.client, |state, id| async move {
                        let before = state.acp_event_store.highest_seq(&id).unwrap();
                        let budget = state
                            .acp_event_store
                            .rate_limit_redelivery_streak(&id)
                            .unwrap();
                        assert_eq!(
                            state.acp_event_store.has_in_flight_main_turn(&id).unwrap(),
                            Known(!parked)
                        );
                        let response = acp_prompt(
                            State(state.clone()),
                            Path(id.clone()),
                            axum::http::HeaderMap::new(),
                            no_revive_prompt_req("must refuse"),
                        )
                        .await
                        .into_response();
                        assert_eq!(response.status(), StatusCode::CONFLICT);
                        assert_eq!(state.acp_event_store.highest_seq(&id).unwrap(), before);
                        assert_eq!(
                            state
                                .acp_event_store
                                .rate_limit_redelivery_streak(&id)
                                .unwrap(),
                            budget
                        );
                        assert!(state
                            .session_service
                            .queued_prompts_snapshot(&id)
                            .await
                            .is_empty());
                        assert_eq!(
                            persisted_pending_turn(&state, &id).await.unwrap().text,
                            "existing continuation"
                        );
                        crate::server::acp_reconciler::ensure_rate_limit_worker(
                            &state,
                            &id,
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                            true,
                        )
                        .await
                        .unwrap();
                    })
                    .await;
                live.client.ready().await;
                live.state = live.client.app_state();
                assert_eq!(live.native.requests(), native_methods);
                if !parked {
                    live.finish_prompt(&active, None).await;
                }
            }
        })
    })
    .await;
}

/// #3621: a direct prompt parks while a drain owns the session, and the drain
/// that follows leaves its row queued behind the turn the prompt started.
#[tokio::test]
#[serial_test::serial]
async fn a_direct_prompt_and_the_queue_drain_cannot_both_own_the_same_turn() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-direct-race",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    &id,
                    "q1".into(),
                    "queued follow-up".into(),
                    vec![],
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .expect("session exists");

            let drain_owns_it = state.session_service.prompt_submission(&id).await;
            let mut claims = state.session_service.watch_submission_claims();
            let handler = {
                let state = Arc::clone(&state);
                let id = id.clone();
                async move {
                    acp_prompt(
                        State(state),
                        Path(id),
                        axum::http::HeaderMap::new(),
                        prompt_req("typed mid-delivery"),
                    )
                    .await
                    .into_response()
                }
            };
            tokio::pin!(handler);
            assert!(futures_util::poll!(&mut handler).is_pending());
            assert_eq!(claims.try_recv().expect("contender reached claim"), id);

            drop(drain_owns_it);
            let response = tokio::time::timeout(Duration::from_secs(30), handler)
                .await
                .expect("the handler must finish once the drain releases the session");
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let request = live.next_prompt().await;
            assert_eq!(request["params"]["prompt"][0]["text"], "typed mid-delivery");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !state
                    .session_service
                    .fold_control_state(&id)
                    .await
                    .unwrap()
                    .turn_active
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the actual Native admission owns the canonical turn before draining");

            state.session_service.drain_queued_prompts_once(&id).await;
            assert_eq!(
                state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .len(),
                1
            );
            assert_eq!(
                live.native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            live.finish_prompt(&request, None).await;
        })
    })
    .await;
}

async fn request_queue_interaction(
    live: &mut crate::server::test_support::ManagedControlSession,
    kind: &str,
) -> crate::acp::approvals::Nonce {
    let (method, params) = if kind == "approval" {
        (
            "session/request_permission",
            serde_json::json!({
                "sessionId": live.sid,
                "toolCall": {"toolCallId": "pending-tool", "title": "Wait for user"},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
            }),
        )
    } else {
        (
            "elicitation/create",
            serde_json::json!({
                "mode": "form", "sessionId": live.sid, "message": "Choose",
                "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string"}}}
            }),
        )
    };
    live.native
        .send(serde_json::json!({
            "jsonrpc": "2.0", "id": "queue-interaction", "method": method, "params": params,
        }))
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match live
                .client
                .next_event()
                .await
                .expect("actual callback reaches the daemon")
            {
                Event::ApprovalRequested { approval } if kind == "approval" => {
                    return approval.nonce
                }
                Event::ElicitationRequested { elicitation } if kind == "elicitation" => {
                    return elicitation.nonce
                }
                _ => {}
            }
        }
    })
    .await
    .expect("actual Original nonce is published")
}

#[tokio::test]
#[serial_test::serial]
async fn queued_explicit_work_follows_a_failed_prompt_but_not_a_failed_runtime() {
    use crate::server::managed::with_managed;
    for (runtime_loss, interaction, late) in [
        (false, None, false),
        (false, Some("approval"), false),
        (false, Some("elicitation"), false),
        (false, Some("approval"), true),
        (false, Some("elicitation"), true),
        (true, None, false),
    ] {
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "queue-after-failure",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                let first = live.start_prompt("first explicit request").await;
                let second = acp_prompt(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::http::HeaderMap::new(),
                    prompt_req("second explicit request"),
                )
                .await
                .into_response();
                assert_eq!(second.status(), StatusCode::ACCEPTED);
                assert_eq!(
                    state
                        .session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .len(),
                    1
                );
                let interaction_nonce = if !late {
                    if let Some(kind) = interaction {
                        Some(request_queue_interaction(&mut live, kind).await)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _runtime_pause = if runtime_loss {
                    Some(live.client.pause_drain().await)
                } else {
                    None
                };
                if runtime_loss {
                    live.native.close_stdout().await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            if state
                                .session_service
                                .prompt_native_unavailability(&id)
                                .await
                                .unwrap()
                                .is_some()
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("physical Native EOF refuses queued delivery");
                } else {
                    live.finish_prompt(&first, Some("prompt_failed")).await;
                    if let Some(kind) = interaction {
                        let nonce = if late {
                            request_queue_interaction(&mut live, kind).await
                        } else {
                            interaction_nonce.unwrap()
                        };
                        if kind == "approval" {
                            state
                                .acp_supervisor
                                .resolve_permission(
                                    &id,
                                    nonce,
                                    crate::acp::approvals::ApprovalDecision::Allow,
                                    Some("allow".into()),
                                )
                                .await
                                .unwrap();
                        } else {
                            state
                                .acp_supervisor
                                .resolve_elicitation(
                                    &id,
                                    nonce,
                                    crate::acp::elicitations::ElicitationResolution::Decline,
                                )
                                .await
                                .unwrap();
                        }
                        let reply =
                            tokio::time::timeout(Duration::from_secs(10), live.native.reply())
                                .await
                                .expect("actual pending callback settles");
                        assert_eq!(reply["id"], "queue-interaction");
                    }
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let control =
                                state.session_service.fold_control_state(&id).await.unwrap();
                            assert!(!control.turn_active);
                            assert!(control.connection_ready);
                            assert!(control.connection_unavailable.is_none());
                            if control.pending_approvals.is_empty()
                                && control.pending_elicitations.is_empty()
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("settled Original callbacks cannot strand explicit queued work");
                }
                state
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .status = crate::session::Status::Error;
                state.session_service.drain_queued_prompts_once(&id).await;
                if !runtime_loss {
                    let next = live.next_prompt().await;
                    assert_eq!(
                        next["params"]["prompt"][0]["text"],
                        "second explicit request"
                    );
                    live.finish_prompt(&next, None).await;
                }
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/prompt")
                        .count(),
                    if runtime_loss { 1 } else { 2 },
                );
                assert_eq!(
                    state
                        .session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .len(),
                    usize::from(runtime_loss),
                );
                let prompts: Vec<_> = state
                    .acp_event_store
                    .replay_from(&id, 0)
                    .unwrap()
                    .into_iter()
                    .filter_map(|stored| match Arc::unwrap_or_clone(stored.event) {
                        Event::UserPromptSent {
                            text, synthesized, ..
                        } => {
                            assert!(!synthesized, "failed work is not redelivered");
                            Some(text)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    prompts,
                    if runtime_loss {
                        vec!["first explicit request"]
                    } else {
                        vec!["first explicit request", "second explicit request"]
                    }
                );
            })
        })
        .await;
    }
}

#[tokio::test]
async fn recovery_retry_refusal_exposes_its_code_without_publishing() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-recovery-retry-refused";
    let state = structured_state(id, true).await;
    let before = state.acp_event_store.highest_seq(id).unwrap();
    let Json(mut request) = send_now_req("do not send", "queued-prompt").unwrap();
    request.recovery_expected = Some("old-recovery".into());

    let response = acp_prompt(
        State(state.clone()),
        Path(id.to_owned()),
        dashboard_headers(),
        Ok(Json(request)),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        "recovery_retry_refused"
    );
    let body = json_body(response).await;
    assert_eq!(body["error"], "recovery_retry_refused");
    assert_eq!(state.acp_event_store.highest_seq(id).unwrap(), before);
}

/// #3649: a review that loses the guard to a turn-starting submission is
/// refused, with nothing sent or published.
#[tokio::test]
#[serial_test::serial]
async fn diff_comments_refuse_to_open_a_turn_another_submission_started() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-diff-race",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();

            let winner = state.session_service.prompt_submission(&id).await;
            let mut claims = state.session_service.watch_submission_claims();
            let handler = {
                let state = Arc::clone(&state);
                let id = id.clone();
                async move {
                    acp_prompt_diff_comments(State(state), Path(id), diff_req("review this"))
                        .await
                        .into_response()
                }
            };
            tokio::pin!(handler);
            assert!(futures_util::poll!(&mut handler).is_pending());
            assert_eq!(claims.try_recv().expect("contender reached claim"), id);

            state
                .session_service
                .send_turn(
                    &SessionCaller::User,
                    &id,
                    SendTurnRequest {
                        origin_session: None,
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        resume_reservation: None,
                        text: "the winning turn",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                        no_revive: false,
                    },
                )
                .await
                .unwrap_or_else(|error| panic!("winning Native input refused: {error}"));
            let winning_prompt = live.next_prompt().await;
            assert_eq!(
                winning_prompt["params"]["prompt"][0]["text"],
                "the winning turn"
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .unwrap()
                        .turn_active
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("actual Native admission durably opens the winning turn");
            let methods_before = live.native.requests();
            drop(winner);

            let response = tokio::time::timeout(Duration::from_secs(10), handler)
                .await
                .expect("the handler must finish once the winner releases the session");
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(live.native.requests(), methods_before);
            assert!(!published(&state, &id, |e| matches!(
                e,
                Event::UserDiffCommentsPrompt { .. }
            )));
            assert!(state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .is_empty());
            live.finish_prompt(&winning_prompt, None).await;
        })
    })
    .await;
}

/// The pending continuation as it stands on disk, which the in-memory slot can
/// disagree with. Reads the profile the writer resolved, and fails rather than
/// returning `None` when the row is missing.
async fn persisted_pending_turn(
    state: &AppState,
    id: &str,
) -> Option<crate::session::PendingInitialTurn> {
    let profile = state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == id)
        .expect("seeded session")
        .source_profile
        .clone();
    crate::server::test_support::load_instances_from_disk_for_test(&profile)
        .into_iter()
        .find(|i| i.id == id)
        .expect("the session row must be on disk, or this assertion is vacuous")
        .pending_initial_turn
}

/// #4092: a manual prompt may not slip between a rate-limit continuation's
/// store read and its installation. The producer holds the session's
/// submission authority across that window, so B is provably serialized
/// behind it rather than overtaking it and being overwritten.
#[tokio::test]
#[serial_test::serial]
async fn a_manual_prompt_cannot_overtake_a_continuation_install() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "continuation-install-race",
                "claude",
                None,
            )
            .await;
            live.park("interrupted prompt A").await;
            let state = live.state.clone();
            let id = live.id().to_owned();
            state
                .session_service
                .set_pending_initial_turn(
                    &id,
                    "probe".into(),
                    Vec::new(),
                    crate::daemon::PromptOrigin::Unknown,
                )
                .await;
            assert_eq!(
                persisted_pending_turn(&state, &id).await.unwrap().text,
                "probe"
            );
            state.session_service.clear_pending_initial_turn(&id).await;
            assert!(persisted_pending_turn(&state, &id).await.is_none());
            let mut barrier = state.session_service.arm_install_barrier();
            let mut claims = state.session_service.watch_submission_claims();
            let producer_state = state.clone();
            let producer_id = id.clone();
            let producer = scope.spawn_helper(async move {
                let submission = producer_state
                    .session_service
                    .try_prompt_submission(&producer_id)
                    .await
                    .expect("continuation producer owns the real session exclusion");
                let outcome = crate::server::acp_reconciler::install_rate_limit_continuation(
                    &producer_state,
                    &producer_id,
                    &submission,
                )
                .await
                .expect("known interrupted input remains available");
                assert!(matches!(
                    outcome,
                    crate::server::acp_reconciler::ContinuationOutcome::Installed
                ));
            });
            let (read_id, release) = tokio::time::timeout(Duration::from_secs(10), barrier.recv())
                .await
                .unwrap()
                .unwrap();
            let release = scope.hold_release(release);
            assert_eq!(read_id, id);
            assert!(persisted_pending_turn(&state, &id).await.is_none());
            let prompt = acp_prompt(
                State(state.clone()),
                Path(id.clone()),
                axum::http::HeaderMap::new(),
                prompt_req("manual prompt B"),
            );
            tokio::pin!(prompt);
            assert!(futures_util::poll!(&mut prompt).is_pending());
            assert_eq!(claims.try_recv().unwrap(), id);
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut prompt)
                .await
                .is_err());
            assert!(release.release());
            producer.await.unwrap();
            let response = tokio::time::timeout(Duration::from_secs(10), prompt)
                .await
                .unwrap()
                .into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let request = live.next_prompt().await;
            assert_eq!(request["params"]["prompt"][0]["text"], "manual prompt B");
            assert!(persisted_pending_turn(&state, &id).await.is_none());
            live.finish_prompt(&request, None).await;
        })
    })
    .await;
}

/// Send now on a queued plugin message keeps the sender the server stored, and the
/// row is consumed exactly once.
#[tokio::test]
#[serial_test::serial]
async fn sending_a_queued_plugin_row_now_keeps_its_stored_sender() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-plugin-sender",
                "claude",
                None,
            )
            .await;
            let owned_id = live.id().to_owned();
            let id = owned_id.as_str();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    id,
                    "q1".into(),
                    "PR #7 was merged".into(),
                    vec![],
                    None,
                    crate::server::session_service::QueueSender {
                        session: None,
                        plugin: Some("cron".into()),
                        origin: crate::daemon::PromptOrigin::Plugin,
                    },
                )
                .await
                .expect("session exists");

            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                send_now_req("PR #7 was merged", "q1"),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert!(published(&state, id, |e| matches!(
                e,
                Event::UserPromptSent { origin_plugin: Some(p), .. } if p == "cron"
            )));
            tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
                .await
                .unwrap();
            assert!(state
                .session_service
                .queued_prompts_snapshot(id)
                .await
                .is_empty());

            let again = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                send_now_req("PR #7 was merged", "q1"),
            )
            .await
            .into_response();
            assert_eq!(again.status(), StatusCode::CONFLICT);
            let request = live.next_prompt().await;
            assert_eq!(request["params"]["prompt"][0]["text"], "PR #7 was merged");
            live.finish_prompt(&request, None).await;
        })
    })
    .await;
}

async fn state_with_queued_plugin_row(id: &str, idle: bool) -> Arc<AppState> {
    let state = structured_state(id, idle).await;
    state
        .session_service
        .enqueue_prompt(
            id,
            "q1".into(),
            "PR #7 was merged".into(),
            vec![],
            None,
            crate::server::session_service::QueueSender {
                plugin: Some("cron".into()),
                session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
        )
        .await
        .expect("session exists");
    state
}

/// A send naming a row must carry that row's text, so a 202 never covers text the daemon
/// does not hold (a queue edit racing Send now).
#[tokio::test]
#[serial_test::serial]
async fn send_now_refuses_text_that_differs_from_a_user_row_too() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let live = crate::server::test_support::managed_control_session(
                scope,
                "queue-user-stale",
                "claude",
                None,
            )
            .await;
            let owned_id = live.id().to_owned();
            let id = owned_id.as_str();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    id,
                    "q1".into(),
                    "stored".into(),
                    vec![],
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .expect("session exists");

            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                send_now_req("edited elsewhere", "q1"),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(body_text(response)
                .await
                .starts_with("queued_prompt_changed"));
            assert!(!published(&state, id, |e| matches!(
                e,
                Event::UserPromptSent { .. }
            )));
            let queue = state.session_service.queued_prompts_snapshot(id).await;
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].text, "stored");
        })
    })
    .await;
}

/// A published prompt opens a turn that only the agent ends, so a prompt whose file cannot be
/// saved is refused before that. A reset saves none, because the agent never gets it.
#[tokio::test]
#[serial_test::serial]
async fn a_prompt_is_published_once_its_file_is_saved() {
    use crate::server::managed::with_managed;
    use crate::session::attached_files::AttachmentRoot;
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        return; // root saves in a folder without permissions
    }
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "attached-file",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            let row = state.instances.read().await[0].clone();
            let project = std::path::Path::new(&row.project_path);
            let files = project.join(".aoe-attachments");
            std::fs::create_dir(&files).unwrap();
            let set_mode = |mode| {
                std::fs::set_permissions(&files, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let recorded = || {
                let store = crate::session::Storage::open_unwatched(&row.source_profile).unwrap();
                let rows = store.load().unwrap();
                let row = rows.into_iter().find(|stored| stored.id == id);
                row.unwrap().attachment_roots
            };
            let send = async |text: &str| {
                let mut request = prompt_req(text).unwrap();
                request
                    .attachments
                    .push(crate::acp::protocol::PromptAttachmentUpload {
                        kind: crate::daemon::PromptAttachmentKind::Resource,
                        mime_type: "application/zip".into(),
                        data: "Y2VsbHM=".into(),
                        name: Some("cells.zip".into()),
                    });
                let (session, headers) = (Path(id.clone()), axum::http::HeaderMap::new());
                let sent = acp_prompt(State(state.clone()), session, headers, Ok(request)).await;
                sent.into_response().status()
            };

            set_mode(0);
            assert_eq!(send("read this").await, StatusCode::CONFLICT);
            assert!(!published(&state, &id, |event| matches!(
                event,
                Event::UserPromptSent { .. }
            )));
            assert_eq!(send("/clear").await, StatusCode::ACCEPTED);
            // Deleting the Session fails when it can't read a folder that is recorded.
            assert!(recorded().is_empty());
            set_mode(0o700);
            assert_eq!(send("read this").await, StatusCode::ACCEPTED);
            let request = live.next_prompt().await;
            let saved = files.join("1/cells.zip");
            let uri = format!("file://{}", saved.display());
            assert_eq!(request["params"]["prompt"][1]["uri"], uri);
            assert_eq!(std::fs::read(&saved).unwrap(), b"cells");
            live.finish_prompt(&request, None).await;
            let mut root = AttachmentRoot::new(project).unwrap();
            let created = files.join("1").metadata().unwrap().created().ok();
            root.numbers = [(1, created)].into();
            let drain = || tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain());
            drain().await.unwrap();
            assert_eq!(recorded(), [root.clone()]);

            // An agent that is gone gets no prompt, and sending it again saves the file again.
            let (arrived, release) = state.session_service.arm_native_prompt_send_gate();
            let lost = async {
                arrived.await.unwrap();
                // Or the worker can be gone before the prompt finds out, which is a 404.
                let pause = live.client.pause_drain().await;
                live.native.close_stdout().await;
                while state
                    .session_service
                    .prompt_native_unavailability(&id)
                    .await
                    .unwrap()
                    .is_none()
                {
                    tokio::task::yield_now().await;
                }
                release.send(()).unwrap();
                pause
            };
            let (status, _pause) = tokio::time::timeout(Duration::from_secs(20), async {
                tokio::join!(send("read this"), lost)
            })
            .await
            .unwrap();
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(!files.join("2").exists());
            // Another Session can get that number, so it is not this one's.
            drain().await.unwrap();
            assert_eq!(recorded(), [root]);
        })
    })
    .await;
}

/// What a new agent takes inline isn't known before it is ready.
#[tokio::test]
#[serial_test::serial]
async fn a_first_prompt_with_a_file_waits_for_the_agent() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let mut live = PendingInitialSession::new(scope, "first-file").await;
            let (service, id) = (live.state.session_service.clone(), live.client.id.clone());
            let file = crate::acp::event_store::AttachmentBlob {
                id: "att-1".into(),
                kind: crate::daemon::PromptAttachmentKind::Resource,
                mime_type: "application/zip".into(),
                name: Some("cells.zip".into()),
                data: b"cells".to_vec(),
            };
            let turn = crate::server::session_service::SendTurnRequest {
                resume_reservation: None,
                resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                text: "read this",
                attachments: &[file],
                woke_idle_dormant: false,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Dashboard,
                origin_session: None,
                no_revive: false,
            };
            let sending = service.send_turn(&SessionCaller::User, &id, turn);
            let (sent, ()) = tokio::join!(sending, live.release_new());
            sent.unwrap_or_else(|error| panic!("the first prompt was refused: {error}"));
            let prompt = live.next_request("session/prompt").await;
            let uri = prompt["params"]["prompt"][1]["uri"].as_str().unwrap();
            assert!(uri.ends_with("/.aoe-attachments/1/cells.zip"), "{uri}");
            live.finish(&prompt).await;
        })
    })
    .await;
}

fn shot_ref() -> crate::daemon::PromptAttachmentRef {
    crate::daemon::PromptAttachmentRef {
        id: "att-1".into(),
        kind: crate::daemon::PromptAttachmentKind::Image,
        mime_type: "image/png".into(),
        name: Some("shot.png".into()),
        size: 6,
    }
}

/// #5253: a repost of a queued row that cannot be persisted leaves the row and the bytes it
/// pointed at as they were, whether the repost carried new attachments or none.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_repost_keeps_the_rows_attachment_bytes() {
    use crate::acp::event_store::AttachmentBlob;
    use std::os::unix::fs::PermissionsExt;
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-5253-bytes";
    let state = structured_state(id, true).await;
    state
        .session_service
        .enqueue_prompt(
            id,
            "q1".into(),
            "caption".into(),
            vec![shot_ref()],
            None,
            crate::server::session_service::QueueSender::default(),
        )
        .await
        .unwrap();
    assert!(state.acp_event_store.record_pending_attachment(
        id,
        "q1",
        &AttachmentBlob {
            id: "att-1".into(),
            kind: crate::daemon::PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: Some("shot.png".into()),
            data: b"stored".to_vec(),
        },
    ));
    let profile = state.instances.read().await[0].source_profile.clone();
    crate::server::test_support::seed_instances_on_disk_for_test(
        &profile,
        vec![state.instances.read().await[0].clone()],
    );
    let dir = crate::session::Storage::new_unwatched(&profile)
        .expect("storage")
        .sessions_path()
        .parent()
        .expect("sessions dir")
        .to_path_buf();
    let original = std::fs::metadata(&dir).unwrap().permissions();
    let replacement = AttachmentBlob {
        id: "att-2".into(),
        kind: crate::daemon::PromptAttachmentKind::Image,
        mime_type: "image/png".into(),
        name: None,
        data: b"newer".to_vec(),
    };
    for blobs in [vec![replacement], Vec::new()] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = super::super::super::queue::buffer_and_enqueue(
            &state,
            id,
            super::super::super::queue::QueuedPrompt {
                prompt_id: "q1",
                text: "caption".to_string(),
                blobs: &blobs,
                origin_device: None,
                origin_plugin: None,
                origin_session: None,
                admission: QueueAdmission::Dispatch,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
        )
        .await;
        std::fs::set_permissions(&dir, original.clone()).unwrap();
        assert!(result.is_err(), "the failed write must be reported");
        let rows = state.session_service.queued_prompts_snapshot(id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].attachments, vec![shot_ref()]);
        let stored = state
            .acp_event_store
            .load_pending_attachments_for_ref(id, "q1");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "att-1");
        assert_eq!(stored[0].data, b"stored".to_vec());
    }
}

/// Send now delivers the bytes the daemon stored for the row. Request attachments, even a
/// valid different one of the same count, never replace them.
#[tokio::test]
#[serial_test::serial]
async fn send_now_delivers_the_rows_stored_attachments_not_the_requests() {
    use crate::server::managed::with_managed;
    use base64::Engine;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-attachments",
                "claude",
                None,
            )
            .await;
            let owned_id = live.id().to_owned();
            let id = owned_id.as_str();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    id,
                    "q1".into(),
                    "caption".into(),
                    vec![shot_ref()],
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .unwrap();
            assert!(state.acp_event_store.record_pending_attachment(
                id,
                "q1",
                &crate::acp::event_store::AttachmentBlob {
                    id: "att-1".into(),
                    kind: crate::daemon::PromptAttachmentKind::Image,
                    mime_type: "image/png".into(),
                    name: Some("shot.png".into()),
                    data: b"stored".to_vec(),
                },
            ));

            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                Ok(Json(PromptRequest {
                    text: "caption".into(),
                    attachments: vec![crate::acp::protocol::PromptAttachmentUpload {
                        kind: crate::daemon::PromptAttachmentKind::Image,
                        mime_type: "image/png".into(),
                        data: base64::engine::general_purpose::STANDARD.encode(b"swapped-bytes"),
                        name: Some("other.png".into()),
                    }],
                    prompt_id: None,
                    no_revive: false,
                    queued_prompt_id: Some("q1".into()),
                    recovery_expected: None,
                })),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let sent = state
                .acp_event_store
                .replay_from(id, 0)
                .unwrap()
                .into_iter()
                .find_map(|stored| match Arc::unwrap_or_clone(stored.event) {
                    Event::UserPromptSent { attachments, .. } => Some(attachments),
                    _ => None,
                })
                .expect("prompt published");
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].name.as_deref(), Some("shot.png"));
            assert_eq!(sent[0].size, 6);
            tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
                .await
                .unwrap();
            assert!(state
                .session_service
                .queued_prompts_snapshot(id)
                .await
                .is_empty());
            let request = live.next_prompt().await;
            assert_eq!(
                request["params"]["prompt"][1]["data"],
                base64::engine::general_purpose::STANDARD.encode(b"stored"),
            );
            live.finish_prompt(&request, None).await;
        })
    })
    .await;
}

/// A row whose bytes are gone cannot be sent as if it never had attachments.
#[tokio::test]
#[serial_test::serial]
async fn send_now_keeps_a_row_whose_attachment_bytes_are_gone() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let live = crate::server::test_support::managed_control_session(
                scope,
                "queue-attachment-expired",
                "claude",
                None,
            )
            .await;
            let owned_id = live.id().to_owned();
            let id = owned_id.as_str();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    id,
                    "q1".into(),
                    "caption".into(),
                    vec![shot_ref()],
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .unwrap();

            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                send_now_req("caption", "q1"),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(body_text(response)
                .await
                .starts_with("queued_attachments_missing"));
            assert!(!published(&state, id, |e| matches!(
                e,
                Event::UserPromptSent { .. }
            )));
            assert_eq!(
                state.session_service.queued_prompts_snapshot(id).await[0]
                    .attachments
                    .len(),
                1
            );
        })
    })
    .await;
}

/// A refused send leaves the row for a retry instead of losing it.
#[tokio::test]
async fn a_refused_send_now_keeps_the_queued_row() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now-refused";
    let state = state_with_queued_plugin_row(id, false).await;
    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.to_string()),
        axum::http::HeaderMap::new(),
        Ok(Json(PromptRequest {
            text: "PR #7 was merged".into(),
            attachments: Vec::new(),
            prompt_id: None,
            no_revive: true,
            queued_prompt_id: Some("q1".into()),
            recovery_expected: None,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let queue = state.session_service.queued_prompts_snapshot(id).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].origin_plugin.as_deref(), Some("cron"));
}

/// A busy agent parks the send again: the same row stays, with its sender, and no copy is made.
#[tokio::test]
#[serial_test::serial]
async fn send_now_behind_a_busy_agent_keeps_the_one_queued_row() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-send-now-busy",
                "claude",
                None,
            )
            .await;
            let owned_id = live.id().to_owned();
            let id = owned_id.as_str();
            let state = live.state.clone();
            state
                .session_service
                .enqueue_prompt(
                    id,
                    "q1".into(),
                    "PR #7 was merged".into(),
                    vec![],
                    None,
                    crate::server::session_service::QueueSender {
                        session: None,
                        plugin: Some("cron".into()),
                        origin: crate::daemon::PromptOrigin::Plugin,
                    },
                )
                .await
                .unwrap();
            let active = live.start_prompt("the user's turn").await;

            let response = acp_prompt(
                State(Arc::clone(&state)),
                Path(id.to_string()),
                axum::http::HeaderMap::new(),
                send_now_req("PR #7 was merged", "q1"),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let queue = state.session_service.queued_prompts_snapshot(id).await;
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].id, "q1");
            assert_eq!(queue[0].origin_plugin.as_deref(), Some("cron"));
            assert_eq!(
                live.native
                    .requests()
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            live.finish_prompt(&active, None).await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn native_loss_and_legacy_refusal_precede_prompt_touch_queue_or_launch() {
    use crate::process::worker_registry::{self, WorkerRecord};
    {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "sess-legacy-owner";
        let (state, launches) = failing_start_state(id, false).await;
        {
            let mut rows = state.instances.write().await;
            rows[0].mark_idle_dormant();
            rows[0].snoozed_until =
                Some(crate::time::Timestamp::now() + crate::time::Duration::seconds(259_200));
            rows[0].pending_initial_turn = Some(crate::session::PendingInitialTurn {
                text: "existing continuation".into(),
                attachments: Vec::new(),
                synthesized: true,
                error: None,
                error_code: None,
                id: crate::session::PendingInitialTurn::fresh_id(),
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
            });
        }
        seed_native_row(&state).await;
        state
            .session_service
            .enqueue_prompt(
                id,
                "retained".into(),
                "existing queued intent".into(),
                vec![],
                None,
                crate::server::session_service::QueueSender::default(),
            )
            .await
            .unwrap();
        state.instances.write().await[0]
            .last_error
            .set("retained operation diagnostic");
        let socket = worker_registry::socket_path_for(id).unwrap();
        let mut record = WorkerRecord::new(
            id.into(),
            std::process::id(),
            socket.clone(),
            "retained-agent".into(),
            "claude".into(),
            std::env::temp_dir(),
            None,
            vec![],
            vec![],
            Some("retained-native".into()),
            Some("default".into()),
        )
        .with_generation(41);
        record.control_protocol_version = None;
        worker_registry::save(&record).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(
            crate::process::worker::control_socket_sibling(&socket),
        )
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        let before = serde_json::to_value(&state.instances.read().await[0]).unwrap();
        let bytes = std::fs::read(worker_registry::record_path(id).unwrap()).unwrap();
        let queue_before =
            serde_json::to_value(state.session_service.queued_prompts_snapshot(id).await).unwrap();
        for diff_comments in [false, true] {
            let response = if diff_comments {
                acp_prompt_diff_comments(
                    State(state.clone()),
                    Path(id.into()),
                    diff_req("must not wake"),
                )
                .await
                .into_response()
            } else {
                acp_prompt(
                    State(state.clone()),
                    Path(id.into()),
                    axum::http::HeaderMap::new(),
                    prompt_req("must not wake"),
                )
                .await
                .into_response()
            };
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                serde_json::to_value(&state.instances.read().await[0]).unwrap(),
                before
            );
            assert_eq!(
                serde_json::to_value(state.session_service.queued_prompts_snapshot(id).await)
                    .unwrap(),
                queue_before
            );
            assert_eq!(
                state.instances.read().await[0].last_error.as_deref(),
                Some("retained operation diagnostic")
            );
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(
                std::fs::read(worker_registry::record_path(id).unwrap()).unwrap(),
                bytes
            );
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert!(!published(&state, id, |event| matches!(
                event,
                Event::UserPromptSent { .. } | Event::AgentStartupError { .. }
            )));
        }
        state.session_service.wake_dormant_for_queue_drain(id).await;
        state.session_service.drain_pending_initial_turn(id).await;
        assert_eq!(
            serde_json::to_value(&state.instances.read().await[0]).unwrap(),
            before
        );
        assert_eq!(
            state.instances.read().await[0].last_error.as_deref(),
            Some("retained operation diagnostic")
        );
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!published(&state, id, |event| matches!(
            event,
            Event::UserPromptSent { .. }
        )));
    }
    use crate::server::managed::with_managed;
    Box::pin(with_managed(|scope| {
        Box::pin(async move {
            let live = crate::server::test_support::managed_control_session(
                scope,
                "refused-native-loss",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            state
                .session_service
                .set_pending_initial_turn(
                    &id,
                    "existing continuation".into(),
                    vec![],
                    crate::daemon::PromptOrigin::Unknown,
                )
                .await;
            state
                .session_service
                .enqueue_prompt(
                    &id,
                    "retained".into(),
                    "existing queued intent".into(),
                    vec![],
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .status
                        == crate::session::Status::Idle
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("actual assignment reaches the status mirror before the refusal window");
            let original_lease = state
                .acp_supervisor
                .current_lease(&id)
                .expect("the original Native owns the running lease before EOF");
            let mut completion = original_lease.test_child_wait_completed();
            let _pause = live.client.pause_drain().await;
            let row = {
                let mut rows = state.instances.write().await;
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.mark_idle_dormant();
                row.snoozed_until =
                    Some(crate::time::Timestamp::now() + crate::time::Duration::days(3));
                row.last_error
                    .set("retained operation diagnostic".to_owned());
                row.clone()
            };
            crate::session::Storage::open_unwatched(&row.source_profile)
                .unwrap()
                .update(|rows, _| {
                    *rows.iter_mut().find(|saved| saved.id == id).unwrap() = row.clone();
                    Ok(())
                })
                .unwrap();
            live.native.close_stdout().await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .session_service
                        .prompt_native_unavailability(&id)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("actual Native EOF is qualified before any gesture");
            let settled = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let result = *completion.borrow_and_update();
                    if result.is_some() {
                        break result;
                    }
                    completion
                        .changed()
                        .await
                        .expect("the original Child wait publishes its outcome");
                }
            })
            .await
            .expect("the original Child wait completes before the refusal window");
            assert_eq!(
                settled,
                Some(true),
                "the original Child was actually waited"
            );
            let registry = crate::process::worker_registry::record_path(&id).unwrap();
            assert_eq!(
                std::fs::read(&registry).unwrap_err().kind(),
                std::io::ErrorKind::NotFound,
                "the original runner retires its record before any gesture"
            );
            assert!(state
                .session_service
                .prompt_native_unavailability(&id)
                .await
                .unwrap()
                .is_some());
            let before = serde_json::to_value(&row).unwrap();
            let storage = crate::session::Storage::open_unwatched(&row.source_profile).unwrap();
            let disk_before = std::fs::read(storage.sessions_path()).unwrap();
            let methods_before = live.native.requests();
            let frontier = state.acp_event_store.highest_seq(&id).unwrap();
            for diff_comments in [false, true] {
                let response = if diff_comments {
                    acp_prompt_diff_comments(
                        State(state.clone()),
                        Path(id.clone()),
                        diff_req("must not wake"),
                    )
                    .await
                    .into_response()
                } else {
                    acp_prompt(
                        State(state.clone()),
                        Path(id.clone()),
                        axum::http::HeaderMap::new(),
                        prompt_req("must not wake"),
                    )
                    .await
                    .into_response()
                };
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(
                    serde_json::to_value(
                        state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                    )
                    .unwrap(),
                    before,
                );
                assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), disk_before);
                assert_eq!(
                    std::fs::read(&registry).unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                );
                assert_eq!(live.native.requests(), methods_before);
            }
            state
                .session_service
                .wake_dormant_for_queue_drain(&id)
                .await;
            state.session_service.drain_pending_initial_turn(&id).await;
            assert_eq!(
                serde_json::to_value(
                    state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                )
                .unwrap(),
                before,
            );
            assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), disk_before);
            assert_eq!(
                std::fs::read(&registry).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            assert_eq!(live.native.requests(), methods_before);
            assert!(!state
                .acp_event_store
                .replay_from(&id, frontier)
                .unwrap()
                .iter()
                .any(|stored| matches!(
                    stored.event.as_ref(),
                    Event::UserPromptSent { .. } | Event::AgentStartupError { .. }
                )));
        })
    }))
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn current_owned_native_receipt_needs_no_historical_ready_and_refreshes_before_fold() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "current-native",
                "claude",
                None,
            )
            .await;
            let session_id = live.id().to_owned();
            let id = session_id.as_str();
            let state = live.state.clone();
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            // Remove retained readiness history, not the physically established Current source.
            state
                .acp_event_store
                .test_conn()
                .execute("DELETE FROM acp_events WHERE session_id = ?1", [id])
                .unwrap();
            state.acp_control_cache.forget(id);
            assert!(state.acp_event_store.replay_from(id, 0).unwrap().is_empty());
            for _ in 0..2 {
                let folded = state.session_service.fold_control_state(id).await.unwrap();
                assert!(folded.connection_ready && folded.connection_unavailable.is_none());
                assert!(
                    state
                        .session_service
                        .native_control_projection(
                            id,
                            folded.native_availability,
                            folded.native_control_seq
                        )
                        .await
                        .ready
                );
            }
            let current = state
                .acp_supervisor
                .current_native_availability(id)
                .await
                .unwrap();
            let failure = Event::PromptRuntimeError {
                message: "unpersisted diagnostic".into(),
                evidence: None,
                native_subject: None,
            };
            state
                .session_service
                .acp_control_cache
                .record_failed_observation(
                    id,
                    1,
                    Some(crate::acp::state::NativeEventSubject::channel(
                        current.scope.context,
                        current.owner,
                        &failure,
                    )),
                );
            let failed = state.session_service.fold_control_state(id).await.unwrap();
            assert!(failed.connection_ready && !failed.turn_active);
            assert_eq!(failed.sidebar_status(), crate::session::Status::Error);
            assert!(
                state.acp_event_store.replay_from(id, 0).unwrap().is_empty(),
                "failed-append semantics need no fabricated durable event or duplicate message"
            );
            let accepted = live.start_prompt("next explicit accepted intent").await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .session_service
                        .fold_control_state(id)
                        .await
                        .unwrap()
                        .turn_active
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the old append-error hint cannot override a newer accepted main turn");
            live.finish_prompt(&accepted, None).await;
            let carried = state
                .acp_supervisor
                .current_native_availability(id)
                .await
                .unwrap();
            let _pause = live.client.pause_drain().await;
            live.native.close_stdout().await;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .session_service
                        .prompt_native_unavailability(id)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("physical EOF is latched before the public drain event");
            let projection = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match state.session_service.acp_control_cache.native_projection(
                        id,
                        None,
                        0,
                        Some((
                            row.source_profile.clone(),
                            row.created_at,
                            row.lifecycle_generation,
                        )),
                        Some(carried.clone()),
                        crate::acp::control_cache::PromptWakeEvidence {
                            known: false,
                            constructing: None,
                        },
                    ) {
                        Ok((projection, _expected)) => {
                            assert!(!projection.ready, "latched loss cannot become Ready");
                            if projection.unavailable.is_some() {
                                break projection;
                            }
                        }
                        Err(wait) => assert!(wait.settle().await),
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the captured source qualifies its actual EOF after contention");
            assert!(!projection.ready);
            assert_eq!(
                projection.unavailable.unwrap().cause,
                crate::acp::state::AcpConnectionCause::StdoutEof
            );
            let folded = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let folded = state.session_service.fold_control_state(id).await.unwrap();
                    assert!(
                        !folded.connection_ready,
                        "a warm fold cannot heal loss before its public event"
                    );
                    if folded.connection_unavailable.is_some() {
                        break folded;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the warm fold qualifies the same actual EOF");
            assert_eq!(
                folded.connection_unavailable.unwrap().cause,
                crate::acp::state::AcpConnectionCause::StdoutEof
            );
        })
    })
    .await;
}

#[tokio::test]
async fn readable_known_worker_down_keeps_explicit_queue_admission_without_native_health() {
    let _home = crate::session::test_support::isolate_app_dir();
    let id = "sess-known-worker-down";
    let state = structured_state(id, true).await;
    let projection = state
        .session_service
        .native_control_projection(id, None, 0)
        .await;
    assert!(!projection.ready && projection.unavailable.is_none());
    assert!(projection.prompt_wake_eligible);
    let response = acp_prompt(
        State(state.clone()),
        Path(id.into()),
        axum::http::HeaderMap::new(),
        prompt_req("explicit queued intent"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        state.session_service.queued_prompts_snapshot(id).await[0].text,
        "explicit queued intent"
    );
    assert!(!published(&state, id, |event| matches!(
        event,
        Event::UserPromptSent { .. } | Event::AgentStartupError { .. }
    )));
    let _starting = state.acp_supervisor.test_hold_starting(id);
    let starting = state
        .session_service
        .native_control_projection(id, None, 0)
        .await;
    assert!(
        starting.prompt_wake_eligible && !starting.ready,
        "an existing initial-start claim admits intent without claiming native health"
    );
    let before = serde_json::to_value(&state.instances.read().await[0]).unwrap();
    let path = crate::process::worker_registry::record_path(id).unwrap();
    crate::session::atomic_write(&path, b"privateTokenMarker malformed registry").unwrap();
    let projection = state
        .session_service
        .native_control_projection(id, None, 0)
        .await;
    assert!(!projection.ready && !projection.prompt_wake_eligible);
    assert_eq!(
        projection.unavailable.unwrap().cause,
        crate::acp::state::AcpConnectionCause::OwnershipUnconfirmed
    );
    let response = acp_prompt(
        State(state.clone()),
        Path(id.into()),
        axum::http::HeaderMap::new(),
        prompt_req("must not become known absence"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        serde_json::to_value(&state.instances.read().await[0]).unwrap(),
        before
    );
    assert_eq!(
        state
            .session_service
            .queued_prompts_snapshot(id)
            .await
            .len(),
        1
    );
    assert_eq!(
        std::fs::read(path).unwrap(),
        b"privateTokenMarker malformed registry"
    );
    let public = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!std::str::from_utf8(&public)
        .unwrap()
        .contains("privateTokenMarker"));
}

#[tokio::test]
#[serial_test::serial]
async fn native_loss_after_publication_consumes_pending_but_preserves_named_queue_intent() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            for text in ["explicit next request", "/clear"] {
                let live = crate::server::test_support::managed_control_session(
                    scope,
                    if text == "/clear" {
                        "late-loss-reset"
                    } else {
                        "late-loss-prompt"
                    },
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                state
                    .session_service
                    .set_pending_initial_turn(
                        &id,
                        "existing governed continuation".into(),
                        vec![],
                        crate::daemon::PromptOrigin::Unknown,
                    )
                    .await;
                let methods_before = live.native.requests();
                state
                    .session_service
                    .enqueue_prompt(
                        &id,
                        "retained".into(),
                        text.into(),
                        vec![],
                        None,
                        crate::server::session_service::QueueSender::default(),
                    )
                    .await
                    .unwrap();
                let _current = state
                    .acp_supervisor
                    .current_native_availability(&id)
                    .await
                    .expect("the captured Native actor remains installed");
                assert!(
                    state
                        .session_service
                        .native_control_projection(&id, None, 0)
                        .await
                        .ready
                );
                let (arrived, release) = state.session_service.arm_native_prompt_send_gate();
                let request = tokio::spawn({
                    let state = state.clone();
                    let id = id.clone();
                    async move {
                        acp_prompt(
                            State(state),
                            Path(id),
                            axum::http::HeaderMap::new(),
                            send_now_req(text, "retained"),
                        )
                        .await
                        .into_response()
                    }
                });
                tokio::time::timeout(Duration::from_secs(5), arrived)
                    .await
                    .unwrap()
                    .unwrap();
                let _pause = live.client.pause_drain().await;
                live.native.close_stdout().await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if state
                            .session_service
                            .prompt_native_unavailability(&id)
                            .await
                            .unwrap()
                            .is_some()
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("physical EOF crosses the final precheck before forwarding");
                release.send(()).unwrap();
                let response = tokio::time::timeout(Duration::from_secs(5), request)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT, "{text}");
                assert_eq!(
                    response.headers()[crate::daemon::ERROR_CODE_HEADER],
                    "acp_connection_unavailable",
                );
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "acp_connection_unavailable");
                assert_eq!(
                    body["message"],
                    "The connection to the agent is unavailable. Your message is still queued.",
                );
                assert_eq!(body["disposition"], "unavailable");
                assert_eq!(body["unavailability"]["cause"], "stdout_eof");
                assert!(
                    persisted_pending_turn(&state, &id).await.is_none(),
                    "the published request supersedes the pending initial turn"
                );
                assert_eq!(
                    state
                        .acp_event_store
                        .replay_from(&id, 0)
                        .unwrap()
                        .iter()
                        .filter(|stored| matches!(stored.event.as_ref(),
                            Event::UserPromptSent { text: published, .. } if published == text))
                        .count(),
                    1,
                    "qualified refusal must not hide or replay the admitted publication"
                );
                assert_eq!(
                    state
                        .session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .len(),
                    1
                );
                assert_eq!(
                    live.native.requests(),
                    methods_before,
                    "no native prompt/reset after loss"
                );
                assert_eq!(
                    state
                        .instances
                        .read()
                        .await
                        .iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .acp_session_id
                        .as_deref(),
                    Some(live.sid.as_str())
                );
            }
        })
    })
    .await;
}

#[tokio::test]
async fn builtin_new_commands_establish_and_select_a_new_native_conversation() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            for agent in ["opencode", "omp", "kimi"] {
                let project = scope.tempdir();
                let mut new_count = 0;
                let (config, peer) = scope.native_peer(
                    project.path().into(),
                    agent,
                    agent,
                    move |request| {
                        let id = request.get("id")?;
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({
                                "protocolVersion": 1, "agentCapabilities": {}
                            }),
                            "session/new" => {
                                new_count += 1;
                                serde_json::json!({"sessionId": format!("conversation-{new_count}")})
                            }
                            "session/prompt" => {
                                serde_json::json!({"stopReason": "end_turn"})
                            }
                            method => panic!("unexpected Native request: {method}"),
                        };
                        Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    },
                );
                let managed = scope.spawn(config, format!("slash-new-{agent}")).await.unwrap();
                managed.ready().await;
                let state = scope.state.clone();
                let response = acp_prompt(
                    State(state.clone()),
                    Path(managed.id.clone()),
                    axum::http::HeaderMap::new(),
                    prompt_req("/new"),
                )
                .await
                .into_response();
                assert_eq!(
                    response.status(),
                    StatusCode::ACCEPTED,
                    "{agent}: {}",
                    body_text(response).await
                );
                assert_eq!(peer.requests(), ["initialize", "session/new", "session/new"]);
                let row = crate::session::Storage::new_unwatched("test")
                    .unwrap()
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == managed.id)
                    .unwrap();
                assert_eq!(row.acp_session_id.as_deref(), Some("conversation-2"), "{agent}");
                managed.stop_and_forget().await;
            }
        })
    })
    .await;
}

/// Queued receipts have no transcript sequence; sent/steered receipts identify their durable row.
#[tokio::test]
async fn queue_receipt_does_not_admit_a_second_prompt_to_a_held_native_turn() {
    use crate::server::managed::with_managed;

    with_managed(|scope| {
        Box::pin(async move {
            let project = scope.tempdir();
            let sid = uuid::Uuid::new_v4().to_string();
            let (observed, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let mut native_prompts = 0;
            let (config, _peer) = scope.native_peer(project.path().into(), "codex", "codex", move |request| {
                let id = request.get("id")?;
                match request["method"].as_str()? {
                    "initialize" => Some(serde_json::json!({
                        "jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":1,"agentCapabilities":{}
                        }
                    })),
                    "session/new" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":sid}})),
                    "session/prompt" => {
                        assert_eq!(native_prompts, 0, "queued input reached the held Native turn");
                        native_prompts += 1;
                        observed.send("prompt").unwrap();
                        None
                    }
                    other => panic!("unexpected native request: {other}"),
                }
            });
            let managed = scope.spawn(config, "queue-receipt").await.unwrap();
            managed.ready().await;
            let state = scope.state.clone();
            let id = managed.id.clone();
            let earlier = acp_prompt(State(state.clone()), Path(id.clone()), axum::http::HeaderMap::new(), prompt_req("an earlier turn")).await.into_response();
            assert_eq!(earlier.status(), StatusCode::ACCEPTED);
            assert_eq!(tokio::time::timeout(Duration::from_secs(10), requests.recv()).await.unwrap(), Some("prompt"));
            tokio::time::timeout(Duration::from_secs(10), async {
                while !state.session_service.fold_control_state(&id).await.unwrap().turn_active { tokio::task::yield_now().await; }
            }).await.unwrap();
            let response = acp_prompt(State(state.clone()), Path(id.clone()), axum::http::HeaderMap::new(), prompt_req("the new prompt")).await.into_response();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
            assert_eq!(body["disposition"], "queued");
            let recorded = state.acp_event_store.replay_from(&id, 0).unwrap().into_iter().find_map(|stored| {
                matches!(stored.event.as_ref(), Event::UserPromptSent { text, .. } if text == "the new prompt").then_some(stored.seq)
            });
            assert!(body.get("seq").is_none());
            assert!(body["queued_id"].is_string());
            assert_eq!(recorded, None);
            assert!(matches!(requests.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
            managed.stop_and_forget().await;
        })
    }).await;
}

/// #5401: a queue drain publishes the first row's id as `prompt_id` and the
/// rest as `merged_prompt_ids`, so the web client settles every optimistic row.
#[tokio::test]
async fn queue_drain_publishes_row_ids_as_prompt_and_merged_ids() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "queue-drain-ids",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            for (row, text) in [("q1", "first"), ("q2", "second")] {
                state
                    .session_service
                    .enqueue_prompt(
                        &id,
                        row.into(),
                        text.into(),
                        vec![],
                        None,
                        crate::server::session_service::QueueSender::default(),
                    )
                    .await
                    .expect("the actual original's session exists");
            }
            state.session_service.drain_queued_prompts_once(&id).await;
            let request = live.next_prompt().await;
            assert!(published(&state, &id, |event| matches!(
                event, Event::UserPromptSent { prompt_id: Some(id), merged_prompt_ids, .. }
                    if id == "q1" && merged_prompt_ids == &["q2".to_string()]
            )));
            live.finish_prompt(&request, None).await;
        })
    })
    .await;
}

/// Settles a durable stop fence for `id`, as `aoe acp stop` leaves it.
fn settle_stop_fence(id: &str) {
    use crate::process::worker_registry::{self, WorkerRecord};
    let record = WorkerRecord::new(
        id.into(),
        std::process::id(),
        worker_registry::socket_path_for(id).unwrap(),
        "aoe-agent".into(),
        "aoe-agent".into(),
        std::path::PathBuf::from("/tmp"),
        None,
        vec![],
        vec![],
        None,
        None,
    );
    worker_registry::save(&record).unwrap();
    worker_registry::request_stop(&record).unwrap();
    worker_registry::retire_selected(&record).unwrap();
    assert!(worker_registry::stop_requested(id));
}

fn dashboard_headers() -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        crate::daemon::PromptOrigin::HEADER,
        axum::http::HeaderValue::from_static("dashboard"),
    );
    headers
}

/// A prompt typed into a stop-fenced session starts it (explicit resume) instead of
/// parking behind the fence; a `no_revive` sender still parks.
#[tokio::test]
#[serial_test::serial]
async fn user_prompt_to_a_stop_fenced_session_wakes_it() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-fence-wake".to_string();
    let (state, launches) = failing_start_state(&id, false).await;
    settle_stop_fence(&id);
    // The detached start holds a `SessionService` clone until it ends.
    let refs_at_rest = Arc::strong_count(&state.session_service);

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        dashboard_headers(),
        prompt_req("wake up"),
    )
    .await
    .into_response();
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(&state.session_service) > refs_at_rest {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the detached start never finished");

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!crate::process::worker_registry::stop_requested(&id));
    assert!(state
        .session_service
        .queued_prompts_snapshot(&id)
        .await
        .is_empty());
}

/// A stop written after the prompt's promotion decision is newer than the intent that
/// decision observed: the resume is refused and the newer stop stays in force.
#[tokio::test]
#[serial_test::serial]
async fn stop_newer_than_the_observed_one_refuses_the_prompt_start() {
    use crate::process::worker_registry::{self, ResumeAuthority};

    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-fence-newer-stop".to_string();
    let (state, launches) = failing_start_state(&id, false).await;
    settle_stop_fence(&id);
    let observed = worker_registry::stop_intent(&id).unwrap();
    worker_registry::admit_resume(&id, ResumeAuthority::Explicit, &observed).unwrap();
    settle_stop_fence(&id);
    let newer = worker_registry::stop_intent(&id).unwrap();
    assert_ne!(observed, newer);

    let result = state
        .session_service
        .send_turn_observing(
            &SessionCaller::User,
            &id,
            SendTurnRequest {
                origin_session: None,
                resume_authority: ResumeAuthority::Explicit,
                text: "wake up",
                attachments: &[],
                woke_idle_dormant: false,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Unknown,
                no_revive: false,
                resume_reservation: None,
            },
            Some(observed),
            None,
            None,
        )
        .await;

    assert!(matches!(
        result,
        Err(SendTurnError::ResumeFailed(
            crate::acp::supervisor::SupervisorError::StopSuperseded(_)
        ))
    ));
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(worker_registry::stop_intent(&id).unwrap(), newer);
    assert!(state
        .session_service
        .queued_prompts_snapshot(&id)
        .await
        .is_empty());
}

/// An unreadable stop intent keeps fencing: the resume is refused with a non-retryable
/// 409 (the same path as a newer stop winning), nothing launches or queues, and the file
/// is left for the operator.
#[tokio::test]
#[serial_test::serial]
async fn stop_fence_unreadable_intent_refuses_the_prompt_start() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-fence-unreadable".to_string();
    let (state, launches) = failing_start_state(&id, false).await;
    settle_stop_fence(&id);
    let stop_file = crate::process::worker_registry::workers_dir()
        .unwrap()
        .join(format!("{id}.stop"));
    std::fs::write(&stop_file, b"\xff not json").unwrap();

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        dashboard_headers(),
        prompt_req("wake up"),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::ResumeFailed)
    );
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(stop_file.exists());
    assert!(state
        .session_service
        .queued_prompts_snapshot(&id)
        .await
        .is_empty());
}

/// Sends a prompt whose start is admitted and blocks in the launcher, lands a stop while
/// it is blocked, then fails the launch. `fenced` starts from a stop fence; otherwise the
/// session is idle-dormant with no stop in force.
async fn prompt_with_stop_landing_during_launch(
    id: &str,
    fenced: bool,
    headers: axum::http::HeaderMap,
) -> (Arc<AppState>, Response) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let launcher: crate::acp::supervisor::Launcher = {
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        Arc::new(move |_config, _session_id| {
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Err::<crate::acp::acp_client::AcpClient, _>(AcpError::Spawn(
                    "launch cancelled by a stop".into(),
                ))
            })
        })
    };
    let mut inst = structured_instance(id, false);
    if !fenced {
        inst.mark_idle_dormant();
    }
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(vec![inst], launcher);
    seed_native_row(&state).await;
    if fenced {
        settle_stop_fence(id);
    }

    let mut prompt = tokio::spawn({
        let (state, id) = (Arc::clone(&state), id.to_string());
        async move {
            acp_prompt(State(state), Path(id), headers, prompt_req("wake up"))
                .await
                .into_response()
        }
    });
    tokio::select! {
        result = &mut prompt => {
            let response = result.expect("prompt task failed before launch");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            panic!("prompt returned before launch: {status} {}", String::from_utf8_lossy(&body));
        }
        result = tokio::time::timeout(Duration::from_secs(10), entered.notified()) => {
            result.expect("the admitted start never reached the launcher");
        }
    }
    // The launch is released as soon as the stop has begun, without waiting for it to
    // finish: the prompt must already see the stop.
    let stop = tokio::spawn({
        let (state, id) = (Arc::clone(&state), id.to_string());
        async move {
            state
                .acp_supervisor
                .begin_stop_request(&id, "user_stopped", None, false)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.acp_supervisor.launch_cancelling_stops(id) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stop request never began");
    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(10), prompt)
        .await
        .expect("the prompt never answered")
        .unwrap();
    let stop = stop.await.unwrap();
    drop(stop);
    (state, response)
}

/// A stop that cancels the launch after admission (the start was admitted, the worker
/// never installs) refuses the prompt with the same 409 as a stop caught at admission,
/// so a client does not queue it behind a stop the user just asked for.
#[tokio::test]
#[serial_test::serial]
async fn stop_cancelling_the_launch_after_admission_refuses_the_prompt() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-fence-cancelled-launch";
    let (state, response) =
        prompt_with_stop_landing_during_launch(id, true, dashboard_headers()).await;

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::ResumeFailed)
    );
    assert!(state
        .session_service
        .queued_prompts_snapshot(id)
        .await
        .is_empty());
}

/// A foreground prompt that arrives while a stop is still in flight is refused as
/// stop-fenced, even though no durable stop exists yet and the stop counted before the
/// prompt took its baseline.
#[tokio::test]
#[serial_test::serial]
async fn prompt_entering_while_stop_is_in_flight_refuses_the_prompt() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-in-flight-at-entry";
    let launcher: crate::acp::supervisor::Launcher = Arc::new(|_config, _session_id| {
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(AcpError::Spawn("never launched".into()))
        })
    });
    let mut inst = structured_instance(id, false);
    inst.mark_idle_dormant();
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(vec![inst], launcher);
    seed_native_row(&state).await;
    let _stop = state
        .acp_supervisor
        .begin_stop_request(id, "user_stopped", None, false)
        .await;

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.to_string()),
        dashboard_headers(),
        prompt_req("wake up"),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::ResumeFailed)
    );
}

/// A prompt without a foreground origin (MCP, plugin, automated) parks behind the fence.
#[tokio::test]
#[serial_test::serial]
async fn non_foreground_prompt_to_a_stop_fenced_session_stays_queued() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-stop-fence-unknown-origin".to_string();
    let (state, launches) = failing_start_state(&id, false).await;
    settle_stop_fence(&id);

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        prompt_req("automated"),
    )
    .await
    .into_response();

    assert!(response.status().is_success(), "{}", response.status());
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(crate::process::worker_registry::stop_requested(&id));
    let queued = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "automated");
}

#[tokio::test]
async fn explicit_queue_does_not_authorize_send_after_a_refused_load() {
    use crate::acp::establishment::{
        EstablishmentBlockReason, EstablishmentRefusal, EstablishmentTarget,
    };
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};

    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-refused-load-queue";
    let mut row = structured_instance(id, true);
    row.mark_idle_dormant();
    let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
    let attempt = row.arm_acp_establishment(&storage, None).unwrap();
    assert!(matches!(attempt.target, EstablishmentTarget::Load { .. }));
    row.block_acp_establishment(&storage, &attempt, EstablishmentBlockReason::Rejected)
        .unwrap();
    let saved_authority = row.acp_establishment.clone();
    let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;

    let response = queue_enqueue(
        State(state.clone()),
        Path(id.into()),
        dashboard_headers(),
        Ok(Json(EnqueueRequest {
            id: "kept".into(),
            text: "follow-up".into(),
            origin_device: None,
            attachments: vec![],
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);

    for request in [prompt_req("new turn"), send_now_req("follow-up", "kept")] {
        let response = acp_prompt(
            State(state.clone()),
            Path(id.into()),
            dashboard_headers(),
            request,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            body_text(response).await,
            EstablishmentRefusal::Unresolved.to_string()
        );
    }

    state.session_service.drain_queued_prompts_once(id).await;
    assert!(!published(&state, id, |event| matches!(
        event,
        Event::UserPromptSent { .. }
    )));
    let rows = storage.load().unwrap();
    let stored = rows.iter().find(|row| row.id == id).unwrap();
    assert_eq!(stored.acp_establishment, saved_authority);
    let [kept] = stored.queued_prompts.as_slice() else {
        panic!("refused sends must preserve exactly the explicitly queued turn");
    };
    assert_eq!(
        (kept.id.as_str(), kept.text.as_str()),
        ("kept", "follow-up")
    );
}

/// A sandbox login refusal keeps the prompt and gives the dashboard the profile to log in.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_login_queue_keeps_http_prompt() {
    let app_dir = crate::session::test_support::isolate_app_dir();
    let _auth = crate::session::test_support::unset_claude_auth_routes();
    let (_runtime, calls) = crate::session::test_support::failing_container_runtime(app_dir.path());
    let id = "sess-login-http".to_string();
    let mut row = structured_instance(&id, true);
    let project = app_dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    row.project_path = project.to_string_lossy().into_owned();
    row.mark_idle_dormant();
    row.pending_initial_turn = Some(crate::session::PendingInitialTurn {
        text: "run the nightly task".to_string(),
        attachments: Vec::new(),
        synthesized: false,
        error: None,
        error_code: None,
        id: String::new(),
        origin: crate::daemon::PromptOrigin::Unknown,
        origin_session: None,
    });
    let shared = crate::session::test_support::sandbox_needing_login(app_dir.path(), &mut row);
    let selected = row.selected_acp_target().unwrap();
    let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
    let mut request = prompt_req("caption").unwrap().0;
    request.prompt_id = Some("p-login".into());
    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        dashboard_headers(),
        Ok(Json(request)),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let message = crate::session::test_support::login_required("claude").to_string();
    let profile = crate::session::config::effective_profile("");
    assert_eq!(
        body,
        serde_json::json!({
            "error": "sandbox_login_required",
            "message": message,
            "tool": "claude",
            "profile": profile,
            "queued_id": "p-login",
        })
    );

    let events = state.acp_event_store.replay_from(&id, 0).unwrap();
    let guidance: Vec<_> = events
        .iter()
        .filter_map(|stored| match stored.event.as_ref() {
            Event::AgentStartupError { message, cause, .. } => Some((message, cause)),
            _ => None,
        })
        .collect();
    assert_eq!(
        guidance,
        vec![(
            &message,
            &Some(crate::acp::state::StartupCause::SandboxLoginRequired {
                command: None,
                tool: Some("claude".into()),
                profile: Some(profile),
            })
        )]
    );
    let queue = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].id.as_str(), queue[0].text.as_str()),
        ("p-login", "caption")
    );
    assert_eq!(
        state.session_service.sandbox_login.held_origin(&id),
        Some(crate::server::sandbox_login::LaunchOrigin::Interactive)
    );
    assert_eq!(
        state.instances.read().await[0]
            .pending_initial_turn
            .as_ref()
            .map(|turn| turn.text.as_str()),
        Some("run the nightly task")
    );
    let mut rows = crate::server::test_support::load_instances_from_disk_for_test("default");
    let row = rows.pop().expect("persisted session");
    assert_eq!(row.id, id);
    row.require_resolved_acp_selection().unwrap();
    assert_eq!(row.selected_acp_target().unwrap(), selected);
    assert_eq!(row.queued_prompts, queue);
    assert_eq!(
        row.pending_initial_turn.map(|turn| turn.text),
        Some("run the nightly task".into())
    );
    assert!(!events
        .iter()
        .any(|stored| matches!(stored.event.as_ref(), Event::UserPromptSent { .. })));
    assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default(), "");

    crate::session::test_support::write_fake_shared_credential(&shared);
    crate::server::acp_reconciler::reconcile_acp_workers(
        &state,
        &mut Default::default(),
        &mut Default::default(),
        &mut Default::default(),
        &mut Default::default(),
        &mut Default::default(),
        &mut Default::default(),
    )
    .await;
    assert!(!state.session_service.sandbox_login.is_held(&id));
    assert!(
        !std::fs::read_to_string(&calls)
            .unwrap_or_default()
            .is_empty(),
        "the automatic wake passed preflight and reached the container runtime"
    );
}

/// A stop that lands while the `before_start` hook runs is newer than the one the prompt
/// observed: the failed start refuses the prompt (409) instead of queueing it.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn hook_failure_after_a_newer_stop_refuses_the_promoted_prompt() {
    let app_dir = crate::session::test_support::isolate_app_dir();
    let (_runtime, _calls) =
        crate::session::test_support::failing_container_runtime(app_dir.path());
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
    ]);
    let project = app_dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let id = "sess-hook-newer-stop".to_string();
    settle_stop_fence(&id);
    let stop_file = crate::process::worker_registry::workers_dir()
        .unwrap()
        .join(format!("{id}.stop"));
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!(
            "printf '{{\"pid\":1,\"generation\":9,\"token\":\"newer\"}}' > '{}'; exit 3",
            stop_file.display()
        )]
    })
    .unwrap();
    let mut inst = structured_instance(&id, true);
    inst.project_path = project.to_string_lossy().into_owned();
    crate::session::test_support::sandbox_needing_login(app_dir.path(), &mut inst);
    crate::server::test_support::seed_instances_on_disk_for_test(
        &inst.source_profile,
        vec![inst.clone()],
    );
    let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        dashboard_headers(),
        prompt_req("hello"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(state
        .session_service
        .queued_prompts_snapshot(&id)
        .await
        .is_empty());
    assert!(crate::process::worker_registry::stop_requested(&id));
}

/// A first diff-comments message takes the default instructions and consumes
/// the flag; the transcript keeps the raw markdown.
#[tokio::test]
#[serial_test::serial]
async fn diff_comments_take_the_default_instructions_once() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.session.default_instructions = Some("Be terse.".into());
    })
    .unwrap();
    let id = "sess-diff-instructions".to_string();
    let state = established_prompt_state(&id).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(&state.instances.read().await[0])
        .await;

    let response = acp_prompt_diff_comments(
        State(Arc::clone(&state)),
        Path(id.clone()),
        diff_req("review this"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    // The review opened a turn, so the next prompt would queue; ask the service directly.
    assert_eq!(
        state
            .session_service
            .with_default_instructions(&id, "two", true)
            .await,
        "two"
    );

    state.acp_supervisor.test_flush_worker_commands(&id).await;
    assert_eq!(*prompts.lock().unwrap(), ["Be terse.\n\nreview this"]);
    assert!(published(&state, &id, |e| matches!(
        e,
        Event::UserDiffCommentsPrompt { assembled_markdown, .. } if assembled_markdown == "review this"
    )));
}

/// A prompt dropped while its default instructions claim is parked keeps its
/// submission until the claim returns, so a later submission cannot overtake it.
#[tokio::test]
#[serial_test::serial]
async fn a_dropped_prompt_keeps_admission_order_through_its_claim() {
    for diff in [false, true] {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.session.default_instructions = Some("Be terse.".into());
        })
        .unwrap();
        let id = format!("sess-claim-order-{diff}");
        let state = established_prompt_state(&id).await;
        let prompts = state
            .acp_supervisor
            .test_insert_worker_prompt_recording(&state.instances.read().await[0])
            .await;
        let published_gate = Arc::new(tokio::sync::Barrier::new(2));
        state
            .acp_supervisor
            .test_gate_prompt_publish(Arc::clone(&published_gate));
        let handler = tokio::spawn({
            let (state, id) = (Arc::clone(&state), id.clone());
            async move {
                if diff {
                    acp_prompt_diff_comments(State(state), Path(id), diff_req("one"))
                        .await
                        .into_response()
                } else {
                    acp_prompt(
                        State(state),
                        Path(id),
                        dashboard_headers(),
                        prompt_req("one"),
                    )
                    .await
                    .into_response()
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(10), published_gate.wait())
            .await
            .unwrap();
        let persist_lock = state.session_service.persist_lock(&id).await;
        let held = Arc::clone(&persist_lock).lock_owned().await;
        tokio::time::timeout(Duration::from_secs(10), published_gate.wait())
            .await
            .unwrap();
        // The map, `persist_lock` and `held`, plus the parked claim's clone.
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(&persist_lock) < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the claim waits on the persist lock");
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled(), "diff={diff}");

        let mut second = tokio::spawn({
            let (service, id) = (Arc::clone(&state.session_service), id.clone());
            async move { service.prompt_submission_for_session(&id).await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut second)
                .await
                .is_err(),
            "diff={diff}: a later submission overtook the parked claim"
        );
        assert_eq!(Arc::strong_count(&persist_lock), 4, "diff={diff}");

        drop(held);
        let _second = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the submission frees once the claim returns")
            .unwrap()
            .expect("session exists");
        assert_eq!(
            state
                .session_service
                .with_default_instructions(&id, "two", true)
                .await,
            "two",
            "diff={diff}"
        );
        state.acp_supervisor.test_flush_worker_commands(&id).await;
        assert!(prompts.lock().unwrap().is_empty(), "diff={diff}");
    }
}

#[tokio::test]
async fn shutdown_finishes_a_send_now_after_its_http_client_disconnects() {
    use tower::ServiceExt;

    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "send-now-disconnect";
    let state = established_prompt_state(id).await;
    let service = &state.session_service;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(&state.instances.read().await[0])
        .await;
    service
        .enqueue_prompt(
            id,
            "stable".into(),
            "once".into(),
            vec![],
            None,
            QueueSender::default(),
        )
        .await
        .unwrap();
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{id}/acp/prompt"))
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .extension(axum::extract::ConnectInfo(
            crate::server::peer::ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
        ))
        .body(axum::body::Body::from(
            serde_json::json!({
                "prompt_id": "stable", "queued_prompt_id": "stable", "text": "once"
            })
            .to_string(),
        ))
        .unwrap();

    let gate = Arc::new(tokio::sync::Barrier::new(2));
    state.acp_supervisor.test_gate_prompt_publish(gate.clone());
    let router = crate::server::test_support::build_router_for_test(state.clone());
    let publishing = tokio::spawn(router.oneshot(request));
    tokio::time::timeout(Duration::from_secs(5), gate.wait())
        .await
        .unwrap();
    publishing.abort();
    assert!(publishing.await.unwrap_err().is_cancelled());
    assert!(service.queued_prompt_views(id).await.is_empty());

    state.shutdown.cancel();
    let mut shutdown = Box::pin(state.runtime.work.drain());
    assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
    tokio::time::timeout(Duration::from_secs(5), gate.wait())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap();

    state.acp_supervisor.test_flush_worker_commands(id).await;
    assert_eq!(*prompts.lock().unwrap(), ["once"]);
    assert!(matches!(
        service.prompt_admission(id, "stable").await,
        Some(PromptAdmission::Recorded(
            crate::acp::dispatch::PromptReceipt::Delivered
        ))
    ));
    let rows = crate::session::Storage::new_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert!(rows[0].queued_prompts.is_empty());
}

#[tokio::test]
async fn a_receipt_write_failure_preserves_the_prompt_publication_boundary() {
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};

    for (after_publish, delivered) in [(false, false), (true, false), (true, true)] {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = "receipt-write-failure";
        let state = established_prompt_state(id).await;
        let seeded = crate::session::PendingInitialTurn {
            text: "older continuation".into(),
            attachments: Vec::new(),
            synthesized: true,
            error: None,
            error_code: None,
            id: "older".into(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
        };
        state.instances.write().await[0].pending_initial_turn = Some(seeded);
        seed_native_row(&state).await;
        let prompts = state
            .acp_supervisor
            .test_insert_worker_prompt_recording(&state.instances.read().await[0])
            .await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let after_read = Arc::new(tokio::sync::Barrier::new(2));
        if after_publish {
            state.acp_supervisor.test_gate_prompt_publish(gate.clone());
        } else {
            state.acp_supervisor.test_gate_agent_key(
                crate::acp::supervisor::test_support::AgentKeyGate {
                    before_read: gate.clone(),
                    after_read: after_read.clone(),
                },
            );
        }
        let submit = |state: Arc<AppState>, prompt_id: &'static str| async move {
            let Ok(Json(mut req)) = prompt_req("new prompt") else {
                unreachable!()
            };
            req.prompt_id = Some(prompt_id.into());
            acp_prompt(
                State(state),
                Path(id.into()),
                dashboard_headers(),
                Ok(Json(req)),
            )
            .await
            .into_response()
        };
        let handler = tokio::spawn(submit(state.clone(), "new"));
        tokio::time::timeout(Duration::from_secs(5), gate.wait())
            .await
            .unwrap();
        if after_publish && !delivered {
            state.acp_supervisor.test_remove_worker(id).await;
        }
        let failure = crate::server::test_support::fail_session_writes_for_test("default");
        tokio::time::timeout(Duration::from_secs(5), gate.wait())
            .await
            .unwrap();
        if !after_publish {
            for _ in 0..2 {
                tokio::time::timeout(Duration::from_secs(5), after_read.wait())
                    .await
                    .unwrap();
            }
        }
        let response = handler.await.unwrap();
        if delivered {
            state.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*prompts.lock().unwrap(), ["new prompt"]);
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
            assert_eq!(body["disposition"], "sent");

            let replay = submit(state.clone(), "new").await;
            assert_eq!(replay.status(), StatusCode::ACCEPTED);
            let body: serde_json::Value = serde_json::from_str(&body_text(replay).await).unwrap();
            assert_eq!(
                body,
                serde_json::json!({"disposition": "replayed", "outcome": "delivered"})
            );

            let enqueue = queue_enqueue(
                State(state.clone()),
                Path(id.into()),
                dashboard_headers(),
                Ok(Json(EnqueueRequest {
                    id: "new".into(),
                    text: "new prompt".into(),
                    origin_device: None,
                    attachments: vec![],
                })),
            )
            .await
            .into_response();
            assert_eq!(enqueue.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_str(&body_text(enqueue).await).unwrap();
            assert_eq!(body, serde_json::json!({"id": "new", "delivered": true}));
            assert!(state
                .session_service
                .queued_prompts_snapshot(id)
                .await
                .is_empty());

            assert_eq!(
                submit(state.clone(), "other").await.status(),
                StatusCode::INTERNAL_SERVER_ERROR
            );
            drop(failure);
            state.session_service.retry_prompt_outcomes().await;
            assert!(matches!(
                state.session_service.prompt_admission(id, "new").await,
                Some(PromptAdmission::Recorded(
                    crate::acp::dispatch::PromptReceipt::Delivered
                ))
            ));
            state.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*prompts.lock().unwrap(), ["new prompt"]);
        } else {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(prompts.lock().unwrap().is_empty());
        }
        assert_eq!(
            state.instances.read().await[0]
                .pending_initial_turn
                .is_none(),
            after_publish
        );
    }
}

#[tokio::test]
async fn an_accepted_id_survives_pruning_and_reopening_the_session_store() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-pruned-prompt-id";
    let state = established_prompt_state(id).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(&state.instances.read().await[0])
        .await;
    let submit = |state: Arc<AppState>, attachments| async move {
        acp_prompt(
            State(state),
            Path(id.to_string()),
            dashboard_headers(),
            Ok(Json(PromptRequest {
                text: "one handoff".into(),
                attachments,
                prompt_id: Some("stable-id".into()),
                no_revive: false,
                queued_prompt_id: None,
                recovery_expected: None,
            })),
        )
        .await
        .into_response()
    };
    let invalid_attachment = crate::acp::protocol::PromptAttachmentUpload {
        kind: crate::daemon::PromptAttachmentKind::Image,
        mime_type: "image/png".into(),
        data: "invalid base64".into(),
        name: None,
    };
    assert!(!submit(state.clone(), vec![invalid_attachment])
        .await
        .status()
        .is_success());
    let accepted = submit(state.clone(), vec![]).await;
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let accepted: serde_json::Value = serde_json::from_str(&body_text(accepted).await).unwrap();
    assert_eq!(accepted["disposition"], "sent");
    let seq = accepted["seq"].as_u64().unwrap();
    state.acp_supervisor.test_flush_worker_commands(id).await;
    assert_eq!(*prompts.lock().unwrap(), ["one handoff"]);

    let events = state.acp_event_store.clone();
    for offset in 1..=150 {
        events
            .record(
                id,
                seq + offset,
                &Event::AgentMessageChunk {
                    text: "later activity".into(),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    assert!(!published(&state, id, |e| matches!(
        e,
        Event::UserPromptSent { .. }
    )));
    tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain())
        .await
        .unwrap();
    drop(state);
    let disk_rows = crate::session::Storage::new_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    let reopened = crate::server::test_support::build_test_app_state_impl_with_event_store(
        disk_rows,
        vec![],
        vec![],
        None,
        Some(events),
        |_| {},
        std::convert::identity,
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&reopened).await;
    let worker = reopened
        .acp_supervisor
        .test_insert_worker_prompt_recording(&reopened.instances.read().await[0])
        .await;
    let replay = submit(reopened.clone(), vec![]).await;
    assert_eq!(replay.status(), StatusCode::ACCEPTED);
    let replay: serde_json::Value = serde_json::from_str(&body_text(replay).await).unwrap();
    assert_eq!(
        replay,
        serde_json::json!({"disposition": "replayed", "outcome": "delivered"})
    );
    reopened.acp_supervisor.test_flush_worker_commands(id).await;
    assert!(worker.lock().unwrap().is_empty());
    assert!(reopened
        .session_service
        .queued_prompts_snapshot(id)
        .await
        .is_empty());
}

/// The recorded origin is the header's client value; a forged, missing or body-supplied one
/// is `Unknown`. A queued row keeps the origin it was stored with, whatever the send-now
/// request claims.
#[tokio::test]
async fn the_recorded_origin_is_server_derived() {
    use crate::daemon::PromptOrigin;
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let recorded = |state: &AppState, id: &str| {
        state
            .acp_event_store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .find_map(|stored| match stored.event.as_ref() {
                Event::UserPromptSent { origin, .. } => Some(*origin),
                _ => None,
            })
    };
    let cases = [
        (Some("dashboard"), PromptOrigin::Dashboard),
        (Some("tui"), PromptOrigin::Tui),
        (Some("cli"), PromptOrigin::Cli),
        (Some("mcp"), PromptOrigin::Unknown),
        (Some("plugin"), PromptOrigin::Unknown),
        (None, PromptOrigin::Unknown),
    ];
    for (n, (header, want)) in cases.into_iter().enumerate() {
        let id = format!("sess-origin-{n}");
        let state = established_prompt_state(&id).await;
        let _cmds = state
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&state.instances.read().await[0])
            .await;
        let mut headers = axum::http::HeaderMap::new();
        if let Some(value) = header {
            headers.insert(PromptOrigin::HEADER, value.parse().unwrap());
        }
        let response = acp_prompt(
            State(Arc::clone(&state)),
            Path(id.clone()),
            headers,
            Ok(Json(
                serde_json::from_value(serde_json::json!({
                    "text": "hello",
                    "origin": "cli",
                }))
                .unwrap(),
            )),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{header:?}");
        assert_eq!(recorded(&state, &id), Some(want), "{header:?}");
    }

    let id = "sess-origin-send-now";
    let state = established_prompt_state(id).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_native_worker_cmd_recording(&state.instances.read().await[0])
        .await;
    state
        .session_service
        .enqueue_prompt(
            id,
            "q1".into(),
            "queued".into(),
            vec![],
            None,
            crate::server::session_service::QueueSender {
                plugin: None,
                session: None,
                origin: PromptOrigin::Dashboard,
            },
        )
        .await
        .expect("session exists");
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(PromptOrigin::HEADER, "cli".parse().unwrap());
    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.to_string()),
        headers,
        send_now_req("queued", "q1"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(recorded(&state, id), Some(PromptOrigin::Dashboard));
}

/// A queue retry reads the original row and its attachments even when writes fail.
#[tokio::test]
async fn a_repost_keeps_the_rows_attachment_bytes() {
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-5253-bytes";
    let state = state_with_attachment_row(id, true).await;
    let _fail = crate::server::test_support::fail_session_writes_for_test("default");
    let replacement = crate::acp::protocol::PromptAttachmentUpload {
        kind: crate::daemon::PromptAttachmentKind::Image,
        mime_type: "image/png".into(),
        name: None,
        data: "iVBORw0KGgo=".into(),
    };
    for attachments in [vec![replacement], Vec::new()] {
        let response = queue_enqueue(
            State(state.clone()),
            Path(id.to_string()),
            dashboard_headers(),
            Ok(Json(EnqueueRequest {
                id: "q1".into(),
                text: "different text".into(),
                origin_device: None,
                attachments,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let row: crate::daemon::QueuedPromptEntry =
            serde_json::from_str(&body_text(response).await).unwrap();
        assert_eq!(row.text, "caption");
        assert_eq!(row.attachments, vec![shot_ref()]);
        let stored = state
            .acp_event_store
            .load_pending_attachments_for_ref(id, "q1");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "att-1");
        assert_eq!(stored[0].data, b"stored".to_vec());
    }
}

async fn state_with_attachment_row(id: &str, store_bytes: bool) -> Arc<AppState> {
    let state = structured_state(id, true).await;
    seed_capabilities(&state, id);
    state
        .session_service
        .enqueue_prompt(
            id,
            "q1".into(),
            "caption".into(),
            vec![shot_ref()],
            None,
            crate::server::session_service::QueueSender::default(),
        )
        .await
        .expect("session exists");
    if store_bytes {
        assert!(state.acp_event_store.record_pending_attachment(
            id,
            "q1",
            &crate::acp::event_store::AttachmentBlob {
                id: "att-1".into(),
                kind: crate::daemon::PromptAttachmentKind::Image,
                mime_type: "image/png".into(),
                name: Some("shot.png".into()),
                data: b"stored".to_vec(),
            },
        ));
    }
    state
}

/// A diff-comments wake is the user's own launch: a login refusal holds the
/// session as interactive and sends no push notice.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_login_hold_origin_by_site_diff_comments_wake() {
    let app_dir = crate::session::test_support::isolate_app_dir();
    let _auth = crate::session::test_support::unset_claude_auth_routes();
    let (_runtime, calls) = crate::session::test_support::failing_container_runtime(app_dir.path());
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })
    .unwrap();
    let id = "sess-login-diff".to_string();
    let mut inst = structured_instance(&id, true);
    // Only an idle-dormant (or parked) session is woken by diff comments.
    inst.mark_idle_dormant();
    inst.tool = "claude".to_string();
    inst.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "test:latest".to_string(),
        container_name: "aoe-login-diff".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
    let login = &state.session_service.sandbox_login;
    let mut notices = login.subscribe();

    let response = tokio::time::timeout(
        Duration::from_secs(30),
        acp_prompt_diff_comments(
            State(Arc::clone(&state)),
            Path(id.clone()),
            diff_req("lgtm"),
        ),
    )
    .await
    .expect("the refused wake ends the handler")
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    // The detached resume publishes the refusal after it holds the session.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !published(&state, &id, |e| {
            matches!(e, Event::AgentStartupError { message, .. }
                if *message == crate::session::test_support::login_required("claude").to_string())
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the wake reached the login gate");
    assert_eq!(
        login.held_origin(&id),
        Some(crate::server::sandbox_login::LaunchOrigin::Interactive)
    );
    assert!(
        notices.try_recv().is_err(),
        "no push for an interactive hold"
    );
    assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default(), "");
}

/// The queue refuses an enqueue (text too large, queue full) after the dispatch chose it: the
/// pending initial turn it would have superseded stays, in memory and on disk, and so does
/// the queue. A prompt that is queued supersedes it, once.
#[tokio::test]
#[serial_test::serial]
async fn a_refused_enqueue_keeps_the_pending_initial_turn_and_a_queued_one_supersedes_it() {
    use crate::server::session_service::{MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES};
    let _app = crate::session::test_support::isolate_app_dir();
    let post = |state: Arc<AppState>, id: String, text: String| async move {
        acp_prompt(
            State(state),
            Path(id),
            axum::http::HeaderMap::new(),
            prompt_req(&text),
        )
        .await
        .into_response()
        .status()
    };
    let seed = |label: &str| {
        let id = format!("sess-refused-enqueue-{label}");
        let inst = structured_instance(&id, false);
        // The row must exist on disk for the persisted pending turn to mean anything.
        crate::server::test_support::seed_instances_on_disk_for_test(
            &inst.source_profile,
            vec![inst.clone()],
        );
        (
            id,
            crate::server::test_support::build_test_app_state(vec![inst]),
        )
    };
    let oversize = "x".repeat(MAX_QUEUED_TEXT_BYTES + 1);

    for (label, text, fill, expected) in [
        (
            "full",
            "one too many".to_string(),
            true,
            StatusCode::TOO_MANY_REQUESTS,
        ),
        ("oversize", oversize, false, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let (id, state) = seed(label);
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        state
            .session_service
            .set_pending_initial_turn(
                &id,
                "continuation".into(),
                Vec::new(),
                crate::daemon::PromptOrigin::Unknown,
            )
            .await;
        if fill {
            for n in 0..MAX_QUEUED_PROMPTS_PER_SESSION {
                state
                    .session_service
                    .enqueue_prompt(
                        &id,
                        format!("fill-{n}"),
                        format!("row {n}"),
                        Vec::new(),
                        None,
                        crate::server::session_service::QueueSender::default(),
                    )
                    .await
                    .expect("the row is queued");
            }
        }
        let queued_before = state
            .session_service
            .queued_prompts_snapshot(&id)
            .await
            .len();
        assert_eq!(
            persisted_pending_turn(&state, &id).await.map(|t| t.text),
            Some("continuation".to_string()),
            "{label}: the turn is on disk before the refusal"
        );

        assert_eq!(
            post(Arc::clone(&state), id.clone(), text).await,
            expected,
            "{label}"
        );

        let pending = state.instances.read().await[0].pending_initial_turn.clone();
        assert_eq!(
            pending.map(|t| t.text),
            Some("continuation".to_string()),
            "{label}: in memory"
        );
        assert_eq!(
            persisted_pending_turn(&state, &id).await.map(|t| t.text),
            Some("continuation".to_string()),
            "{label}: on disk"
        );
        assert_eq!(
            state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .len(),
            queued_before,
            "{label}: the queue is unchanged"
        );
    }

    // A prompt that is queued supersedes the turn.
    let (id, state) = seed("accepted");
    crate::server::test_support::seed_native_rows_for_test(&state).await;
    state
        .session_service
        .set_pending_initial_turn(
            &id,
            "continuation".into(),
            Vec::new(),
            crate::daemon::PromptOrigin::Unknown,
        )
        .await;
    assert_eq!(
        post(Arc::clone(&state), id.clone(), "hello".to_string()).await,
        StatusCode::ACCEPTED
    );
    assert!(state.instances.read().await[0]
        .pending_initial_turn
        .is_none());
    assert!(persisted_pending_turn(&state, &id).await.is_none());
    let queue = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].text, "hello");
}

/// A `before_start` hook that fails during the send's admission is its own error: the text
/// is queued and the pending initial turn stays, as for a login refusal.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_login_send_keeps_the_turn_when_the_before_start_hook_fails() {
    let app_dir = crate::session::test_support::isolate_app_dir();
    let (_runtime, _calls) =
        crate::session::test_support::failing_container_runtime(app_dir.path());
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
    ]);
    let project = app_dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec!["echo sekret-token >&2; exit 3".into()]
    })
    .unwrap();
    let id = "sess-hook-fails".to_string();
    let mut inst = structured_instance(&id, true);
    inst.project_path = project.to_string_lossy().into_owned();
    inst.mark_idle_dormant();
    crate::session::test_support::sandbox_needing_login(app_dir.path(), &mut inst);
    crate::server::test_support::seed_instances_on_disk_for_test(
        &inst.source_profile,
        vec![inst.clone()],
    );
    let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
    state
        .session_service
        .set_pending_initial_turn(
            &id,
            "continuation".into(),
            Vec::new(),
            crate::daemon::PromptOrigin::Unknown,
        )
        .await;

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        prompt_req("hello"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "before_start_hook_failed");
    assert_eq!(body["message"], "the before_start hook failed");
    assert!(!body.to_string().contains("sekret-token"), "{body}");
    assert!(
        state
            .acp_event_store
            .replay_from(&id, 0)
            .unwrap()
            .iter()
            .all(|frame| !format!("{frame:?}").contains("sekret-token")),
        "no hook output reaches the event log"
    );
    assert!(body["queued_id"].is_string(), "{body}");
    let queue = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].text, "hello");
    assert_eq!(
        state.instances.read().await[0]
            .pending_initial_turn
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("continuation"),
        "the pending turn stays"
    );
    assert_eq!(
        persisted_pending_turn(&state, &id)
            .await
            .map(|turn| turn.text),
        Some("continuation".into())
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_prompt_to_a_session_waiting_on_a_missing_container_is_queued() {
    // (name, stop file, parked on a rate limit, the log can't be read)
    let rows = [
        ("held", false, false, false),
        ("held, stop file", true, false, false),
        ("held, rate-limit parked", false, true, false),
        ("held, rate-limit parked, stop file", true, true, false),
        ("held, stop file, unreadable log", true, false, true),
    ];
    let mut failures = Vec::new();
    for (name, stop_file, parked, unreadable) in rows {
        let home = crate::session::test_support::isolate_app_dir();
        let id = "sess-gone-queued";
        let (state, launches) = failing_start_state(id, false).await;
        let _runtime =
            crate::server::test_support::sandbox_without_its_container(&state, home.path(), id)
                .await;
        if parked {
            park_on_armed_rate_limit(&state, id);
        }
        state.acp_supervisor.publish_startup_error_with_cause(
            id,
            "the container is gone".into(),
            Some(crate::acp::state::StartupCause::ContainerMissing),
        );
        state.acp_supervisor.flush_events();
        if stop_file {
            settle_stop_fence(id);
        }

        state.instances.write().await[0].pending_initial_turn =
            Some(crate::session::PendingInitialTurn {
                text: "queued before the prompt".to_string(),
                attachments: Vec::new(),
                synthesized: true,
                error: None,
                error_code: None,
                id: String::new(),
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
            });
        seed_native_row(&state).await;
        if unreadable {
            state.acp_event_store.test_set_unavailable(true);
        }
        let submitted = submit_prompt(
            &state,
            &SessionCaller::User,
            id,
            PromptSubmission {
                text: "hello",
                uploads: &[],
                prompt_id: None,
                queued_prompt_id: None,
                no_revive: false,
                refuse_if_ignored: false,
                origin: crate::daemon::PromptOrigin::Cli,
            },
        )
        .await;
        if unreadable {
            state.acp_event_store.test_set_unavailable(false);
        }

        let queued = matches!(
            submitted,
            Ok(PromptSubmitted::Accepted {
                dispatch: PromptDispatch::Queued { .. },
                queued_id: Some(_),
                ..
            })
        );
        let refused = matches!(
            submitted,
            Err(PromptSubmitError::Turn(SendTurnError::ContainerMissing))
        );
        let rows_queued = state
            .session_service
            .queued_prompts_snapshot(id)
            .await
            .len();
        let launched = launches.load(std::sync::atomic::Ordering::SeqCst);
        let worker = state.acp_supervisor.worker_state(id).await;
        let superseded = state.instances.read().await[0]
            .pending_initial_turn
            .is_none();
        if (queued, rows_queued, launched, worker, superseded)
            != (true, 1, 0, crate::daemon::AcpWorkerState::Absent, true)
        {
            failures.push(format!(
                "{name}: (queued, rows in the queue, launches, worker, pending turn superseded) = ({queued}, {rows_queued}, {launched}, {worker:?}, {superseded}), refused as a revival: {refused}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_prompt_whose_container_vanishes_before_the_send_is_queued() {
    struct ReleaseInspect(std::path::PathBuf);
    impl Drop for ReleaseInspect {
        fn drop(&mut self) {
            _ = std::fs::write(&self.0, "");
        }
    }
    for fail_write in [true, false] {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, vanished, release) =
            crate::session::test_support::vanishing_container_runtime(home.path());
        let release = ReleaseInspect(release);
        let id = "sess-vanishing";
        let (state, launches) = failing_start_state(id, true).await;
        crate::session::test_support::sandbox_needing_login(
            home.path(),
            &mut state.instances.write().await[0],
        );
        let continuation = crate::session::PendingInitialTurn {
            text: "queued before the prompt".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            error: None,
            error_code: None,
            id: crate::session::PendingInitialTurn::fresh_id(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
        };
        state.instances.write().await[0].pending_initial_turn = Some(continuation.clone());
        seed_native_row(&state).await;
        park_on_armed_rate_limit(&state, id);
        state.acp_supervisor.publish_startup_error_with_cause(
            id,
            "the container is gone".into(),
            Some(crate::acp::state::StartupCause::ContainerMissing),
        );

        let handler = tokio::spawn({
            let state = state.clone();
            async move {
                submit_prompt(
                    &state,
                    &SessionCaller::User,
                    id,
                    PromptSubmission {
                        text: "hello",
                        uploads: &[],
                        prompt_id: Some("new".into()),
                        queued_prompt_id: None,
                        no_revive: false,
                        refuse_if_ignored: false,
                        origin: crate::daemon::PromptOrigin::Cli,
                    },
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while !vanished.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dispatch must see the container, then the send sees it missing");
        // Observe the first queue commit before any later clear. On this current-thread test the
        // pending enqueue joins the FIFO persist mutex before the witness is polled.
        let persist = state.session_service.persist_lock(id).await;
        let held = Arc::clone(&persist).lock_owned().await;
        let count = Arc::strong_count(&persist);
        let failure = fail_write
            .then(|| crate::server::test_support::fail_session_writes_for_test("default"));
        std::fs::write(&release.0, "").unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while Arc::strong_count(&persist) <= count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the held prompt waits on the persist mutex");
        let mut witness = Box::pin(Arc::clone(&persist).lock_owned());
        assert!(futures_util::poll!(witness.as_mut()).is_pending());
        drop(held);
        let witness = tokio::time::timeout(Duration::from_secs(10), witness)
            .await
            .unwrap();
        let first = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        drop(witness);
        let submitted = tokio::time::timeout(Duration::from_secs(10), handler)
            .await
            .unwrap()
            .unwrap();
        drop(failure);
        let final_row = state.instances.read().await[0].clone();
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        if fail_write {
            assert!(matches!(submitted, Err(PromptSubmitError::Enqueue(..))));
            assert!(first.queued_prompts.is_empty() && final_row.queued_prompts.is_empty());
            assert_eq!(first.pending_initial_turn, Some(continuation.clone()));
            assert_eq!(final_row.pending_initial_turn, Some(continuation));
        } else {
            assert!(matches!(
                submitted,
                Ok(PromptSubmitted::Accepted {
                    dispatch: PromptDispatch::Queued { .. },
                    queued_id: Some(_),
                    ..
                })
            ));
            assert_eq!(first.queued_prompts.len(), 1);
            assert_eq!(first.queued_prompts[0].text, "hello");
            assert!(
                first.pending_initial_turn.is_none(),
                "a restart after the first commit must not recover both turns"
            );
            assert_eq!(final_row.queued_prompts.len(), 1);
            assert!(final_row.pending_initial_turn.is_none());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn diff_comments_do_not_start_a_session_waiting_on_a_missing_container() {
    let home = crate::session::test_support::isolate_app_dir();
    let id = "sess-gone-diff";
    let (state, launches) = failing_start_state(id, false).await;
    let _runtime =
        crate::server::test_support::sandbox_without_its_container(&state, home.path(), id).await;
    park_on_armed_rate_limit(&state, id);
    state.acp_supervisor.publish_startup_error_with_cause(
        id,
        "the container is gone".into(),
        Some(crate::acp::state::StartupCause::ContainerMissing),
    );
    // The detached start holds a `SessionService` clone until it ends.
    let refs_at_rest = Arc::strong_count(&state.session_service);

    let response = acp_prompt_diff_comments(
        State(Arc::clone(&state)),
        Path(id.to_string()),
        diff_req("review this"),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(Arc::strong_count(&state.session_service), refs_at_rest);
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
}

fn park_on_armed_rate_limit(state: &AppState, id: &str) {
    let store = &state.acp_event_store;
    let event = Event::RateLimit {
        info: crate::acp::state::RateLimitInfo {
            status: "limited".into(),
            resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(3)),
            kind: "usage".into(),
        },
    };
    store
        .record(
            id,
            1,
            &event,
            &crate::server::test_support::sql_projection_metadata(),
        )
        .unwrap();
    let stopped = crate::acp::state::test_support::stopped("rate_limited");
    store
        .record(
            id,
            2,
            &stopped,
            &crate::acp::event_sender::EventMetadata::host(&stopped),
        )
        .unwrap();
    state.acp_supervisor.hydrate_seqs([(id.to_string(), 2)]);
    assert!(
        matches!(store.rate_limit_park(id).unwrap(),crate::acp::event_store::ControlKnowledge::Known(Some(park)) if !park.cap_reached)
    );
}

#[tokio::test]
async fn resolve_approval_pane_unverifiable_returns_503_with_code() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "pane-unverifiable-http".to_string();
    let mut inst = crate::session::Instance::new(&id, "/tmp");
    inst.id = id.clone();
    inst.runtime = crate::session::View::Terminal;
    inst.tool = "claude".to_string();
    inst.status = crate::session::Status::Running;
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let response = resolve_approval(
        State(state),
        Path((
            id.clone(),
            "pane-0123456789abcdef0123456789abcdef".to_string(),
        )),
        Ok(Json(crate::acp::protocol::ResolveApprovalRequest {
            decision: crate::acp::protocol::ApprovalDecisionWire::Allow,
            option_id: None,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("aoe-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("approval_unverifiable")
    );
}

/// The plugin a pane approval fixture answers through.
const PANE_APPROVAL_PLUGIN: &str = "acme.pane-approval";
/// The tool that plugin's integration claims.
const PANE_APPROVAL_TOOL: &str = "pane-approval-agent";
/// A pane nonce that matches no prompt: `prompt_nonce` derives it from the report.
const STALE_PANE_NONCE: &str = "pane-0123456789abcdef0123456789abcdef";

/// Kills a fixture's tmux session on drop.
struct KillPane(crate::tmux::Session);

impl Drop for KillPane {
    fn drop(&mut self) {
        _ = self.0.kill();
    }
}

/// Write a hook-base sidecar with the `0600` mode the integration report reader requires.
fn write_hook_leaf(dir: &std::path::Path, leaf: &str, bytes: &[u8]) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(leaf))
        .unwrap();
    file.write_all(bytes).unwrap();
}

/// A pane Session whose plugin owns its replies and has published an approval, so the
/// approval endpoint answers through the pane broker rather than the worker fallback.
///
/// The report goes to the host's own hook base rather than a test override: the handler
/// answers on a blocking thread, which cannot see a test's thread-local base override.
struct PaneApprovalFixture {
    state: Arc<AppState>,
    id: String,
    title: String,
    /// The nonce the report's approval is published under.
    nonce: String,
    /// Where the broker writes its reply.
    reply_path: std::path::PathBuf,
    /// The pane the broker wakes, started by [`Self::start_pane`].
    pane: Option<KillPane>,
    // Drop order: what reads this guard's HOME goes first.
    _app_dir: crate::session::test_support::AppDirGuard,
    _registry: crate::plugin::TestRegistryGuard,
}

impl Drop for PaneApprovalFixture {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(crate::hooks::hook_base_path().join(&self.id));
    }
}

impl PaneApprovalFixture {
    fn new() -> Self {
        let app_dir = crate::session::test_support::isolate_app_dir();
        let registry = crate::plugin::install_test_registry(vec![crate::plugin::LoadedPlugin {
            manifest: toml::from_str(&format!(
                r#"
id = "{PANE_APPROVAL_PLUGIN}"
name = "Pane approval test"
version = "1.0.0"
api_version = 19
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "{PANE_APPROVAL_TOOL}"
command = "{PANE_APPROVAL_TOOL}"
provider_versions = ["^18"]
replies = true
"#
            ))
            .unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);

        // The generated id keeps concurrent fixtures apart in the shared hook base.
        let mut inst = crate::session::Instance::new("pane-approval-http", "/tmp");
        let id = inst.id.clone();
        let title = inst.title.clone();
        inst.runtime = crate::session::View::Terminal;
        inst.tool = PANE_APPROVAL_TOOL.to_string();
        inst.status = crate::session::Status::Running;

        let report = aoe_plugin_api::agent_integration::AgentIntegrationSnapshot {
            schema_version: 1,
            instance_id: id.clone(),
            provider_version: "18.11.1".into(),
            provider_session_id: "provider-session".into(),
            writer_pid: std::process::id(),
            launch_id: None,
            revision: 1,
            status: aoe_plugin_api::agent_integration::AgentIntegrationStatus::Waiting,
            reply_keys: vec!["F12".into()],
            prompt: Some(
                aoe_plugin_api::agent_integration::AgentIntegrationPrompt::Approval {
                    id: "approval".into(),
                    title: "Run command?".into(),
                    allow_always: false,
                },
            ),
        };
        let dir = crate::hooks::ensure_instance_dir_path(&id).unwrap();
        write_hook_leaf(
            &dir,
            &format!("integration-{PANE_APPROVAL_PLUGIN}.json"),
            &serde_json::to_vec(&report).unwrap(),
        );

        let nonce = crate::plugin::agent_integration::prompt_nonce(
            &report,
            report.prompt.as_ref().unwrap(),
        );
        let reply_path = crate::hooks::hook_base_path()
            .join(&id)
            .join(format!("integration-{PANE_APPROVAL_PLUGIN}.reply.json"));
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        Self {
            state,
            id,
            title,
            nonce,
            reply_path,
            pane: None,
            _app_dir: app_dir,
            _registry: registry,
        }
    }

    /// Start the pane the broker writes its reply for and then wakes.
    fn start_pane(&mut self) {
        let tmux = crate::tmux::Session::new(&self.id, &self.title).unwrap();
        tmux.create("/tmp", Some("od -An -tx1"), "default").unwrap();
        self.pane = Some(KillPane(crate::tmux::Session::from_name(tmux.name())));
    }

    async fn answer(&self, decision: crate::acp::protocol::ApprovalDecisionWire) -> Response {
        resolve_approval(
            State(Arc::clone(&self.state)),
            Path((self.id.clone(), self.nonce.clone())),
            Ok(Json(crate::acp::protocol::ResolveApprovalRequest {
                decision,
                option_id: None,
            })),
        )
        .await
        .into_response()
    }

    fn reply(&self) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&self.reply_path).unwrap()).unwrap()
    }

    /// Advance the report past its prompt, as a provider does after it accepts a reply.
    fn clear_prompt(&self) {
        let leaf = format!("integration-{PANE_APPROVAL_PLUGIN}.json");
        let path = crate::hooks::hook_base_path().join(&self.id).join(&leaf);
        let mut report: aoe_plugin_api::agent_integration::AgentIntegrationSnapshot =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        report.prompt = None;
        report.status = aoe_plugin_api::agent_integration::AgentIntegrationStatus::Running;
        report.revision += 1;
        let dir = crate::hooks::ensure_instance_dir_path(&self.id).unwrap();
        write_hook_leaf(&dir, &leaf, &serde_json::to_vec(&report).unwrap());
    }

    async fn instance(&self) -> crate::session::Instance {
        self.state
            .instances
            .read()
            .await
            .iter()
            .find(|instance| instance.id == self.id)
            .expect("the fixture's instance")
            .clone()
    }

    /// The row the Daemon publishes for this Session.
    async fn row(&self) -> crate::daemon::SessionResponse {
        let snapshot = self.state.runtime.publish(&self.state).await.unwrap();
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == self.id)
            .expect("the fixture's row")
            .clone()
    }
}

/// A worker approval must not wait on the Session's instance lock: a same-Session
/// adapter install holds it for up to 180 s while the native request's deadline is
/// 15 s, so the worker route must answer while the lock is held.
#[tokio::test]
async fn resolve_approval_worker_answers_while_the_instance_lock_is_held() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-worker-approval-lock".to_string();
    let state = structured_state(&id, false).await;
    state.acp_supervisor.test_insert_worker(&id).await;
    bind_turn_fixture(&state, &id).await;
    let answered = state
        .acp_supervisor
        .test_park_approval(&id, "worker-nonce")
        .await;
    let held = state.instance_lock(&id).await.lock_owned().await;

    let response = tokio::time::timeout(
        Duration::from_secs(5),
        resolve_approval(
            State(state.clone()),
            Path((id.clone(), "worker-nonce".to_string())),
            Ok(Json(crate::acp::protocol::ResolveApprovalRequest {
                decision: crate::acp::protocol::ApprovalDecisionWire::Allow,
                option_id: None,
            })),
        ),
    )
    .await
    .expect("a worker approval must not wait for the instance lock")
    .into_response();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let decision = answered
        .await
        .expect("the worker receives its decision")
        .expect("an approval decision, not a cancellation");
    assert_eq!(decision.0, crate::acp::approvals::ApprovalDecision::Allow);
    drop(held);
}

/// A trashed Session with a live pane refuses a pane approval reply before the
/// broker writes the reply or wakes the pane.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_refuses_a_trashed_session_with_a_live_pane() {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    assert_eq!(fixture.row().await.pending_approvals.len(), 1);
    fixture
        .state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|instance| instance.id == fixture.id)
        .expect("the fixture's instance")
        .trash();
    assert!(
        fixture.pane.as_ref().unwrap().0.capture_pane(20).is_ok(),
        "the trashed session keeps its live terminal"
    );

    let response = fixture
        .answer(crate::acp::protocol::ApprovalDecisionWire::Allow)
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response
            .headers()
            .get("aoe-error-code")
            .and_then(|value| value.to_str().ok()),
        Some("session_trashed")
    );
    assert!(
        !fixture.reply_path.exists(),
        "a trashed session writes no reply"
    );
}

/// A pane nonce that no longer matches the report it was read from is gone, not answered.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_stale_nonce_returns_404_with_code() {
    let fixture = PaneApprovalFixture::new();
    let response = resolve_approval(
        State(Arc::clone(&fixture.state)),
        Path((fixture.id.clone(), STALE_PANE_NONCE.to_string())),
        Ok(Json(crate::acp::protocol::ResolveApprovalRequest {
            decision: crate::acp::protocol::ApprovalDecisionWire::Allow,
            option_id: None,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get("aoe-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("pending_target_gone")
    );
    assert!(
        !fixture.reply_path.exists(),
        "an answer the report does not name writes no reply"
    );
}

/// Two Clients answering one nonce cannot both be told they answered: one decision is
/// published, the other is refused under it, and the row drops the prompt.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_answers_once_and_refuses_the_competing_answer() {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    assert_eq!(
        fixture.row().await.pending_approvals.len(),
        1,
        "the row publishes the plugin's approval under a nonce"
    );

    let allow = fixture.answer(crate::acp::protocol::ApprovalDecisionWire::Allow);
    let deny = fixture.answer(crate::acp::protocol::ApprovalDecisionWire::Deny);
    let (allow, deny) = tokio::join!(allow, deny);
    let (winner, refused) = match (allow.status(), deny.status()) {
        (StatusCode::NO_CONTENT, StatusCode::CONFLICT) => ("allow", deny),
        (StatusCode::CONFLICT, StatusCode::NO_CONTENT) => ("deny", allow),
        (allow, deny) => {
            panic!("one answer takes the prompt and the other is refused: {allow}, {deny}")
        }
    };
    assert_eq!(
        refused
            .headers()
            .get("aoe-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("approval_refused")
    );
    let body = body_text(refused).await;
    assert!(
        body.contains(&format!("already answered {winner}")),
        "{body}"
    );
    assert_eq!(
        fixture.reply()["response"]["choice"],
        winner,
        "the provider reads the one decision that was published"
    );
    let row = fixture.row().await;
    assert_eq!(
        row.pending_approvals.len(),
        1,
        "the prompt stays published while the report still names it"
    );
    assert!(
        row.pending_approvals[0].retry,
        "the accepted choice stays retryable until the report advances"
    );
    fixture.clear_prompt();
    assert!(
        fixture.row().await.pending_approvals.is_empty(),
        "the row drops the prompt once the report stops naming it"
    );
}

/// A wake that fails after the reply is written is a typed 503, not a settled answer.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_wake_failure_returns_503_with_code() {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    let first = fixture
        .answer(crate::acp::protocol::ApprovalDecisionWire::Allow)
        .await;
    assert_eq!(first.status(), StatusCode::NO_CONTENT);
    fixture.pane.as_ref().unwrap().0.kill().unwrap();

    let retry = fixture
        .answer(crate::acp::protocol::ApprovalDecisionWire::Allow)
        .await;
    assert_eq!(retry.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        retry
            .headers()
            .get("aoe-error-code")
            .and_then(|value| value.to_str().ok()),
        Some("approval_wake_failed")
    );
}

/// A prompt whose answer failed stays on the row with the accepted choice, refuses
/// another choice, and leaves once the report moves past it.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_keeps_accepted_choice_published_until_the_report_advances() {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    let instance = fixture.instance().await;
    fixture.state.pane_approvals.record(
        &instance.id,
        &fixture.nonce,
        aoe_plugin_api::agent_integration::IntegrationApprovalChoice::Deny,
    );

    let row = fixture.row().await;
    assert_eq!(row.pending_approvals.len(), 1);
    assert_eq!(
        row.pending_approvals[0].accepted_decision.as_deref(),
        Some("Deny")
    );
    assert!(
        row.pending_approvals[0].retry,
        "the row offers only a retry of the accepted choice"
    );

    let allow = fixture
        .answer(crate::acp::protocol::ApprovalDecisionWire::Allow)
        .await;
    assert_eq!(allow.status(), StatusCode::CONFLICT);
    let retry = fixture
        .answer(crate::acp::protocol::ApprovalDecisionWire::Deny)
        .await;
    assert_eq!(retry.status(), StatusCode::NO_CONTENT);
    let row = fixture.row().await;
    assert_eq!(row.pending_approvals.len(), 1);
    assert_eq!(
        row.pending_approvals[0].accepted_decision.as_deref(),
        Some("Deny")
    );
    assert!(row.pending_approvals[0].retry);
    fixture.clear_prompt();
    assert!(
        fixture.row().await.pending_approvals.is_empty(),
        "the row drops the prompt once the report stops naming it"
    );
}

/// A record that failed to persist cannot admit another answer after a restart: the
/// broker recovers the accepted choice from the durable reply file instead.
#[tokio::test]
#[serial_test::serial]
async fn resolve_approval_pane_recovers_the_durable_reply_after_a_save_failure() {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    let instance = fixture.instance().await;
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("pane_approvals.json");
    // A directory at the record path makes the atomic rename fail after the reply
    // file is already durable.
    std::fs::create_dir(&store).unwrap();
    let first = super::super::PaneApprovals::with_store(store.clone());
    assert!(matches!(
        super::super::pane_answer(
            &instance,
            &first,
            &fixture.nonce,
            crate::acp::protocol::ApprovalDecisionWire::Deny,
            None,
        ),
        super::super::PaneAnswer::Answered
    ));
    assert!(fixture.reply_path.exists());
    std::fs::File::options()
        .write(true)
        .open(&fixture.reply_path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();

    let revived = super::super::PaneApprovals::with_store(store);
    let published = super::super::pane_published_approval(&instance, &revived)
        .expect("the accepted choice is recovered from the durable reply");
    assert_eq!(published.accepted_decision.as_deref(), Some("Deny"));
    assert!(published.retry);
    match super::super::pane_answer(
        &instance,
        &revived,
        &fixture.nonce,
        crate::acp::protocol::ApprovalDecisionWire::Allow,
        None,
    ) {
        super::super::PaneAnswer::Refused(message) => {
            assert!(message.contains("already answered deny"), "{message}");
        }
        _ => panic!("a competing answer was not refused after the restart"),
    }
    assert!(matches!(
        super::super::pane_answer(
            &instance,
            &revived,
            &fixture.nonce,
            crate::acp::protocol::ApprovalDecisionWire::Deny,
            None,
        ),
        super::super::PaneAnswer::Answered
    ));
    fixture.clear_prompt();
    assert!(super::super::pane_published_approval(&instance, &revived).is_none());
}

/// The broker publishes a pane approval under its prompt nonce, answers it once with
/// the plugin's declared key, refuses a competing answer, and reports an unconfirmed
/// wake after a restart rather than a settled prompt.
#[tokio::test]
#[serial_test::serial]
async fn pane_approval_takes_one_decision_and_delivers_its_wake_key() {
    use crate::acp::protocol::ApprovalDecisionWire;
    use std::os::unix::fs::MetadataExt as _;

    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut fixture = PaneApprovalFixture::new();
    fixture.start_pane();
    let instance = fixture.instance().await;
    let approvals = super::super::PaneApprovals::default();
    let wait_for_wakes = |tmux: &crate::tmux::Session, wanted: usize| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut pane = String::new();
        while std::time::Instant::now() < deadline {
            pane = tmux.capture_pane(20).unwrap();
            if pane.matches("^[[24~").count() >= wanted {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        pane
    };

    let published = super::super::pane_published_approval(&instance, &approvals)
        .expect("a pane prompt is published on the row");
    assert_eq!(published.tool_name, "Run command?");
    assert!(!published.choice, "the plugin's keys are allow and deny");
    assert_eq!(published.nonce, fixture.nonce);

    assert!(matches!(
        super::super::pane_answer(
            &instance,
            &approvals,
            &published.nonce,
            ApprovalDecisionWire::Deny,
            None
        ),
        super::super::PaneAnswer::Answered
    ));
    let reply_meta = std::fs::metadata(&fixture.reply_path).unwrap();
    assert_eq!(reply_meta.mode() & 0o7777, 0o600);
    let reply = fixture.reply();
    assert_eq!(reply["prompt_id"], "approval");
    assert_eq!(reply["instance_id"], instance.id);
    assert_eq!(reply["response"]["choice"], "deny");
    let first_response_id = reply["response_id"].clone();
    let pane = wait_for_wakes(&fixture.pane.as_ref().unwrap().0, 1);
    assert_eq!(
        pane.matches("^[[24~").count(),
        1,
        "the answer delivers its declared F12, got {pane:?}"
    );

    // A second Client still holding the nonce cannot replace the decision the
    // provider is about to read, and is told which one it lost to.
    match super::super::pane_answer(
        &instance,
        &approvals,
        &published.nonce,
        ApprovalDecisionWire::Allow,
        None,
    ) {
        super::super::PaneAnswer::Refused(message) => {
            assert!(message.contains("already answered deny"), "{message}")
        }
        _ => panic!("a competing answer was not refused"),
    }
    assert_eq!(
        fixture.reply()["response"]["choice"],
        "deny",
        "the refused answer writes nothing"
    );
    assert_eq!(
        fixture
            .pane
            .as_ref()
            .unwrap()
            .0
            .capture_pane(20)
            .unwrap()
            .matches("^[[24~")
            .count(),
        1,
        "the refused answer wakes nothing"
    );
    let still_published = super::super::pane_published_approval(&instance, &approvals)
        .expect("the prompt stays published while the report names it");
    assert_eq!(still_published.accepted_decision.as_deref(), Some("Deny"));
    assert!(still_published.retry);

    // The provider can reject a reply after the wake. The report still names the
    // prompt, so repeating the accepted choice publishes a fresh reply with a new
    // response id and wakes the pane again.
    assert!(matches!(
        super::super::pane_answer(
            &instance,
            &approvals,
            &published.nonce,
            ApprovalDecisionWire::Deny,
            None
        ),
        super::super::PaneAnswer::Answered
    ));
    let retried = fixture.reply();
    assert_eq!(retried["response"]["choice"], "deny");
    assert_ne!(
        retried["response_id"], first_response_id,
        "the retry carries a fresh response id"
    );
    let pane = wait_for_wakes(&fixture.pane.as_ref().unwrap().0, 2);
    assert_eq!(
        pane.matches("^[[24~").count(),
        2,
        "the retry wakes the pane again, got {pane:?}"
    );

    // A pane that is gone cannot be woken. A restarted broker recovers the durable
    // reply, sees the report still naming the prompt, and reports the failed
    // delivery rather than a settled prompt the provider may still be waiting on.
    let restarted = super::super::PaneApprovals::default();
    fixture.pane.as_ref().unwrap().0.kill().unwrap();
    assert!(matches!(
        super::super::pane_answer(
            &instance,
            &restarted,
            &published.nonce,
            ApprovalDecisionWire::Deny,
            None
        ),
        super::super::PaneAnswer::WakeFailed(_)
    ));
    fixture.clear_prompt();
    assert!(
        super::super::pane_published_approval(&instance, &restarted).is_none(),
        "the row stops publishing once the report moves past the prompt"
    );
}
