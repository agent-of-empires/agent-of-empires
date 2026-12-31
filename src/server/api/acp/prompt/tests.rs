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
    inst.view = crate::session::View::Structured;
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

async fn structured_state(id: &str, idle: bool) -> Arc<AppState> {
    let state =
        crate::server::test_support::build_test_app_state(vec![structured_instance(id, idle)]);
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
    }))
}

/// A new occurrence matters even when its warning text did not change. The publish
/// gate makes the count advance inside this attempt, not before its baseline.
#[tokio::test]
async fn prompt_notices_follow_new_direct_occurrences_but_not_replays() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir().unwrap();
    let (left, runtime_calls) =
        crate::session::test_support::fake_sandbox_pin(root.path(), "left-id", 1, "must not run");
    let mut previous_warning = None;
    for (before, advance, removed_worker) in [
        (7, true, false),
        (8, true, false),
        (9, false, false),
        (7, true, true),
    ] {
        let id = format!("prompt-notice-{before}-{advance}-{removed_worker}");
        let state = structured_state(&id, true).await;
        let warning = {
            let mut rows = state.instances.write().await;
            rows[0].title = "Returned guest".into();
            rows[0].left_container_count = before;
            rows[0].left_sandbox_pins = vec![left.clone()];
            rows[0].left_container_warning().unwrap()
        };
        if let Some(previous) = &previous_warning {
            assert_eq!(
                previous, &warning,
                "this must exercise unchanged warning text"
            );
        }
        previous_warning = Some(warning.clone());
        seed_native_row(&state).await;
        let prompts = state
            .acp_supervisor
            .test_insert_worker_prompt_recording(&id)
            .await;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        state.acp_supervisor.test_gate_prompt_publish(gate.clone());
        let submit = |state: Arc<AppState>, id: String| async move {
            let Ok(Json(mut req)) = prompt_req("send once") else {
                unreachable!()
            };
            req.prompt_id = Some("stable-notice-id".into());
            acp_prompt(State(state), Path(id), dashboard_headers(), Ok(Json(req)))
                .await
                .into_response()
        };
        let pending = tokio::spawn(submit(state.clone(), id.clone()));
        tokio::time::timeout(Duration::from_secs(5), gate.wait())
            .await
            .unwrap();
        if advance {
            state.instances.write().await[0].left_container_count += 1;
        }
        if removed_worker {
            state.acp_supervisor.test_remove_worker(&id).await;
        }
        tokio::time::timeout(Duration::from_secs(5), gate.wait())
            .await
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap();
        if removed_worker {
            // No resume was needed: a worker removed after publication is UnknownSession,
            // not the WorkerLostAfterPublish refusal reserved for a resumed worker.
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                crate::daemon::ApiErrorCode::from_headers(
                    response.status(),
                    response.headers(),
                    false
                ),
                None
            );
            assert!(prompts.lock().unwrap().is_empty());
        } else {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            state.acp_supervisor.test_flush_worker_commands(&id).await;
            assert_eq!(*prompts.lock().unwrap(), ["send once"]);
        }
        let body = json_body(response).await;
        if removed_worker {
            assert_eq!(body["message"], "session has no running structured view");
        } else {
            assert_eq!(body["disposition"], "sent");
        }
        if advance {
            assert_eq!(
                body["left_container_notice"],
                serde_json::json!({
                    "session_id": id, "title": "Returned guest", "count": before + 1, "text": warning,
                })
            );
        } else {
            assert!(body.get("left_container_notice").is_none());
        }
        if removed_worker {
            // A refused handoff is not an accepted prompt to replay.
            assert!(state
                .session_service
                .prompt_admission(&id, "stable-notice-id")
                .await
                .is_none());
        } else {
            let replay = submit(state.clone(), id.clone()).await;
            assert_eq!(replay.status(), StatusCode::ACCEPTED);
            let replay = json_body(replay).await;
            assert_eq!(replay["disposition"], "replayed");
            assert!(replay.get("left_container_notice").is_none());
        }
        assert!(
            !runtime_calls.exists(),
            "a prompt notice must never probe the runtime"
        );
    }
}

#[tokio::test]
async fn a_prompt_error_notice_keeps_json_refusal_fields() {
    let response = before_start_hook_failed_queued("hook refused", "held-row");
    let response = with_prompt_notice(
        response,
        Some(LeftContainerNotice {
            session_id: "selected".into(),
            title: "Return".into(),
            count: 4,
            text: "old guest".into(),
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = json_body(response).await;
    assert_eq!(body["error"], "before_start_hook_failed");
    assert_eq!(body["message"], "hook refused");
    assert_eq!(body["queued_id"], "held-row");
    assert_eq!(body["left_container_notice"]["count"], 4);
}

#[tokio::test]
async fn shutdown_finishes_a_send_now_after_its_http_client_disconnects() {
    use tower::ServiceExt;

    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "send-now-disconnect";
    let state = structured_state(id, true).await;
    let service = &state.session_service;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(id)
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
            remove_container: false,
            leave_container: false,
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
    crate::session::StorageFlock,
) {
    let mut row = structured_instance(id, true);
    row.default_instructions_sent = true;
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    seed_native_row(&state).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(id)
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
    let mut send = std::pin::pin!(acp_prompt(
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
    let profile_dir = crate::session::get_profile_dir("default").unwrap();
    let lock = tokio::task::spawn_blocking(move || {
        crate::session::acquire_storage_flock(&profile_dir, crate::session::STORAGE_LOCK_FILENAME)
    });
    let lock = tokio::time::timeout(Duration::from_secs(5), lock)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (response, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(&mut send, gate.wait())
    })
    .await
    .expect("the 202 waited for the receipt save");
    assert_eq!(response.into_response().status(), StatusCode::ACCEPTED);
    (state, prompts, lock)
}

#[tokio::test]
async fn a_send_now_is_answered_before_its_receipt_is_saved() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "receipt-save-blocked";
    let (state, prompts, lock) = send_now_with_a_blocked_receipt_save(id).await;
    assert_eq!(
        state
            .session_service
            .queued_prompts_snapshot(id)
            .await
            .len(),
        1
    );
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

    drop(lock);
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
    let (state, _prompts, lock) = send_now_with_a_blocked_receipt_save(id).await;
    let mut rename = std::pin::pin!(rename(&state, id));
    assert!(
        tokio::time::timeout(Duration::from_millis(600), &mut rename)
            .await
            .is_err(),
        "the rename gave up on the receipt save"
    );

    drop(lock);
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

#[tokio::test]
async fn a_receipt_write_failure_preserves_the_prompt_publication_boundary() {
    use crate::server::api::queue::{queue_enqueue, EnqueueRequest};

    for (after_publish, delivered) in [(false, false), (true, false), (true, true)] {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = "receipt-write-failure";
        let state = structured_state(id, true).await;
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
            .test_insert_worker_prompt_recording(id)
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
    let state = structured_state(id, true).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(id)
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
    let worker = reopened
        .acp_supervisor
        .test_insert_worker_prompt_recording(id)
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
        .iter()
        .any(|(_, e)| pred(e))
}

fn park_on_exhausted_rate_limit(state: &AppState, id: &str) {
    assert!(state.acp_supervisor.publish_stopped_if_seq(
        id,
        crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
        0,
    ));
}

/// An ARMED park: the limit reported a reset time and the cap is nowhere near,
/// so auto-resume (when enabled at all) still owns the recovery. This is the
/// state a user hits the moment a weekly limit lands.
fn park_on_armed_rate_limit(state: &AppState, id: &str) {
    let store = &state.acp_event_store;
    store
        .record(
            id,
            1,
            &Event::RateLimit {
                info: crate::acp::state::RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(3)),
                    kind: "usage".into(),
                },
            },
        )
        .expect("seed the limit");
    store
        .record(
            id,
            2,
            &Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
                prompt_response: None,
            },
        )
        .expect("seed the park");
    state.acp_supervisor.hydrate_seqs([(id.to_string(), 2)]);
    assert!(
        store.rate_limit_park(id).is_some_and(|p| !p.cap_reached),
        "the fixture must be an armed park, or these tests assert nothing"
    );
}

/// Both park shapes, for tests that must hold on either.
const PARKS: [(&str, fn(&AppState, &str)); 2] = [
    ("exhausted", park_on_exhausted_rate_limit),
    ("armed", park_on_armed_rate_limit),
];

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

/// The setting turned on after the prompt was admitted: the resume's own refusal is named,
/// unless a live runner still waits to be reattached, which a retry can reach.
#[tokio::test]
#[serial_test::serial]
async fn a_launch_refused_after_the_prompt_check_answers_sandbox_required() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-refused-launch";
    let (state, launches) = failing_start_state(id, false).await;
    for (config, live_runner, refusal, launched) in [
        ("[sandbox]\nrequired = true\n", true, None, 0),
        (
            "[sandbox]\nrequired = true\n",
            false,
            Some("sandbox_required"),
            0,
        ),
        ("", false, None, 1),
    ] {
        std::fs::write(crate::session::config::config_path().unwrap(), config).unwrap();
        let _runner = live_runner
            .then(|| crate::acp::supervisor::test_support::save_agent_record(id, "claude", true));
        let sent = state
            .session_service
            .send_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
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
        assert_eq!(code, refusal, "live_runner={live_runner}");
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), launched);
        crate::process::worker_registry::delete(id).unwrap();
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
    let refused = |response: Response| {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let code = &response.headers()[crate::daemon::ERROR_CODE_HEADER];
        assert_eq!(code, "sandbox_required");
    };

    ok(schedule("create", "saved").await.into_response());
    let config = crate::session::config::config_path().unwrap();
    std::fs::write(config, "[sandbox]\nrequired = true\n").unwrap();
    refused(enqueue("q1").await.into_response());
    refused(schedule("create", "new").await.into_response());
    refused(schedule("send_now", "saved").await.into_response());
    // A retry of the save above, then its removal.
    ok(schedule("create", "saved").await.into_response());
    ok(schedule("cancel", "saved").await.into_response());
    let service = &state.session_service;
    assert!(service.queued_prompts_snapshot(id).await.is_empty());
    assert!(service.scheduled_prompts(id).await.unwrap().is_empty());

    state.acp_supervisor.test_insert_worker(id).await;
    ok(enqueue("q1").await.into_response());
    ok(schedule("create", "new").await.into_response());
}

/// #3172: an idle-dormant wake must release `instance_lock` before awaiting
/// the worker (the spawn needs it), and must not publish a prompt no worker
/// received. A held reservation stands in for a spawn in flight.
#[tokio::test]
async fn wake_prompt_frees_instance_lock_and_publishes_nothing_without_a_worker() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    use crate::acp::supervisor::{ResumeKind, ResumeReservationOutcome};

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
        ResumeReservationOutcome::Reserved(r) => r,
        ResumeReservationOutcome::AlreadyPresent => panic!("expected a fresh reservation"),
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
/// the enqueue succeeds; a rejected one leaves it in place, as does one that `sandbox.required`,
/// or a global config that cannot be read, refuses because no worker runs to take it.
#[tokio::test]
#[serial_test::serial]
async fn a_rejected_enqueue_keeps_the_pending_turn_and_an_accepted_one_clears_it() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-5253-enqueue".to_string();
    let state = structured_state(&id, false).await;
    state
        .acp_event_store
        .record(&id, 1, &Event::ThinkingStarted)
        .expect("seed a running turn");
    state.acp_supervisor.hydrate_seqs([(id.clone(), 1)]);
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
    assert_eq!(
        persisted_pending_turn(&state, &id).await,
        Some(seeded.clone())
    );

    for (config, refusal) in [
        ("[sandbox]\nrequired = true\n", "sandbox_required"),
        ("not toml", "sandbox_config_unreadable"),
        ("", ""),
    ] {
        std::fs::write(crate::session::config::config_path().unwrap(), config).unwrap();
        let response = acp_prompt(
            State(Arc::clone(&state)),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            prompt_req("follow up"),
        )
        .await
        .into_response();
        if refusal.is_empty() {
            assert!(response.status().is_success(), "{}", response.status());
            break;
        }
        // A 4xx: the dashboard puts the prompt back in the composer.
        assert_eq!(response.status(), StatusCode::CONFLICT, "{refusal}");
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            refusal
        );
        let queued = state.session_service.queued_prompts_snapshot(&id).await;
        assert!(queued.is_empty());
        assert_eq!(
            persisted_pending_turn(&state, &id).await,
            Some(seeded.clone())
        );
    }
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
    // One durable write: the row and the continuation's removal are never seen apart.
    let profile = state.instances.read().await[0].source_profile.clone();
    let on_disk = crate::server::test_support::load_instances_from_disk_for_test(&profile)
        .into_iter()
        .find(|i| i.id == id)
        .expect("the session row must be on disk");
    assert_eq!(on_disk.queued_prompts.len(), 1);
    assert_eq!(on_disk.queued_prompts[0].text, "follow up");
    assert!(on_disk.pending_initial_turn.is_none());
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
    let at = crate::time::Timestamp::now().as_millis();
    for (seq, event) in [
        (
            1,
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
        ),
        (
            2,
            Event::TurnStarted {
                generation,
                ordinal,
            },
        ),
    ] {
        state
            .acp_event_store
            .record_at(id, seq, &event, at)
            .expect("seed the live turn");
    }
    state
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
    let before = state.acp_event_store.highest_seq(&id);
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
    assert_eq!(state.acp_event_store.highest_seq(&id), before);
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
    let state = structured_state(&id, false).await;
    state
        .acp_supervisor
        .test_insert_worker_cancel_write_fails(&id)
        .await;
    let live = state.acp_supervisor.test_turns(&id).await.begin_for_test();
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
    let responses = [
        acp_cancel(State(state.clone()), Path(id.clone()), if_turn_seq(1))
            .await
            .into_response(),
        acp_cancel_turn(State(state.clone()), Path((id.clone(), 1)))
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
    let before = state.acp_event_store.highest_seq(&id);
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
    assert_eq!(state.acp_event_store.highest_seq(&id), before);
    assert_eq!(
        state.session_service.fold_control_state(&id).await.turn_seq,
        Some(2)
    );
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
                resume_authority: ResumeAuthority::Explicit,
                text: "wake up",
                attachments: &[],
                woke_idle_dormant: false,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
                no_revive: false,
            },
            Some(observed),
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

    let prompt = tokio::spawn({
        let (state, id) = (Arc::clone(&state), id.to_string());
        async move {
            acp_prompt(State(state), Path(id), headers, prompt_req("wake up"))
                .await
                .into_response()
        }
    });
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("the admitted start never reached the launcher");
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
async fn turn_on_a_park_resumes_instead_of_queueing() {
    for (park, seed) in PARKS {
        for rate_limited in [false, true] {
            for diff_comments in [false, true] {
                let case = format!(
                    "{park} park, rate_limited={rate_limited}, diff_comments={diff_comments}"
                );
                let _app_dir = crate::session::test_support::isolate_app_dir();
                let id = format!("sess-{park}-park-{rate_limited}-{diff_comments}");
                let (state, launches) = failing_start_state(&id, rate_limited).await;
                seed(&state, &id);
                // The detached start holds a `SessionService` clone until it ends.
                let refs_at_rest = Arc::strong_count(&state.session_service);

                let response = if diff_comments {
                    acp_prompt_diff_comments(
                        State(Arc::clone(&state)),
                        Path(id.clone()),
                        diff_req("please address these"),
                    )
                    .await
                    .into_response()
                } else {
                    acp_prompt(
                        State(Arc::clone(&state)),
                        Path(id.clone()),
                        axum::http::HeaderMap::new(),
                        prompt_req("switch me to a model that still has quota"),
                    )
                    .await
                    .into_response()
                };
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{case}");
                tokio::time::timeout(Duration::from_secs(10), async {
                    while Arc::strong_count(&state.session_service) > refs_at_rest {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: the detached start never finished"));

                assert_eq!(
                    launches.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "{case}: the forced start was never reached"
                );
                assert!(
                    state
                        .session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .is_empty(),
                    "{case}"
                );
                assert_eq!(
                    published(&state, &id, |e| matches!(
                        e,
                        Event::AgentStartupError { .. }
                    )),
                    !rate_limited,
                    "{case}"
                );
                assert!(
                    !published(&state, &id, |e| matches!(
                        e,
                        Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
                    )),
                    "{case}"
                );
                assert!(
                    state.acp_event_store.rate_limit_park(&id).is_some(),
                    "{case}: the park must stand until a turn lands"
                );
            }
        }
    }
}

/// #4081 review: a prompt into either park dispatches `Sent` (see
/// `turn_on_a_park_resumes_instead_of_queueing`), so `no_revive` is enforced
/// by `send_turn`'s resume decision. The refusal must start no worker and
/// leave the park, the queue, and a pending initial turn as they were.
#[tokio::test]
async fn no_revive_refuses_a_prompt_on_a_rate_limit_park() {
    for (park, seed) in PARKS {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let id = format!("sess-no-revive-{park}-park");
        let (state, launches) = failing_start_state(&id, true).await;
        seed(&state, &id);
        state.instances.write().await[0].pending_initial_turn =
            Some(crate::session::PendingInitialTurn {
                text: "queued before the park".to_string(),
                attachments: Vec::new(),
                synthesized: true,
                error: None,
                error_code: None,
                id: String::new(),
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
            });
        seed_native_row(&state).await;

        let response = acp_prompt(
            State(Arc::clone(&state)),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            no_revive_prompt_req("hello"),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT, "{park}");
        assert_eq!(
            launches.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{park}: no_revive must not start a worker"
        );
        assert!(
            state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .is_empty(),
            "{park}"
        );
        assert!(
            !published(&state, &id, |e| matches!(
                e,
                Event::UserPromptSent { .. } | Event::AgentStartupError { .. }
            )),
            "{park}"
        );
        assert!(
            state.acp_event_store.rate_limit_park(&id).is_some(),
            "{park}: the park must stand"
        );
        assert!(
            state.instances.read().await[0]
                .pending_initial_turn
                .is_some(),
            "{park}: no_revive refusal must not clear the pending initial turn"
        );
    }
}

/// #4109: a rate-limit park can retain a stale active-turn latch until the
/// worker's `Stopped` event is persisted. `no_revive` still refuses while the
/// worker is absent, regardless of the dispatch queue reason.
#[tokio::test]
async fn no_revive_refuses_a_workerless_rate_limit_park_with_a_stale_turn() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-no-revive-stale-rate-limit".to_string();
    let (state, launches) = failing_start_state(&id, true).await;
    seed_elapsed_rate_limit_park(&state, &id, true);
    state.instances.write().await[0].pending_initial_turn =
        Some(crate::session::PendingInitialTurn {
            text: "queued before the park".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            error: None,
            error_code: None,
            id: String::new(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
        });
    seed_native_row(&state).await;

    assert!(!state.acp_supervisor.is_running(&id).await);
    assert!(
        state
            .session_service
            .fold_control_state(&id)
            .await
            .turn_active,
        "the fixture must retain a stale active-turn latch"
    );

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        no_revive_prompt_req("hello"),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no_revive must not start a worker"
    );
    assert!(
        state
            .session_service
            .queued_prompts_snapshot(&id)
            .await
            .is_empty(),
        "a refusal must not enqueue the prompt"
    );
    assert!(
        state.acp_event_store.rate_limit_park(&id).is_some(),
        "the rate-limit park must remain intact"
    );
    assert!(
        state.instances.read().await[0]
            .pending_initial_turn
            .is_some(),
        "the refusal must preserve the pending initial turn"
    );
}

/// #3621: a direct prompt parks while a drain owns the session, and the drain
/// that follows leaves its row queued behind the turn the prompt started.
#[tokio::test]
async fn a_direct_prompt_and_the_queue_drain_cannot_both_own_the_same_turn() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-3621-race".to_string();
    let state = structured_state(&id, true).await;
    let cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(&id)
        .await;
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

    state.session_service.drain_queued_prompts_once(&id).await;
    assert_eq!(
        state
            .session_service
            .queued_prompts_snapshot(&id)
            .await
            .len(),
        1
    );
    state.acp_supervisor.test_flush_worker_commands(&id).await;
    assert_eq!(*cmds.lock().expect("cmd log mutex poisoned"), ["prompt"]);
}

#[tokio::test]
#[serial_test::serial]
async fn queued_explicit_work_follows_a_failed_prompt_but_not_a_failed_runtime() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    for (case, (reason, interaction, late)) in [
        ("prompt_failed", None, false),
        ("prompt_failed", Some("approval"), false),
        ("prompt_failed", Some("elicitation"), false),
        ("prompt_failed", Some("approval"), true),
        ("prompt_failed", Some("elicitation"), true),
        ("prompt_rejected", Some("approval"), true),
        ("session_reset_failed", None, false),
        ("startup_error", None, false),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("q-{case}");
        let state = structured_state(&id, true).await;
        let _worker = crate::acp::supervisor::test_support::save_agent_record(&id, "claude", true);
        let follows = matches!(reason, "prompt_failed" | "prompt_rejected");
        let commands = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        let first = acp_prompt(
            State(state.clone()),
            Path(id.clone()),
            axum::http::HeaderMap::new(),
            prompt_req("first explicit request"),
        )
        .await
        .into_response();
        assert_eq!(first.status(), StatusCode::ACCEPTED);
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
        let inject = |event: Event| {
            let seq = state.acp_event_store.highest_seq_checked(&id).unwrap() + 1;
            state.acp_event_store.record(&id, seq, &event).unwrap();
            state.acp_control_cache.apply_if_cached(&id, seq, &event);
            state.acp_supervisor.hydrate_seqs([(id.clone(), seq)]);
        };
        let (mut requested, resolved) = match interaction {
            Some("approval") => {
                let approval = crate::acp::permissions::build_approval(
                    crate::acp::state::ToolCall {
                        prompt: None,
                        id: "pending-tool".into(),
                        name: "shell".into(),
                        kind: "execute".into(),
                        args_preview: "{}".into(),
                        started_at: crate::time::Timestamp::now(),
                        parent_tool_call_id: None,
                        memory_recall: None,
                        tool_presentation: None,
                        diffs: Vec::new(),
                    },
                    Vec::new(),
                );
                let nonce = approval.nonce.clone();
                (
                    Some(Event::ApprovalRequested { approval }),
                    Some(Event::ApprovalResolved {
                        nonce,
                        decision: crate::acp::approvals::ApprovalDecision::Allow,
                    }),
                )
            }
            Some("elicitation") => {
                let nonce = crate::acp::approvals::Nonce("pending-question".into());
                (
                    Some(Event::ElicitationRequested {
                        elicitation: crate::acp::elicitations::Elicitation {
                            nonce: nonce.clone(),
                            message: "Choose".into(),
                            title: None,
                            description: None,
                            tool_call_id: None,
                            kind: crate::acp::elicitations::ElicitationKind::Form {
                                questions: Vec::new(),
                            },
                            requested_at: crate::time::Timestamp::now(),
                            resolved: None,
                        },
                    }),
                    Some(Event::ElicitationResolved {
                        nonce,
                        outcome: crate::acp::elicitations::ElicitationOutcome::Declined,
                        answers: Vec::new(),
                    }),
                )
            }
            _ => (None, None),
        };
        if !late {
            if let Some(event) = requested.take() {
                inject(event);
            }
        }
        if follows {
            inject(Event::PromptRuntimeError {
                message: "first request failed".into(),
                evidence: None,
            });
        }
        if reason == "startup_error" {
            state
                .acp_supervisor
                .publish_startup_error(&id, "transport closed".into());
        } else {
            state
                .acp_supervisor
                .synthesize_stopped_for_orphan(&id, reason);
        }
        if let Some(event) = requested.take() {
            inject(event);
        }
        if let Some(event) = resolved {
            state.instances.write().await[0].status = crate::session::Status::Error;
            let control = state.session_service.fold_control_state(&id).await;
            assert!(
                !control.accepts_queue_drain(),
                "{interaction:?}, late={late}"
            );
            assert_eq!(
                control.pending_approvals.len() + control.pending_elicitations.len(),
                1
            );
            state.session_service.drain_queued_prompts_once(&id).await;
            state.acp_supervisor.test_flush_worker_commands(&id).await;
            assert_eq!(commands.lock().unwrap().len(), 1);
            assert_eq!(
                state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .len(),
                1
            );
            inject(event);
        }
        let control = state.session_service.fold_control_state(&id).await;
        assert!(!control.turn_active);
        assert_eq!(control.sidebar_status(), crate::session::Status::Error);
        if follows {
            assert_eq!(
                control.sidebar_phase,
                crate::acp::state::SidebarPhase::PromptFailed
            );
            assert!(
                control.pending_approvals.is_empty() && control.pending_elicitations.is_empty()
            );
        }
        state.instances.write().await[0].status = crate::session::Status::Error;
        state.session_service.drain_queued_prompts_once(&id).await;
        state.acp_supervisor.test_flush_worker_commands(&id).await;
        assert_eq!(
            commands.lock().unwrap().len(),
            if follows { 2 } else { 1 },
            "{reason}"
        );
        assert_eq!(
            state
                .session_service
                .queued_prompts_snapshot(&id)
                .await
                .len(),
            usize::from(!follows),
            "{reason}"
        );
        let prompts: Vec<_> = state
            .acp_event_store
            .replay_from(&id, 0)
            .into_iter()
            .filter_map(|(_, event)| match event {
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
            if follows {
                vec!["first explicit request", "second explicit request"]
            } else {
                vec!["first explicit request"]
            }
        );
    }
}
/// #5401: a queue drain publishes the first row's id as `prompt_id` and the
/// rest as `merged_prompt_ids`, so the web client settles every optimistic row.
#[tokio::test]
async fn queue_drain_publishes_row_ids_as_prompt_and_merged_ids() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-5401-drain";
    let state = structured_state(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;
    let _live = crate::acp::supervisor::test_support::save_agent_record(id, "claude", true);
    for (row, text) in [("q1", "first"), ("q2", "second")] {
        state
            .session_service
            .enqueue_prompt(
                id,
                row.into(),
                text.into(),
                vec![],
                None,
                crate::server::session_service::QueueSender::default(),
            )
            .await
            .expect("session exists");
    }

    state.session_service.drain_queued_prompts_once(id).await;

    assert!(published(&state, id, |e| matches!(
        e,
        Event::UserPromptSent { prompt_id: Some(p), merged_prompt_ids, .. }
            if p == "q1" && merged_prompt_ids == &["q2".to_string()]
    )));
}

/// #3649: a review that loses the guard to a turn-starting submission is
/// refused, with nothing sent or published.
#[tokio::test]
async fn diff_comments_refuse_to_open_a_turn_another_submission_started() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-3649-diff".to_string();
    let state = structured_state(&id, true).await;
    let cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(&id)
        .await;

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
        .acp_supervisor
        .publish_user_prompt_with_attachments(
            &id,
            crate::acp::supervisor::UserPrompt {
                text: "the winning turn".into(),
                ..Default::default()
            },
        )
        .await;
    drop(winner);

    let response = tokio::time::timeout(Duration::from_secs(10), handler)
        .await
        .expect("the handler must finish once the winner releases the session");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    state.acp_supervisor.test_flush_worker_commands(&id).await;
    assert!(cmds.lock().expect("cmd log mutex poisoned").is_empty());
    assert!(!published(&state, &id, |e| matches!(
        e,
        Event::UserDiffCommentsPrompt { .. }
    )));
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
    let state = structured_state(&id, true).await;
    let prompts = state
        .acp_supervisor
        .test_insert_worker_prompt_recording(&id)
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
        let state = structured_state(&id, true).await;
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|instances, _| {
                instances.push(structured_instance(&id, true));
                Ok(())
            })
            .unwrap();
        let prompts = state
            .acp_supervisor
            .test_insert_worker_prompt_recording(&id)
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

/// Seed the rate-limit state a resume acts on: prompt A interrupted by a limit
/// whose park window has already elapsed, the state the install reads.
/// Backdated an hour, under the redelivery cap. `busy` adds a running turn,
/// which is what makes B queue rather than dispatch.
fn seed_elapsed_rate_limit_park(state: &AppState, id: &str, busy: bool) {
    let store = &state.acp_event_store;
    let long_ago = crate::time::Timestamp::now() - crate::time::Duration::hours(1);
    let at = long_ago.as_millis();
    let mut events = vec![
        Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "interrupted prompt A".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        },
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(long_ago),
                kind: "usage".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
            prompt_response: None,
        },
    ];
    if busy {
        events.push(Event::ThinkingStarted);
    }
    for (seq, event) in events.iter().enumerate() {
        store
            .record_at(id, seq as u64 + 1, event, at)
            .expect("seed the rate-limit park");
    }
    state
        .acp_supervisor
        .hydrate_seqs([(id.to_string(), store.highest_seq(id))]);
    let park = store.rate_limit_park(id).expect("an armed park");
    assert!(!park.cap_reached, "the fixture must stay under the cap");
    assert!(
        store.rate_limited_turn_prompt(id).is_some(),
        "the fixture must leave a continuation to install"
    );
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
    // `queued` is the #4079 shape: a live worker with a turn in flight parks B
    // on the server queue. `direct` has no turn, so B starts one.
    for queued in [false, true] {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let label = if queued { "queued" } else { "direct" };
        let id = format!("sess-4092-{label}");
        let inst = structured_instance(&id, false);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        seed_native_row(&state).await;
        state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        seed_elapsed_rate_limit_park(&state, &id, queued);
        // Causal precondition: the durable read this test ends on is live.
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
            persisted_pending_turn(&state, &id).await.map(|t| t.text),
            Some("probe".to_string()),
            "{label}: a probe turn must reach disk before absence means anything"
        );
        state.session_service.clear_pending_initial_turn(&id).await;
        assert!(persisted_pending_turn(&state, &id).await.is_none());

        let mut barrier = state.session_service.arm_install_barrier();
        let mut claims = state.session_service.watch_submission_claims();
        let producer = tokio::spawn({
            let state = Arc::clone(&state);
            let id = id.clone();
            async move {
                let Some(submission) = state.session_service.try_prompt_submission(&id).await
                else {
                    return;
                };
                // B is blocked on the guard, so the queue is still empty here
                // and the producer must decide the continuation stands.
                let outcome = crate::server::acp_reconciler::install_rate_limit_continuation(
                    &state, &id, submission,
                )
                .await;
                assert!(matches!(
                    outcome,
                    crate::server::acp_reconciler::ContinuationOutcome::Installed
                ));
            }
        });
        // Causal barrier: A has been read from the store and is not installed.
        let (read_id, release) = tokio::time::timeout(Duration::from_secs(10), barrier.recv())
            .await
            .expect("the producer must reach the barrier")
            .expect("the barrier tap outlives the producer");
        assert_eq!(read_id, id, "{label}");
        assert!(
            state.instances.read().await[0]
                .pending_initial_turn
                .is_none(),
            "{label}: the barrier must sit before the installation"
        );

        let prompt = {
            let state = Arc::clone(&state);
            let id = id.clone();
            async move {
                acp_prompt(
                    State(state),
                    Path(id),
                    axum::http::HeaderMap::new(),
                    prompt_req("manual prompt B"),
                )
                .await
                .into_response()
            }
        };
        tokio::pin!(prompt);
        // B reached its submission claim, so it is contending for the session
        // the producer is holding. Its accepted decision must not land while
        // that install is in progress; the deadline bounds the wait, the claim
        // above is what establishes the contention.
        assert!(futures_util::poll!(&mut prompt).is_pending());
        assert_eq!(
            claims.try_recv().expect("the prompt must reach its claim"),
            id,
            "{label}"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut prompt)
                .await
                .is_err(),
            "{label}: a submission must not land while the continuation install holds the session"
        );

        let _ = release.send(());
        tokio::time::timeout(Duration::from_secs(10), producer)
            .await
            .expect("the producer must finish once released")
            .expect("the producer must not panic");
        let response = tokio::time::timeout(Duration::from_secs(30), prompt)
            .await
            .expect("the prompt must finish once the producer releases the session");
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{label}");

        assert_eq!(
            state.instances.read().await[0]
                .pending_initial_turn
                .as_ref()
                .map(|t| t.text.as_str()),
            None,
            "{label}: B superseded A, so no continuation may survive it"
        );
        assert!(
            persisted_pending_turn(&state, &id).await.is_none(),
            "{label}: the superseded continuation must not reach disk"
        );
    }
}

/// Send now on a queued plugin message keeps the sender the server stored, and the
/// row is consumed exactly once.
#[tokio::test]
async fn sending_a_queued_plugin_row_now_keeps_its_stored_sender() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now";
    let state = structured_state(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;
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
    assert!(body_text(again).await.starts_with("queued_prompt_gone"));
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
            .into_iter()
            .find_map(|(_, e)| match e {
                Event::UserPromptSent { origin, .. } => Some(origin),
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
        let state = structured_state(&id, true).await;
        let _cmds = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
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
    let state = structured_state(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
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
async fn send_now_refuses_text_that_differs_from_a_user_row_too() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now-stale";
    let state = structured_state(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;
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

/// Send now delivers the bytes the daemon stored for the row. Request attachments, even a
/// valid different one of the same count, never replace them.
#[tokio::test]
async fn send_now_delivers_the_rows_stored_attachments_not_the_requests() {
    use base64::Engine;
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now-attachments";
    let state = state_with_attachment_row(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;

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
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let sent = state
        .acp_event_store
        .replay_from(id, 0)
        .into_iter()
        .find_map(|(_, e)| match e {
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
}

/// A row whose bytes are gone cannot be sent as if it never had attachments.
#[tokio::test]
async fn send_now_keeps_a_row_whose_attachment_bytes_are_gone() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now-expired";
    let state = state_with_attachment_row(id, false).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;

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
async fn send_now_behind_a_busy_agent_keeps_the_one_queued_row() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "sess-send-now-busy";
    let state = state_with_queued_plugin_row(id, true).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;
    state
        .acp_supervisor
        .publish_user_prompt_with_attachments(
            id,
            crate::acp::supervisor::UserPrompt {
                text: "the user's turn".into(),
                ..Default::default()
            },
        )
        .await;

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

/// A prompt that would wake a sandbox needing the login is kept in the queue, with its
/// attachments, and the session's pending initial turn stays. "Send now" of a queued row
/// keeps that one row.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_login_queue_keeps_http_prompt() {
    use base64::Engine;
    let app_dir = crate::session::test_support::isolate_app_dir();
    let _auth = crate::session::test_support::unset_claude_auth_routes();
    let (_runtime, calls) = crate::session::test_support::failing_container_runtime(app_dir.path());
    let id = "sess-login-http".to_string();
    let mut inst = structured_instance(&id, true);
    inst.mark_idle_dormant();
    inst.pending_initial_turn = Some(crate::session::PendingInitialTurn {
        text: "run the nightly task".to_string(),
        attachments: Vec::new(),
        synthesized: false,
        error: None,
        error_code: None,
        id: String::new(),
        origin: crate::daemon::PromptOrigin::Unknown,
        origin_session: None,
    });
    crate::session::test_support::sandbox_needing_login(app_dir.path(), &mut inst);
    let state = crate::server::test_support::build_native_test_app_state(vec![inst]).await;
    // A previous run reported the agent's capabilities, so attachments are accepted.
    state
        .acp_event_store
        .record(
            &id,
            1,
            &Event::PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: false,
                load_session: None,
                steering: false,
            },
        )
        .expect("seed the capabilities");
    state.acp_supervisor.hydrate_seqs([(id.clone(), 1)]);
    let message = crate::session::test_support::login_required("claude").to_string();
    let body = |response: Response| async move {
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&bytes)))
    };

    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        Ok(Json(PromptRequest {
            text: "caption".into(),
            attachments: vec![crate::acp::protocol::PromptAttachmentUpload {
                kind: crate::daemon::PromptAttachmentKind::Image,
                mime_type: "image/png".into(),
                data: base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfake"),
                name: Some("shot.png".into()),
            }],
            prompt_id: Some("p-login".into()),
            no_revive: false,
            queued_prompt_id: None,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        body(response).await,
        serde_json::json!({
            "error": "sandbox_login_required",
            "message": message,
            "tool": "claude",
            "profile": crate::session::config::effective_profile(""),
            "queued_id": "p-login",
        })
    );
    // The queue cannot advance, so the log carries the recovery guidance once: it names the
    // agent and the command to run.
    let guidance = || -> Vec<(String, Option<crate::acp::state::StartupCause>)> {
        state
            .acp_event_store
            .replay_from(&id, 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                Event::AgentStartupError { message, cause, .. } => Some((message, cause)),
                _ => None,
            })
            .collect()
    };
    // The cause lets the dashboard offer its Log in button beside the guidance.
    assert_eq!(
        guidance(),
        vec![(
            message.clone(),
            Some(crate::acp::state::StartupCause::SandboxLoginRequired {
                tool: Some("claude".to_string()),
                command: None,
                profile: Some(crate::session::config::effective_profile("")),
            })
        )]
    );
    assert!(
        message.contains("aoe sandbox login --tool claude"),
        "{message}"
    );
    let queue = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].id.as_str(), queue[0].text.as_str()),
        ("p-login", "caption")
    );
    assert_eq!(queue[0].attachments.len(), 1);
    assert_eq!(
        state
            .acp_event_store
            .load_pending_attachments_for_ref(&id, "p-login")
            .len(),
        1
    );
    assert_eq!(
        state.session_service.sandbox_login.held_origin(&id),
        Some(crate::server::sandbox_login::LaunchOrigin::Interactive)
    );

    // The session is no longer dormant, so only a rate-limit park reaches `send_turn` again.
    assert!(state.acp_supervisor.publish_stopped_if_seq(
        &id,
        crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
        2,
    ));
    let response = acp_prompt(
        State(Arc::clone(&state)),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        send_now_req("caption", "p-login"),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body(response).await["queued_id"], "p-login");
    assert_eq!(
        guidance().len(),
        1,
        "a session already held gets no second banner"
    );
    let queue = state.session_service.queued_prompts_snapshot(&id).await;
    assert_eq!(
        queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
        ["p-login"]
    );

    assert_eq!(
        state.instances.read().await[0]
            .pending_initial_turn
            .as_ref()
            .map(|t| t.text.as_str()),
        Some("run the nightly task")
    );
    assert!(
        !published(&state, &id, |e| matches!(e, Event::UserPromptSent { .. })),
        "nothing reached the transcript"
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
            let _ = std::fs::write(&self.0, "");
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

#[tokio::test]
async fn resolve_approval_pane_unverifiable_returns_503_with_code() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let id = "pane-unverifiable-http".to_string();
    let mut inst = crate::session::Instance::new(&id, "/tmp");
    inst.id = id.clone();
    inst.view = crate::session::View::Terminal;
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
        let _ = self.0.kill();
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
        let _ = std::fs::remove_dir_all(crate::hooks::hook_base_path().join(&self.id));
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
        inst.view = crate::session::View::Terminal;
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
    let _ = fixture.pane.as_ref().unwrap().0.kill();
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
