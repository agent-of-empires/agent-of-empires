use crate::acp::{
    approvals::Nonce,
    client::HttpClient,
    elicitations::Elicitation,
    event_store::RetainedSourceRead,
    protocol::{RetainedSourceMeta, RetainedSourceQuery, RETAINED_SOURCE_BLOCK_BYTES},
    retained::{
        load::{read, Cancellation},
        Context,
    },
    state::{Event, PromptHandoffFailure, PromptHandoffOutcome, ToolCall},
    transcript::{storage::Rows, TranscriptRowKind},
};
use axum::{
    extract::{Path, Query, State},
    routing::get,
    Router,
};
use std::io;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::runtime::Handle;

struct Snapshot {
    rows: Vec<(TranscriptRowKind, String, String, Option<String>)>,
    unfinished: Vec<(String, String)>,
    incomplete: bool,
    highest: u64,
    attachments: Vec<u64>,
    row_ids: Vec<String>,
    prompt_ids: Vec<Vec<String>>,
    prompt_seqs: Vec<Option<u64>>,
    handoffs: Vec<Option<PromptHandoffFailure>>,
}
fn string(context: &Context, text: pulldown_cmark::disk::TextRef) -> String {
    let mut bytes = Vec::new();
    context.spool.copy_to(text, &mut bytes).unwrap();
    String::from_utf8(bytes).unwrap()
}
async fn snapshot(client: HttpClient, session: String) -> anyhow::Result<Snapshot> {
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || {
        let loaded = read(&client, &session, &runtime, &Cancellation::default())?;
        let mut rows = Vec::new();
        let mut attachments = Vec::new();
        let mut row_ids = Vec::new();
        let mut prompt_ids = Vec::new();
        let mut prompt_seqs = Vec::new();
        let mut handoffs = Vec::new();
        for position in 0..loaded.invocations.rows.len() {
            if !loaded.invocations.visible(position)? {
                continue;
            }
            let row = loaded.invocations.rows.read(position)?;
            row_ids.push(string(&loaded.context, row.id));
            prompt_seqs.push(row.prompt_seq);
            handoffs.push(
                row.handoff_failure
                    .as_ref()
                    .map(|failure| PromptHandoffFailure {
                        outcome: failure.outcome,
                        reason: string(&loaded.context, failure.reason),
                        attempt: failure.attempt,
                    }),
            );
            prompt_ids.push(
                loaded
                    .context
                    .items(row.merged_prompt_ids)?
                    .map(|value| Ok(string(&loaded.context, loaded.context.text(value?)?)))
                    .collect::<io::Result<Vec<_>>>()?,
            );
            attachments.push(loaded.context.list_length(row.attachments)?);
            rows.push((
                row.kind,
                string(&loaded.context, row.text),
                string(&loaded.context, row.group_id),
                row.tool_call_id.map(|id| string(&loaded.context, id)),
            ));
        }
        let unfinished = loaded
            .projection
            .unfinished
            .iter()
            .map(|output| {
                let output = output?;
                Ok((
                    string(&loaded.context, output.tool_call_id),
                    string(&loaded.context, output.text),
                ))
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Snapshot {
            rows,
            unfinished,
            incomplete: loaded.incomplete,
            highest: loaded.highest_seq,
            attachments,
            row_ids,
            prompt_ids,
            prompt_seqs,
            handoffs,
        })
    })
    .await?
}
async fn serve(router: Router) -> (HttpClient, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = crate::daemon::DaemonEndpoint::new(
        format!("http://{}", listener.local_addr().unwrap()),
        Some("retained-test".into()),
        crate::daemon::Source::Env,
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (HttpClient::new(endpoint).unwrap(), server)
}

#[tokio::test]
async fn retained_queue_drain_retry_preserves_merged_ids_without_duplicate_rows() {
    let instance = crate::session::Instance::new("merged retained prompts", "/tmp");
    let id = instance.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![instance]);
    let prompt = Event::UserPromptSent {
        text: "first\n\nsecond".into(),
        attachments: Vec::new(),
        prompt_id: Some("queued-first".into()),
        merged_prompt_ids: vec!["queued-second".into(), "queued-third".into()],
        synthesized: false,
        origin_plugin: None,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    };
    let failure = PromptHandoffFailure {
        outcome: PromptHandoffOutcome::Refused,
        reason: "é".repeat(RETAINED_SOURCE_BLOCK_BYTES),
        attempt: 1,
    };
    let failed = Event::PromptHandoffFailed {
        row_id: "queued-first".into(),
        failure: failure.clone(),
    };
    state
        .acp_event_store
        .record(
            &id,
            1,
            &prompt,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    state
        .acp_event_store
        .record(
            &id,
            2,
            &failed,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let (client, server) = serve(
        Router::new()
            .route(
                "/api/sessions/{id}/acp/retained-source",
                get(crate::server::api::acp_retained_source),
            )
            .with_state(Arc::clone(&state)),
    )
    .await;
    let first = snapshot(client.clone(), id.clone()).await.unwrap();
    assert_eq!(first.handoffs, [Some(failure)]);
    assert_eq!(first.prompt_seqs, [Some(1)]);
    assert!(!first.incomplete);
    let mut retry = prompt;
    if let Event::UserPromptSent { text, .. } = &mut retry {
        *text = "edited before retry".into();
    }
    state
        .acp_event_store
        .record(
            &id,
            3,
            &retry,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    state
        .acp_event_store
        .record(
            &id,
            4,
            &failed,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let result = snapshot(client, id).await.unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].0, TranscriptRowKind::UserPrompt);
    assert_eq!(result.rows[0].1, "edited before retry");
    assert_eq!(result.prompt_seqs, [Some(3)]);
    assert_eq!(result.handoffs, [None]);
    assert_eq!(result.row_ids, ["queued-first"]);
    assert_eq!(result.prompt_ids, [vec!["queued-second", "queued-third"]]);
    assert!(!result.incomplete);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn retained_blocks_preserve_groups_output_precedence_and_elicitation_removal() {
    let inst = crate::session::Instance::new("retained blocks", "/tmp");
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
    let first = format!("first{}", "é🦀".repeat(16_384));
    let completed = |id: &str| Event::ToolCallCompleted {
        tool_call_id: id.into(),
        is_error: false,
        content: String::new(),
        output: Vec::new(),
        completed_at: at,
        async_subagent: false,
        output_redacted: false,
    };
    let events = [
        Event::AgentMessageChunk {
            text: first.clone(),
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
                nonce: Nonce("n".into()),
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
    let (client, server) = serve(
        Router::new()
            .route(
                "/api/sessions/{id}/acp/retained-source",
                get(crate::server::api::acp_retained_source),
            )
            .with_state(state),
    )
    .await;
    let result = snapshot(client, id).await.unwrap();
    assert!(!result.incomplete);
    let messages = result
        .rows
        .iter()
        .filter(|row| row.0 == TranscriptRowKind::Message)
        .collect::<Vec<_>>();
    assert_eq!(
        messages
            .iter()
            .map(|row| row.1.as_str())
            .collect::<Vec<_>>(),
        [first.as_str(), " continuation", "second"]
    );
    assert_eq!(messages[0].2, messages[1].2);
    assert_ne!(messages[1].2, messages[2].2);
    assert_eq!(
        result
            .rows
            .iter()
            .find(|row| row.0 == TranscriptRowKind::ToolComplete)
            .unwrap()
            .1,
        "retained output"
    );
    assert!(!result
        .rows
        .iter()
        .any(|row| row.3.as_deref() == Some("question")));
    assert_eq!(
        result.unfinished,
        [("orphan".into(), "latest orphan output".into())]
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn retained_read_rejects_content_changes_between_byte_blocks() {
    let inst = crate::session::Instance::new("concurrent retained blocks", "/tmp");
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    state
        .acp_event_store
        .record(
            &id,
            1,
            &Event::AgentMessageChunk {
                text: "retained-1\n".repeat(16_384),
                message_id: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let appended = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/api/sessions/{id}/acp/retained-source",
            get({
                let appended = Arc::clone(&appended);
                move |State(state): State<Arc<crate::server::AppState>>,
                      Path(id): Path<String>,
                      Query(query): Query<RetainedSourceQuery>| {
                    let appended = Arc::clone(&appended);
                    async move {
                        if query.offset != 0 && !appended.swap(true, Ordering::SeqCst) {
                            state
                                .acp_event_store
                                .record(
                                    &id,
                                    2,
                                    &Event::AgentMessageChunk {
                                        text: "retained-2".into(),
                                        message_id: None,
                                    },
                                    &crate::acp::event_sender::EventMetadata::history(),
                                )
                                .unwrap();
                        }
                        crate::server::api::acp_retained_source(
                            State(state),
                            Path(id),
                            Query(query),
                        )
                        .await
                    }
                }
            }),
        )
        .with_state(state);
    let (client, server) = serve(app).await;
    let error = snapshot(client.clone(), id.clone()).await.err().unwrap();
    assert!(appended.load(Ordering::SeqCst));
    assert!(
        matches!(error.downcast_ref::<crate::acp::client::HttpError>(), Some(crate::acp::client::HttpError::Server { status, .. }) if *status == axum::http::StatusCode::CONFLICT)
    );
    let next = snapshot(client, id).await.unwrap();
    assert_eq!(next.highest, 2);
    assert!(next.rows.iter().any(|row| row.1 == "retained-2"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn retained_read_preserves_later_content_after_pinned_sequence_gaps() {
    use crate::acp::event_store::EventStore;
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        EventStore::open(&directory.path().join("events.db"), 3, Default::default()).unwrap(),
    );
    let inst = crate::session::Instance::new("pinned retained blocks", "/tmp");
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
    for sequence in 2..=20 {
        store
            .record(
                &id,
                sequence,
                &Event::AgentMessageChunk {
                    text: format!("message-{sequence}"),
                    message_id: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
        vec![inst],
        Vec::new(),
        Vec::new(),
        None,
        Some(store),
        |_| {},
        std::convert::identity,
    );
    let (client, server) = serve(
        Router::new()
            .route(
                "/api/sessions/{id}/acp/retained-source",
                get(crate::server::api::acp_retained_source),
            )
            .with_state(state),
    )
    .await;
    let result = snapshot(client, id).await.unwrap();
    assert!(result.incomplete);
    assert_eq!(
        result
            .rows
            .iter()
            .map(|row| row.1.as_str())
            .collect::<Vec<_>>(),
        ["message-18", "message-19", "message-20"]
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn persisted_attachment_objects_and_sequences_keep_prompt_and_completeness() {
    use crate::acp::event_store::EventStore;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.db");
    let store = Arc::new(EventStore::open(&path, 0, Default::default()).unwrap());
    let schema = crate::events::Schema::new("acp").unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let forms = [
        serde_json::json!([
            {"id":"image", "mime_type":"image/png", "name":null, "size":12, "kind":"image"},
            {"id":"audio", "mime_type":"audio/wav", "name":"voice.wav", "size":34, "kind":"audio"}
        ]),
        serde_json::json!([
            ["image", "image", "image/png", null, 12],
            ["audio", "audio", "audio/wav", "voice.wav", 34]
        ]),
    ];
    let mut instances = Vec::new();
    for (index, attachments) in forms.into_iter().enumerate() {
        let instance = crate::session::Instance::new(&format!("attachment form {index}"), "/tmp");
        let raw = serde_json::json!({"UserPromptSent":{"text":"PROMPT-CONTENT","attachments":attachments}});
        serde_json::from_value::<Event>(raw.clone())
            .unwrap_or_else(|error| panic!("attachment form {index}: {error}"));
        crate::events::insert_event(&conn, &schema, &instance.id, 1, &raw.to_string(), 0).unwrap();
        instances.push(instance);
    }
    let ids: Vec<_> = instances
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
        instances,
        Vec::new(),
        Vec::new(),
        None,
        Some(store),
        |_| {},
        std::convert::identity,
    );
    let (client, server) = serve(
        Router::new()
            .route(
                "/api/sessions/{id}/acp/retained-source",
                get(crate::server::api::acp_retained_source),
            )
            .with_state(state),
    )
    .await;
    for id in ids {
        let result = snapshot(client.clone(), id).await.unwrap();
        assert!(!result.incomplete);
        assert_eq!(result.highest, 1);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].1, "PROMPT-CONTENT");
        assert_eq!(result.attachments, [2]);
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn malformed_incompatibility_does_not_stop_a_retained_tool() {
    use crate::acp::event_store::EventStore;
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.db");
    let store = Arc::new(EventStore::open(&path, 0, Default::default()).unwrap());
    let schema = crate::events::Schema::new("acp").unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let cases = [
        (json!({}), false),
        (json!({"detail":{"kind":"unknown"}}), false),
        (
            json!({"detail":{"kind":"unsupported_protocol_version","expected":"1","received":"2","install_command":3}}),
            false,
        ),
        (
            json!({"detail":{"kind":"unsupported_protocol_version","expected":"1","received":"2"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"unsupported_protocol_version","expected":"2","received":"1","install_command":"install adapter"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"incompatible_agent_version","package_name":"agent","installed":"1","required":"2","install_command":"install adapter"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"missing_agent_info","expected_package":"agent","install_command":"install adapter","auto_install":true}}),
            true,
        ),
        (
            json!({"detail":{"kind":"mismatched_agent_name","expected":"agent","received":"other","install_command":"install adapter"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"unparseable_agent_version","package_name":"agent","raw_version":"bad","required":"2","install_command":"install adapter"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"invalid_proxy_hello","reason":"missing metadata"}}),
            true,
        ),
        (
            json!({"detail":{"kind":"missing_agent_info","expected_package":"agent","install_command":"install adapter","auto_install":null}}),
            false,
        ),
        (
            json!([{"kind":"unsupported_protocol_version","expected":"1","received":"2"}]),
            true,
        ),
        (
            json!({"detail":["unsupported_protocol_version","1","2",null]}),
            true,
        ),
        (
            json!({"detail":["unsupported_protocol_version","1","2",null,"surplus"]}),
            false,
        ),
    ];
    let mut instances = Vec::new();
    let mut expectations = Vec::new();
    for (index, (payload, valid)) in cases.into_iter().enumerate() {
        let instance = crate::session::Instance::new(&format!("incompatibility {index}"), "/tmp");
        let tool_call = ToolCall {
            id: "pending".into(),
            name: "Run".into(),
            kind: "execute".into(),
            args_preview: "{}".into(),
            prompt: None,
            started_at: crate::time::Timestamp::from_unix_secs(100).unwrap(),
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: None,
            diffs: Vec::new(),
        };
        store
            .record(
                &instance.id,
                1,
                &Event::ToolCallStarted { tool_call },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let raw = json!({"IncompatibleAgent": payload}).to_string();
        assert_eq!(serde_json::from_str::<Event>(&raw).is_ok(), valid, "{raw}");
        crate::events::insert_event(&conn, &schema, &instance.id, 2, &raw, 0).unwrap();
        expectations.push((instance.id.clone(), valid));
        instances.push(instance);
    }
    let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
        instances,
        Vec::new(),
        Vec::new(),
        None,
        Some(store),
        |_| {},
        std::convert::identity,
    );
    let (client, server) = serve(
        Router::new()
            .route(
                "/api/sessions/{id}/acp/retained-source",
                get(crate::server::api::acp_retained_source),
            )
            .with_state(state),
    )
    .await;
    for (index, (id, valid)) in expectations.into_iter().enumerate() {
        let result = snapshot(client.clone(), id).await.unwrap();
        assert_eq!(result.incomplete, !valid, "case {index}");
        assert_eq!(
            result
                .rows
                .iter()
                .any(|row| row.0 == TranscriptRowKind::ToolStopped),
            valid,
            "case {index}"
        );
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn retained_source_endpoint_returns_raw_conflict_for_stale_identity() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let instance = crate::session::Instance::new("stale byte source", "/tmp");
    let id = instance.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![instance]);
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
        .route(
            "/api/sessions/{id}/acp/retained-source",
            get(crate::server::api::acp_retained_source),
        )
        .with_state(state.clone());
    let path = format!("/api/sessions/{id}/acp/retained-source");
    let initial = app
        .clone()
        .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(initial.status(), axum::http::StatusCode::OK);
    let meta: RetainedSourceMeta = serde_json::from_slice(
        initial.headers()[crate::acp::protocol::RETAINED_SOURCE_HEADER].as_bytes(),
    )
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
    let stale = app
        .oneshot(
            Request::builder()
                .uri(format!("{path}?history_identity={}", meta.history_identity))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale.status(), axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn retained_loader_rejects_coherent_successful_blocks_with_distinct_identities() {
    use std::sync::atomic::AtomicUsize;
    let instance = crate::session::Instance::new("mixed source identities", "/tmp");
    let id = instance.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![instance]);
    for sequence in 1..=2 {
        state
            .acp_event_store
            .record(
                &id,
                sequence,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/api/sessions/{id}/acp/retained-source",
            get({
                let calls = Arc::clone(&calls);
                move |State(state): State<Arc<crate::server::AppState>>,
                      Path(id): Path<String>,
                      Query(query): Query<RetainedSourceQuery>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        let mut response = crate::server::api::acp_retained_source(
                            State(state),
                            Path(id),
                            Query(query),
                        )
                        .await;
                        assert_eq!(response.status(), axum::http::StatusCode::OK);
                        if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                            let name = crate::acp::protocol::RETAINED_SOURCE_HEADER;
                            let mut meta: RetainedSourceMeta =
                                serde_json::from_slice(response.headers()[name].as_bytes())
                                    .unwrap();
                            meta.history_identity = "different-successful-snapshot".into();
                            response.headers_mut().insert(
                                name,
                                serde_json::to_string(&meta).unwrap().parse().unwrap(),
                            );
                        }
                        response
                    }
                }
            }),
        )
        .with_state(state);
    let (client, server) = serve(app).await;
    let error = snapshot(client, id).await.err().unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        error
            .to_string()
            .contains("inconsistent retained source metadata"),
        "{error:#}"
    );
    assert!(error
        .downcast_ref::<crate::acp::client::HttpError>()
        .is_none());
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn retained_source_snapshot_does_not_block_publication_and_rejects_stale_identity() {
    use crate::acp::event_store::retained_test_support::{gate_retained_read, RetainedReadStage};
    use crate::acp::supervisor::{BroadcastSink, ChannelSink};
    use axum::{body::Body, http::Request, routing::get, Router};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use tower::ServiceExt;

    let instance = crate::session::Instance::new("concurrent retained source", "/tmp");
    let id = instance.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![instance]);
    let store = Arc::clone(&state.acp_event_store);
    let event = Event::AgentMessageChunk {
        text: "old snapshot bytes".into(),
        message_id: None,
    };
    store
        .record(
            &id,
            1,
            &event,
            &crate::acp::event_sender::EventMetadata::history(),
        )
        .unwrap();
    let expected = serde_json::to_vec(&event).unwrap();
    let (entered, release) = gate_retained_read(&store, &id, RetainedReadStage::Snapshot);
    let reader_store = Arc::clone(&store);
    let reader_id = id.clone();
    let reader = std::thread::spawn(move || {
        reader_store.retained_source(&reader_id, &RetainedSourceQuery::default())
    });
    let deadline = Duration::from_secs(5);
    entered
        .recv_timeout(deadline)
        .expect("source reader must establish its snapshot");
    let (tx, mut broadcasts) = tokio::sync::broadcast::channel(4);
    let sink = ChannelSink::new(tx, Arc::clone(&store));
    let (done, completed) = mpsc::channel();
    let writer_id = id.clone();
    let writer = std::thread::spawn(move || {
        let persisted = sink.publish_persisted(
            "unrelated",
            1,
            &crate::acp::event_sender::AcpEventData::from_host(Event::ThinkingStarted),
        ) && sink.publish_persisted(
            &writer_id,
            2,
            &crate::acp::event_sender::AcpEventData::from_host(Event::ThinkingEnded),
        );
        done.send(persisted).unwrap();
    });
    let publication = completed.recv_timeout(deadline);
    release.send(()).unwrap();
    let result = reader.join().unwrap().unwrap();
    writer.join().unwrap();
    assert!(publication.expect("source snapshot must not block live publication"));
    assert_eq!(broadcasts.try_recv().unwrap().session_id, "unrelated");
    let published = broadcasts.try_recv().unwrap();
    assert_eq!(
        (published.session_id.as_str(), published.seq),
        (id.as_str(), 2)
    );
    assert!(matches!(published.event.as_ref(), Event::ThinkingEnded));
    let RetainedSourceRead::Block { meta, bytes } = result else {
        panic!("coherent source block expected");
    };
    assert_eq!(bytes, expected);
    assert!(bytes.len() <= RETAINED_SOURCE_BLOCK_BYTES);
    assert_eq!(
        (meta.highest_seq, meta.lowest_seq, meta.seq),
        (1, Some(1), Some(1))
    );
    assert!(!meta.omitted && !meta.invalid);
    let RetainedSourceRead::Block { meta: latest, .. } = store
        .retained_source(&id, &RetainedSourceQuery::default())
        .unwrap()
    else {
        panic!("new source snapshot expected");
    };
    assert_eq!(latest.highest_seq, 2);
    assert_ne!(latest.history_identity, meta.history_identity);
    let app = Router::new()
        .route(
            "/api/sessions/{id}/acp/retained-source",
            get(crate::server::api::acp_retained_source),
        )
        .with_state(state);
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/sessions/{id}/acp/retained-source?history_identity={}",
                    meta.history_identity
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn malformed_retained_events_preserve_valid_output_and_report_incompleteness() {
    use crate::acp::{
        client::HttpClient,
        retained::load::{self, Cancellation},
        state::ToolCall,
        transcript::storage::Rows,
    };

    let mut instance = crate::session::Instance::new("invalid retained events", "/tmp");
    instance.trash();
    let session = instance.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![instance]);
    let at = crate::time::Timestamp::from_unix_secs(100).unwrap();
    let events = [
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
        Event::ToolCallContent {
            tool_call_id: "question".into(),
            content: "KEEP-TOOL-OUTPUT".into(),
        },
        Event::ThinkingEnded,
        Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        },
        Event::AgentMessageChunk {
            text: "LATER-CONTENT".into(),
            message_id: None,
        },
    ];
    for (index, event) in events.iter().enumerate() {
        state
            .acp_event_store
            .record(
                &session,
                index as u64 + 1,
                event,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = crate::daemon::DaemonEndpoint::new(
        format!("http://{}", listener.local_addr().unwrap()),
        Some("retained-test".into()),
        crate::daemon::Source::Env,
    );
    let router = axum::Router::new()
        .route(
            "/api/sessions/{id}/acp/retained-source",
            axum::routing::get(crate::server::api::acp_retained_source),
        )
        .with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = HttpClient::new(endpoint).unwrap();
    let mut observations = Vec::new();
    for malformed in [
        r#"{"Bogus":{}}"#,
        r#"{"ElicitationRequested":{"elicitation":{"tool_call_id":"question"}}}"#,
        r#"{"ElicitationRequested":{"elicitation":{"nonce":"n","message":"Pick","tool_call_id":"question","questions":[{"field_key":"q","required":true,"kind":"free_text"}],"requested_at":"1970-01-01T00:01:40Z"}}}"#,
        r#"{"ElicitationResolved":{"nonce":"n","answers":[{"question":"FORGED","answer":"FORGED"}]}}"#,
    ] {
        assert!(serde_json::from_str::<Event>(malformed).is_err());
        state
            .acp_event_store
            .test_replace_event_json(&session, 3, malformed);
        let client = client.clone();
        let session = session.clone();
        let runtime = tokio::runtime::Handle::current();
        let (incomplete, text) = tokio::task::spawn_blocking(move || {
            let loaded = load::read(&client, &session, &runtime, &Cancellation::default())?;
            let mut bytes = Vec::new();
            for index in 0..loaded.invocations.rows.len() {
                if !loaded.invocations.visible(index)? {
                    continue;
                }
                let row = loaded.invocations.rows.read(index)?;
                loaded.context.spool.copy_to(row.text, &mut bytes)?;
            }
            for output in loaded.projection.unfinished.iter() {
                loaded.context.spool.copy_to(output?.text, &mut bytes)?;
            }
            anyhow::Ok((loaded.incomplete, String::from_utf8(bytes)?))
        })
        .await
        .unwrap()
        .unwrap();
        observations.push((
            malformed,
            incomplete,
            text.contains("KEEP-TOOL-OUTPUT"),
            text.contains("LATER-CONTENT"),
            !text.contains("FORGED"),
        ));
    }
    server.abort();
    let _ = server.await;
    assert!(
        observations
            .iter()
            .all(|(_, incomplete, tool, later, no_forged)| *incomplete
                && *tool
                && *later
                && *no_forged),
        "{observations:?}"
    );
}
