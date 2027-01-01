//! The structured view HTTP client against the real server.

use std::time::Duration;

use reqwest::StatusCode;

use super::api::acp_replay;
use super::{test_support, AppState};
use crate::acp::client::passphrase_session::PassphraseSessionCache;
use crate::acp::client::{HttpClient, HttpError};
use crate::acp::protocol::ReplayResponse;
use crate::daemon::{DaemonEndpoint, Source};

fn endpoint(base: &str, token: Option<&str>) -> DaemonEndpoint {
    DaemonEndpoint::new(base.to_string(), token.map(str::to_string), Source::Env)
}

async fn serve(state: std::sync::Arc<AppState>) -> (HttpClient, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = test_support::build_router_for_test(state.clone());
    let shutdown = state.shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .unwrap();
    });
    (HttpClient::new(endpoint(&base, None)).unwrap(), server)
}

#[tokio::test]
async fn replay_streams_large_pages_and_individual_tool_rows() {
    use crate::acp::state::{Event, ToolOutputBlock};
    use axum::{middleware, response::IntoResponse, routing::get, Router};
    use futures_util::StreamExt;

    let baseline = crate::session::Instance::new("baseline", "/tmp");
    let large = crate::session::Instance::new("large", "/tmp");
    let baseline_id = baseline.id.clone();
    let large_id = large.id.clone();
    let state = test_support::build_test_app_state(vec![baseline, large]);
    let text = format!("{}end-🦀", "x".repeat(384 * 1024));
    for seq in 1..=64 {
        state
            .acp_event_store
            .record(
                &baseline_id,
                seq,
                &Event::AgentMessageChunk {
                    text: text.clone(),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    state
        .acp_event_store
        .record(
            &baseline_id,
            65,
            &Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let content = format!("{}tool-tail-🦀", "y".repeat(17 * 1024 * 1024));
    let output = vec![ToolOutputBlock::Text {
        text: "structured output".into(),
    }];
    let completed_at = crate::time::Timestamp::from_unix_secs(1_700_000_000).unwrap();
    state
        .acp_event_store
        .record(
            &large_id,
            1,
            &Event::ToolCallCompleted {
                tool_call_id: "tool".into(),
                is_error: false,
                content: content.clone(),
                output: output.clone(),
                completed_at,
                async_subagent: false,
                output_redacted: false,
                subagent_report_id: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();

    for chunked in [false, true] {
        let mut app = Router::new()
            .route("/api/sessions/{id}/acp/replay", get(acp_replay))
            .with_state(state.clone());
        if chunked {
            app = app.layer(middleware::map_response(
                |response: axum::response::Response| async {
                    let (mut parts, body) = response.into_parts();
                    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                    let chunks = body.into_data_stream().flat_map(|chunk| {
                        let chunks: Vec<_> = match chunk {
                            Ok(bytes) => (0..bytes.len())
                                .step_by(16 * 1024)
                                .map(|start| {
                                    Ok(bytes.slice(start..(start + 16 * 1024).min(bytes.len())))
                                })
                                .collect(),
                            Err(error) => vec![Err(error)],
                        };
                        futures_util::stream::iter(chunks)
                    });
                    axum::response::Response::from_parts(
                        parts,
                        axum::body::Body::from_stream(chunks),
                    )
                    .into_response()
                },
            ));
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client =
            HttpClient::new(endpoint(&format!("http://{address}"), Some("secret"))).unwrap();

        let probe = client.replay(&baseline_id, 0).await.unwrap();
        assert_eq!(probe.frames.len(), 65);
        assert_eq!(probe.highest_seq, 65);
        drop(probe);
        let replay = client.replay_paged(&baseline_id, 0, 64).await.unwrap();
        assert!(!replay.lost);
        assert_eq!(replay.lowest_seq, Some(1));
        assert_eq!(replay.highest_seq, 65);
        assert_eq!(replay.frames.len(), 65);
        for (index, frame) in replay.frames[..64].iter().enumerate() {
            assert_eq!(frame.session_id, baseline_id);
            assert_eq!(frame.seq, index as u64 + 1);
            let Event::AgentMessageChunk { text: actual, .. } = &*frame.event else {
                panic!("expected message frame");
            };
            assert_eq!(actual, &text);
        }
        assert_eq!(replay.frames[64].seq, 65);
        assert!(
            matches!(&*replay.frames[64].event, Event::Stopped { reason, .. } if reason == "prompt_complete")
        );
        drop(replay);
        let replay = client.replay_page(&large_id, 0, 1).await.unwrap();
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.frames[0].seq, 1);
        assert_eq!(replay.next_cursor, Some(1));
        let Event::ToolCallCompleted {
            tool_call_id,
            is_error,
            content: actual,
            output: actual_output,
            completed_at: actual_time,
            async_subagent,
            ..
        } = &*replay.frames[0].event
        else {
            panic!("expected completed tool");
        };
        assert_eq!(tool_call_id, "tool");
        assert!(!is_error);
        assert_eq!(actual, &content);
        assert_eq!(actual_output, &output);
        assert_eq!(*actual_time, completed_at);
        assert!(!async_subagent);
        drop(replay);
        let response = reqwest::get(format!(
            "http://{address}/api/sessions/{baseline_id}/acp/replay?since=0&limit=64"
        ))
        .await
        .unwrap();
        if chunked {
            assert_eq!(response.content_length(), None);
        } else {
            assert!(response.content_length().unwrap() > 16 * 1024 * 1024);
        }
        let error = crate::daemon::decode_json::<ReplayResponse>(response)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::daemon::DaemonClientError::ResponseTooLarge { .. }
        ));
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn retained_replay_preserves_reducer_state_across_pages() {
    use crate::acp::{
        approvals::Nonce,
        elicitations::Elicitation,
        state::{Event, ToolCall},
        transcript::TranscriptRowKind,
    };
    use axum::{routing::get, Router};
    let inst = crate::session::Instance::new("retained state", "/tmp");
    let id = inst.id.clone();
    let state = test_support::build_test_app_state(vec![inst]);
    let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
    let completed = |tool_call_id: &str| Event::ToolCallCompleted {
        tool_call_id: tool_call_id.into(),
        is_error: false,
        content: String::new(),
        output: Vec::new(),
        completed_at: at,
        async_subagent: false,
        output_redacted: false,
        subagent_report_id: None,
    };
    let events = [
        Event::AgentMessageChunk {
            text: "first".into(),
            message_id: Some("a".into()),
        },
        Event::AgentMessageChunk {
            text: " continuation".into(),
            message_id: Some("a".into()),
        },
        Event::AgentMessageChunk {
            text: "second".into(),
            message_id: Some("b".into()),
        },
        Event::ToolCallContent {
            tool_call_id: "output".into(),
            content: "retained output".into(),
        },
        completed("output"),
        Event::ToolCallStarted {
            tool_call: ToolCall {
                id: "question".into(),
                name: "Ask".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                prompt: None,
                started_at: at,
                parent_tool_call_id: None,
                memory_recall: None,
                tool_presentation: None,
                diffs: Vec::new(),
            },
        },
        Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce(uuid::Uuid::new_v4().to_string()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: Some("question".into()),
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: at,
                resolved: None,
            },
        },
        completed("question"),
        Event::ToolCallContent {
            tool_call_id: "orphan".into(),
            content: "old orphan output".into(),
        },
        Event::ToolCallContent {
            tool_call_id: "orphan".into(),
            content: "latest orphan output".into(),
        },
    ];
    for (index, event) in events.iter().enumerate() {
        state
            .acp_event_store
            .record(
                &id,
                index as u64 + 1,
                event,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let app = Router::new()
        .route("/api/sessions/{id}/acp/replay", get(acp_replay))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClient::new(endpoint(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some("replay-fixture-token"),
    ))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for size in [1, 2, 8] {
        let snapshot = client.replay_retained_paged(&id, size).await.unwrap();
        let rows = snapshot.transcript.rows;
        assert!(!snapshot.incomplete);
        let messages: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::Message)
            .collect();
        assert_eq!(
            messages
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["first", " continuation", "second"]
        );
        assert_eq!(messages[0].group_id, messages[1].group_id);
        assert_ne!(
            messages[1].group_id, messages[2].group_id,
            "page size {size}"
        );
        let output = rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::ToolComplete)
            .unwrap();
        assert_eq!(output.text, "retained output");
        assert!(!rows
            .iter()
            .any(|row| row.tool_call_id.as_deref() == Some("question")));
        assert_eq!(
            snapshot
                .transcript
                .unfinished_outputs
                .iter()
                .map(|output| (output.tool_call_id.as_str(), output.text.as_str()))
                .collect::<Vec<_>>(),
            [("orphan", "latest orphan output")]
        );
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn retained_endpoint_returns_raw_conflict_for_stale_identity() {
    use crate::acp::state::Event;
    use axum::{routing::get, Router};
    let instance = crate::session::Instance::new("stale retained identity", "/tmp");
    let id = instance.id.clone();
    let state = test_support::build_test_app_state(vec![instance]);
    state
        .acp_event_store
        .record(
            &id,
            1,
            &Event::ThinkingStarted,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let app = Router::new()
        .route("/api/sessions/{id}/acp/replay", get(acp_replay))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/api/sessions/{id}/acp/replay",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let initial: serde_json::Value = http
        .get(&url)
        .query(&[("view", "retained")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    state
        .acp_event_store
        .record(
            &id,
            2,
            &Event::ThinkingEnded,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let response = http
        .get(&url)
        .query(&[
            ("view", "retained"),
            (
                "history_identity",
                initial["history_identity"].as_str().unwrap(),
            ),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn retained_replay_rejects_content_changes_during_pagination() {
    use crate::acp::{protocol::ReplayQuery, state::Event};
    use axum::{
        extract::{Path, Query, State},
        routing::get,
        Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let inst = crate::session::Instance::new("concurrent retained output", "/tmp");
    let id = inst.id.clone();
    let state = test_support::build_test_app_state(vec![inst]);
    for seq in 1..=3 {
        state
            .acp_event_store
            .record(
                &id,
                seq,
                &Event::AgentMessageChunk {
                    text: format!("retained-{seq}\n\n"),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let appended = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/api/sessions/{id}/acp/replay",
            get({
                let appended = appended.clone();
                move |State(state): State<Arc<AppState>>,
                      Path(id): Path<String>,
                      Query(q): Query<ReplayQuery>| {
                    let appended = appended.clone();
                    async move {
                        if q.since == 2 && !appended.swap(true, Ordering::SeqCst) {
                            state
                                .acp_event_store
                                .record(
                                    &id,
                                    4,
                                    &Event::AgentMessageChunk {
                                        text: "retained-4".into(),
                                        message_id: None,
                                    },
                                    &crate::acp::event_sender::EventMetadata::history(),
                                )
                                .unwrap();
                        }
                        acp_replay(State(state), Path(id), Query(q)).await
                    }
                }
            }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClient::new(endpoint(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some("replay-fixture-token"),
    ))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let error = client.replay_retained_paged(&id, 2).await.unwrap_err();
    assert!(appended.load(Ordering::SeqCst));
    assert!(matches!(error, HttpError::Server { status, .. } if status == StatusCode::CONFLICT));
    let next = client.replay_retained_paged(&id, 2).await.unwrap();
    assert_eq!(next.highest_seq, 4);
    assert!(next
        .transcript
        .rows
        .iter()
        .any(|row| row.text.contains("retained-4")));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn retained_snapshot_tolerates_appends_and_stays_inside_the_first_high_water_mark() {
    use crate::acp::{protocol::ReplayQuery, state::Event};
    use axum::{
        extract::{Path, Query, State},
        routing::get,
        Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let inst = crate::session::Instance::new("append tolerant snapshot", "/tmp");
    let id = inst.id.clone();
    let state = test_support::build_test_app_state(vec![inst]);
    let chunk = |text: String| Event::AgentMessageChunk {
        text,
        message_id: None,
    };
    for seq in 1..=3 {
        state
            .acp_event_store
            .record(
                &id,
                seq,
                &chunk(format!("retained-{seq}\n\n")),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let appended = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/api/sessions/{id}/acp/replay",
            get({
                let appended = appended.clone();
                move |State(state): State<Arc<AppState>>,
                      Path(id): Path<String>,
                      Query(q): Query<ReplayQuery>| {
                    let appended = appended.clone();
                    async move {
                        if q.since == 2 && !appended.swap(true, Ordering::SeqCst) {
                            state
                                .acp_event_store
                                .record(
                                    &id,
                                    4,
                                    &chunk("retained-4".into()),
                                    &crate::acp::event_sender::EventMetadata::history(),
                                )
                                .unwrap();
                        }
                        acp_replay(State(state), Path(id), Query(q)).await
                    }
                }
            }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClient::new(endpoint(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some("replay-fixture-token"),
    ))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let snapshot = client
        .replay_retained_snapshot_since(&id, 0, 2)
        .await
        .unwrap();
    assert!(appended.load(Ordering::SeqCst));
    assert_eq!(snapshot.highest_seq, 3);
    assert!(!snapshot.incomplete);
    let text: String = snapshot
        .transcript
        .rows
        .iter()
        .map(|row| row.text.as_str())
        .collect();
    assert!(text.contains("retained-3"), "{text}");
    assert!(!text.contains("retained-4"), "{text}");
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn retained_replay_marks_pinned_sequence_gaps() {
    use crate::acp::{event_store::EventStore, state::Event};
    use axum::{routing::get, Router};
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        EventStore::open(&dir.path().join("events.db"), 3, Default::default()).unwrap(),
    );
    let inst = crate::session::Instance::new("pinned metadata", "/tmp");
    let id = inst.id.clone();
    store
        .record(
            &id,
            1,
            &Event::AvailableCommandsUpdated {
                commands: Vec::new(),
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    for seq in 2..=20 {
        store
            .record(
                &id,
                seq,
                &Event::AgentMessageChunk {
                    text: format!("message-{seq}"),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    assert_eq!(
        store
            .replay_from(&id, 0)
            .unwrap()
            .iter()
            .map(|frame| frame.seq)
            .collect::<Vec<_>>(),
        [1, 18, 19, 20]
    );
    let state = test_support::build_test_app_state_impl_with_event_store(
        vec![inst],
        Vec::new(),
        Vec::new(),
        None,
        Some(store),
        |_| {},
        std::convert::identity,
    );
    let app = Router::new()
        .route("/api/sessions/{id}/acp/replay", get(acp_replay))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClient::new(endpoint(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some("replay-fixture-token"),
    ))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for size in [1, 2, 10] {
        let replay = client.replay_retained_paged(&id, size).await.unwrap();
        let rows = replay.transcript.rows;
        assert!(replay.incomplete, "page size {size}");
        assert_eq!(
            rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["message-18", "message-19", "message-20"]
        );
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

/// Against the real router, a bearer alone is refused on a token-plus-passphrase
/// daemon, and the fallback login must itself carry the bearer.
#[tokio::test]
#[serial_test::serial]
async fn a_bearer_falls_back_to_a_passphrase_login_on_a_real_router() {
    let mut _env = test_support::RuntimeEnvGuard::read_lock();
    let dir = tempfile::tempdir().unwrap();
    _env.bind(dir.path());
    let phrase = "http client second factor";
    let token = "b".repeat(64);
    let _phrase = crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
    let mut row = crate::session::Instance::new("Original", "/tmp/isolated-pin");
    row.source_profile = "main".into();
    let storage = crate::session::Storage::new_unwatched("main").unwrap();
    storage
        .update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })
        .unwrap();
    let state = test_support::build_test_app_state_with_policy_configured(
        vec![row],
        vec!["127.0.0.1".into()],
        Vec::new(),
        Some(token.clone()),
        |state| {
            state.login_manager =
                std::sync::Arc::new(super::login::LoginManager::new(Some(phrase)));
        },
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    storage
        .update(|rows, _| {
            rows[0].title = "Renamed on disk".into();
            Ok(())
        })
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = test_support::build_router_for_test(state.clone());
    let shutdown = state.shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .unwrap();
    });
    let client = HttpClient::new(endpoint(&base, Some(&token))).unwrap();
    // Listing recovers from the refused bearer, then reuses the cached login.
    client.list_sessions(None).await.unwrap();
    client.list_sessions(None).await.unwrap();
    client.health_check().await.unwrap();
    assert_eq!(
        state.login_manager.device_snapshot(None).await.len(),
        1,
        "one login, then the cached session"
    );
    // Forget the login, also on disk, so the mutation client has to log in itself.
    PassphraseSessionCache::default().invalidate(&endpoint(&base, Some(&token)));
    let client = HttpClient::new(endpoint(&base, Some(&token))).unwrap();
    use crate::daemon::{DaemonClientError, SessionLookupError, UpdatePinBody};
    let (daemon, _, before) = client.runtime_mutation_client().await.unwrap();
    let selection = |selector: &str, select_pinned| UpdatePinBody::Scoped {
        profile: "main".into(),
        selector: selector.into(),
        select_pinned,
    };
    assert!(matches!(
        daemon
            .set_pin_by_selector(&selection("Original", true), &before)
            .await,
        Err(DaemonClientError::PinSelection(
            SessionLookupError::NotFound
        ))
    ));
    for pinned in [true, false, false] {
        let (_, before) = daemon.runtime_info_with_cursor().await.unwrap();
        let outcome = daemon
            .set_pin_by_selector(&selection("Renamed on disk", pinned), &before)
            .await
            .unwrap();
        assert_eq!(outcome.title, "Renamed on disk");
        assert_eq!(storage.load().unwrap()[0].is_pinned(), pinned);
    }
    state.shutdown.cancel();
    server.await.unwrap();
}

/// The three sandbox image calls against the real router, naming the watched image after the
/// machine default moved on. A stand-in flight is the pull, so no runtime is run.
#[tokio::test]
#[serial_test::serial]
async fn sandbox_image_status_pull_and_cancel_round_trip() {
    use crate::containers::image_pull::{self, PullState};
    const IMAGE: &str = "aoe-test/http-client-pull:latest";
    const OTHER: &str = "aoe-test/http-client-other:latest";
    let _app = crate::session::test_support::isolate_app_dir();
    crate::session::update_config(|c| {
        c.updates.update_check_mode = crate::session::config::UpdateCheckMode::Off;
        c.sandbox.allow_image_pull = true;
        c.sandbox.default_image = Some(IMAGE.into());
    })
    .unwrap();
    let state = test_support::build_test_app_state(Vec::new());
    let (client, server) = serve(state.clone()).await;
    let status = client.sandbox_image_status(false, "").await.unwrap();
    assert_eq!(status.image, IMAGE);
    assert_eq!(status.pull, PullState::Idle);
    assert_eq!(status.pull_blocked, None);
    assert!(
        status.pull_command.contains(IMAGE),
        "{}",
        status.pull_command
    );

    let runtime =
        crate::containers::ContainerRuntime::from(crate::session::ContainerRuntimeName::default());
    let key = image_pull::PullKey {
        runtime: runtime.display_name(),
        image: IMAGE.into(),
    };
    // Ends by itself at the deadline, so a broken cancel fails the test instead of leaving
    // the router's waiter blocked through the runtime's shutdown.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let flight = image_pull::join_with(key, move |pull| {
        while !pull.kill.is_cancelled() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(crate::containers::error::DockerError::Cancelled(
            "pull".into(),
        ))
    });
    let id = flight.flight_id();
    let started = client.sandbox_image_pull("").await.unwrap();
    assert_eq!(started.pull, PullState::Running(Default::default()));
    assert_eq!(
        started.flight,
        Some(id),
        "the reply names the pull it joined"
    );
    // The default moves on; a profile still uses the watched image, so it stays configured.
    crate::session::create_profile("work").unwrap();
    crate::session::update_profile_config("work", |p| {
        p.overrides.insert(
            "sandbox".into(),
            serde_json::json!({ "default_image": IMAGE }),
        );
        Ok(())
    })
    .unwrap();
    crate::session::update_config(|c| c.sandbox.default_image = Some(OTHER.into())).unwrap();
    assert_eq!(
        client.sandbox_image_status(false, "").await.unwrap().pull,
        PullState::Idle,
        "the default image isn't pulling"
    );
    let status = client.sandbox_image_status(false, IMAGE).await.unwrap();
    assert!(matches!(status.pull, PullState::Running(_)));
    assert_eq!(status.flight, Some(id));
    // A cancel naming another flight is refused, and this pull runs on.
    assert!(matches!(
        client.sandbox_image_cancel(IMAGE, Some(id + 1)).await,
        Err(HttpError::Server { status, ref body })
            if status == reqwest::StatusCode::CONFLICT && body == "pull_replaced"
    ));
    assert_eq!(
        client
            .sandbox_image_cancel(IMAGE, Some(id))
            .await
            .unwrap()
            .pull,
        PullState::Cancelled
    );
    assert!(matches!(
        client.sandbox_image_pull("aoe-test/not-configured:latest").await,
        Err(HttpError::Server { status, ref body })
            if status == reqwest::StatusCode::BAD_REQUEST && body.contains("unknown_image")
    ));
    assert!(flight
        .wait(&tokio_util::sync::CancellationToken::new())
        .is_err());
    state.shutdown.cancel();
    server.await.unwrap();

    let read_only =
        test_support::build_test_app_state_configured(Vec::new(), |s| s.read_only = true);
    let (client, server) = serve(read_only.clone()).await;
    assert_eq!(
        client
            .sandbox_image_status(false, "")
            .await
            .unwrap()
            .pull_blocked
            .as_deref(),
        Some("read_only")
    );
    assert!(matches!(
        client.sandbox_image_pull("").await,
        Err(HttpError::ReadOnly)
    ));
    read_only.shutdown.cancel();
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn doctor_reads_what_the_daemon_launches_over_http() {
    let _app = crate::session::test_support::isolate_app_dir();
    let bin = tempfile::tempdir().unwrap();
    let tool = bin.path().join("opencode");
    crate::session::test_support::write_script(&tool, "");
    let _env = crate::session::test_support::EnvGuard::set(&[("PATH", bin.path())]);
    let state = test_support::build_test_app_state(Vec::new());
    let (client, server) = serve(state).await;
    let launches = client.acp_launches().await.unwrap();
    server.abort();
    assert_eq!(launches.core_pins, crate::acp::version_probe::core_pins());
    let launches = launches.path_tools;
    assert_eq!(launches["opencode"].path.as_deref(), tool.to_str());
    assert_eq!(
        launches["opencode"].search_path.as_deref(),
        bin.path().to_str()
    );
}
