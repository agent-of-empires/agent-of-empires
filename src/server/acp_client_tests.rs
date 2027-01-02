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

#[derive(Debug)]
struct RouterReply {
    method: reqwest::Method,
    route: Option<axum::extract::MatchedPath>,
    status: StatusCode,
    body: axum::body::Bytes,
}

impl RouterReply {
    #[track_caller]
    fn assert_next(
        replies: &mut tokio::sync::mpsc::UnboundedReceiver<Self>,
        call: &str,
        expected_route: &str,
        refusal: Option<(StatusCode, &str)>,
    ) -> reqwest::Method {
        // The middleware records the reply before returning it to the client.
        let reply = replies.try_recv().unwrap_or_else(|error| {
            panic!("{call}: no router reply for {expected_route}: {error}")
        });
        let route = reply.route.as_ref().map(axum::extract::MatchedPath::as_str);
        let status = reply.status;
        let body = String::from_utf8_lossy(&reply.body);
        assert_eq!(
            route,
            Some(expected_route),
            "{call}: wrong matched path; HTTP {status}: {body}"
        );
        if let Some((expected_status, marker)) = refusal {
            assert_eq!(status, expected_status, "{call} ({expected_route}): {body}");
            assert!(
                !marker.is_empty() && body.contains(marker),
                "{call} ({expected_route}): expected domain error {marker:?}; got {body}"
            );
        } else {
            assert!(
                status.is_success(),
                "{call} ({expected_route}): HTTP {status}: {body}"
            );
        }
        Self::assert_no_reply(replies, call);
        reply.method
    }

    #[track_caller]
    fn assert_no_reply(replies: &mut tokio::sync::mpsc::UnboundedReceiver<Self>, call: &str) {
        if let Ok(reply) = replies.try_recv() {
            panic!("{call}: unexpected additional router reply: {reply:?}");
        }
    }
}

async fn serve_observed_client_router(
    state: std::sync::Arc<AppState>,
    token: &str,
) -> (
    HttpClient,
    tokio::sync::mpsc::UnboundedReceiver<RouterReply>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    // Observe the production router without replacing handlers or bypassing middleware.
    let app = test_support::build_router_for_test(state.clone()).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let tx = tx.clone();
            async move {
                let method = request.method().clone();
                let route = request
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .cloned();
                let (parts, body) = next.run(request).await.into_parts();
                let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                tx.send(RouterReply {
                    method,
                    route,
                    status: parts.status,
                    body: body.clone(),
                })
                .unwrap();
                axum::response::Response::from_parts(parts, axum::body::Body::from(body))
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClient::new(endpoint(
        &format!("http://{}", listener.local_addr().unwrap()),
        Some(token),
    ))
    .unwrap();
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
    (client, rx, server)
}

/// The broad table shares a real authenticated router and stored sessions. Refusals happen
/// after extraction, not at an auth/read-only gate; matched routes distinguish domain 404s.
#[tokio::test]
#[serial_test::serial]
async fn every_http_client_method_reaches_the_real_router() {
    use crate::acp::elicitations::ElicitationResolution;
    use crate::acp::protocol::{ApprovalDecisionWire, StopAcpWorkerBody};
    use crate::daemon::{ApplyUpdateBody, InstallPreviewBody, StartInstallBody};
    use reqwest::Method;
    use serde_json::json;

    // Keep the app dir isolated through the registry reload (locals drop in reverse order).
    let _app = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let project = tempfile::tempdir().unwrap();
    let _env = crate::session::test_support::EnvGuard::set(&[("PATH", project.path())])
        .and_unset(&["AOE_DAEMON_PASSPHRASE"]);
    crate::session::update_config(|config| {
        config.updates.update_check_mode = crate::session::config::UpdateCheckMode::Off;
        config.sandbox.allow_image_pull = true;
    })
    .unwrap();
    let mut terminal = crate::session::Instance::new("terminal", project.path().to_str().unwrap());
    terminal.source_profile = "default".into();
    let terminal_id = terminal.id.clone();
    let mut structured =
        crate::session::Instance::new("structured", project.path().to_str().unwrap());
    structured.source_profile = "default".into();
    structured.runtime = crate::session::View::Structured;
    structured.status = crate::session::Status::Stopped;
    structured.acp_session_id = Some("contract-conversation".into());
    let id = structured.id.clone();
    const TOKEN: &str = "http-client-contract-token";
    let state = test_support::build_test_app_state_with_policy(
        vec![terminal, structured],
        vec!["127.0.0.1".into()],
        Vec::new(),
        Some(TOKEN.into()),
    );
    test_support::seed_native_rows_for_test(&state).await;
    let (client, mut replies, server) = serve_observed_client_router(state.clone(), TOKEN).await;
    macro_rules! observed {
        ($call:expr, $route:expr, $refusal:expr) => {{
            let result = $call.await;
            RouterReply::assert_next(&mut replies, stringify!($call), $route, $refusal);
            result
        }};
    }
    macro_rules! routed {
        ($call:expr, $route:expr $(,)?) => {
            observed!($call, $route, None)
                .unwrap_or_else(|error| panic!("{}: {error:?}", stringify!($call)))
        };
        ($call:expr, $route:expr, $status:ident, $marker:expr $(,)?) => {
            observed!($call, $route, Some((StatusCode::$status, $marker)))
                .err()
                .unwrap_or_else(|| panic!("{}: expected a client error", stringify!($call)))
        };
    }

    const SESSIONS: &str = "/api/sessions";
    routed!(client.health_check(), SESSIONS);
    assert!(routed!(client.list_sessions(None), SESSIONS)
        .sessions
        .iter()
        .any(|row| row.id == id));
    assert_eq!(
        routed!(client.session_view_info(&id), SESSIONS).paths.id,
        id
    );
    assert_eq!(
        routed!(client.session_surfaces(&id), "/api/sessions/{id}/surfaces")
            .structured
            .prompt,
        "worker"
    );
    // With bearer-only auth the constructors are local; each returned client lists sessions.
    let daemon = client.daemon_client().await.unwrap();
    RouterReply::assert_no_reply(&mut replies, "daemon_client");
    let single_attempt = client.single_attempt_daemon_client().await.unwrap();
    RouterReply::assert_no_reply(&mut replies, "single_attempt_daemon_client");
    for daemon in [daemon, single_attempt] {
        routed!(daemon.list_sessions(None), SESSIONS);
    }
    routed!(client.runtime_mutation_client(), "/api/runtime");
    client.forget_passphrase_session().await;
    RouterReply::assert_no_reply(&mut replies, "forget_passphrase_session");
    const ABOUT: &str = "/api/about";
    routed!(client.compaction_reminder(), ABOUT);
    routed!(client.show_message_times(), ABOUT);
    routed!(client.notice_policy(), ABOUT);
    routed!(client.acp_launches(), "/api/acp/launches");
    // The empty history makes each paged wrapper issue just one request.
    const REPLAY: &str = "/api/sessions/{id}/acp/replay";
    routed!(client.replay(&id, 0), REPLAY);
    routed!(client.replay_page(&id, 0, 10), REPLAY);
    routed!(client.replay_retained_page(&id, 0, 10, None), REPLAY);
    routed!(client.replay_paged(&id, 0, 10), REPLAY);
    assert!(
        routed!(client.replay_rows_before(&id, u64::MAX, 10), REPLAY)
            .rows
            .expect("rows replay must select the row response shape")
            .is_empty()
    );
    routed!(client.replay_retained_paged(&id, 10), REPLAY);
    routed!(client.replay_retained_snapshot_since(&id, 0, 10), REPLAY);
    assert!(routed!(client.files(&id), "/api/sessions/{id}/acp/files")
        .files
        .is_empty());
    assert!(matches!(
        routed!(
            client.prompt(
                &id,
                "hello",
                Some("contract-prompt"),
                true,
                crate::daemon::PromptOrigin::Tui
            ),
            "/api/sessions/{id}/acp/prompt",
            CONFLICT,
            "no_revive"
        ),
        HttpError::RevivalRequired
    ));
    routed!(
        client.send_message(&terminal_id, "", true),
        "/api/sessions/{id}/send",
        BAD_REQUEST,
        "message_empty"
    );
    const NO_WORKER: &str = "session has no running structured view";
    routed!(
        client.cancel(&id, None),
        "/api/sessions/{id}/acp/cancel",
        NOT_FOUND,
        NO_WORKER
    );
    routed!(
        client.cancel_host_prompt(&id, Some(uuid::Uuid::new_v4())),
        "/api/sessions/{id}/acp/cancel",
        CONFLICT,
        "worker changed before the stop claimed it"
    );
    assert!(matches!(
        routed!(
            client.cancel(&id, Some(1)),
            "/api/sessions/{id}/acp/cancel/{if_turn_seq}",
            CONFLICT,
            "stale_target"
        ),
        HttpError::StaleTarget { .. }
    ));
    for body in [StopAcpWorkerBody::stop(0), StopAcpWorkerBody::kill()] {
        assert_eq!(
            routed!(
                client.stop_acp_worker(&id, body),
                "/api/sessions/{id}/acp/stop-worker"
            ),
            None
        );
    }
    routed!(
        client.restart_acp(&terminal_id),
        "/api/sessions/{id}/acp/restart",
        CONFLICT,
        "not_structured"
    );
    routed!(
        client.cancel_subagent(&id, "child:with space"),
        "/api/sessions/{id}/acp/subagents/{child_id}/cancel",
        NOT_FOUND,
        NO_WORKER
    );
    routed!(
        client.set_mode(&id, "plan"),
        "/api/sessions/{id}/acp/mode",
        NOT_FOUND,
        NO_WORKER
    );
    routed!(
        client.set_config_option(&id, "model", "contract-model"),
        "/api/sessions/{id}/acp/config-option",
        NOT_FOUND,
        NO_WORKER
    );
    routed!(
        client.switch_agent(
            &id,
            "contract-missing-agent",
            Some("model"),
            Some("handoff")
        ),
        "/api/sessions/{id}/acp/switch-agent",
        BAD_REQUEST,
        "unknown structured view agent"
    );
    routed!(
        client.switch_provider(&terminal_id, "api"),
        "/api/sessions/{id}/acp/switch-provider",
        CONFLICT,
        "not_structured"
    );
    // Already in the requested view: no worker, shell or adapter is started.
    routed!(client.acp_enable(&id), "/api/sessions/{id}/acp/enable");
    routed!(
        client.acp_disable(&terminal_id),
        "/api/sessions/{id}/acp/disable"
    );

    for prompt in ["edit:with space", "keep"] {
        state
            .session_service
            .enqueue_prompt(
                &id,
                prompt.into(),
                "original".into(),
                Vec::new(),
                None,
                Default::default(),
            )
            .await
            .unwrap();
    }
    const QUEUE: &str = "/api/sessions/{id}/queue";
    assert_eq!(routed!(client.queue_list(&id), QUEUE).len(), 2);
    routed!(
        client.queue_edit(&id, "edit:with space", "edited"),
        "/api/sessions/{id}/queue/{promptId}"
    );
    assert_eq!(
        routed!(client.queue_list(&id), QUEUE)[0].entry.text,
        "edited"
    );
    routed!(client.queue_clear(&id, &["edit:with space"]), QUEUE);
    let remaining = routed!(client.queue_list(&id), QUEUE);
    assert_eq!(
        remaining
            .iter()
            .map(|row| row.entry.id.as_str())
            .collect::<Vec<_>>(),
        ["keep"]
    );

    routed!(client.plugin_ui_state(), "/api/plugins/ui-state");
    routed!(client.plugin_commands(), "/api/plugins/commands");
    const PLUGIN: &str = "contract.missing";
    assert!(matches!(
        routed!(
            client.invoke_plugin_command("plugin.contract.missing.command", &id),
            "/api/plugins/commands/{fqid}/invoke",
            NOT_FOUND,
            "unknown_command"
        ),
        HttpError::PluginCommandNotFound
    ));
    routed!(
        client.set_plugin_enabled(PLUGIN, false),
        "/api/plugins/{id}/enabled",
        BAD_REQUEST,
        "plugin_error"
    );
    routed!(
        client.call_plugin_provider(PLUGIN, "example", &json!({"session_id": id})),
        "/api/plugins/{id}/provider-calls/{name}",
        SERVICE_UNAVAILABLE,
        "no_host"
    );
    routed!(
        client.restart_plugin_worker(PLUGIN),
        "/api/plugins/{id}/worker/restart"
    );
    routed!(
        client.push_suggestion(&json!({"title": "Contract", "prompt": "Do not launch"})),
        "/api/suggestions/push",
        SERVICE_UNAVAILABLE,
        "unavailable"
    );
    let source = "gh:missing-slash";
    routed!(
        client.preview_plugin_install(&InstallPreviewBody {
            source: source.into(),
            dev: false
        }),
        "/api/plugins/install/preview",
        BAD_REQUEST,
        "invalid_source"
    );
    routed!(
        client.install_plugin(&StartInstallBody {
            source: source.into(),
            dev: false,
            expected_fingerprint: "contract".into()
        }),
        "/api/plugins/install",
        BAD_REQUEST,
        "invalid_source"
    );
    routed!(
        client.preview_plugin_update(PLUGIN),
        "/api/plugins/{id}/update/preview",
        BAD_GATEWAY,
        "preview_failed"
    );
    // Unknown plugins fail locally before fetching or executing anything. Drain each real job
    // before submitting the next, rather than racing the registry's single-job admission.
    const PLUGIN_JOB: &str = "/api/plugins/jobs/{job_id}";
    let job = routed!(
        client.update_plugin(
            PLUGIN,
            &ApplyUpdateBody {
                expected_fingerprint: None
            }
        ),
        "/api/plugins/{id}/update/apply"
    );
    test_support::drain_runtime_work_for_test(&state).await;
    assert!(matches!(
        routed!(client.plugin_job(&job.job_id), PLUGIN_JOB)
            .job
            .status,
        crate::daemon::PluginJobStatus::Failed { .. }
    ));
    let job = routed!(
        client.uninstall_plugin(PLUGIN),
        "/api/plugins/{id}/uninstall"
    );
    test_support::drain_runtime_work_for_test(&state).await;
    assert!(matches!(
        routed!(client.plugin_job(&job.job_id), PLUGIN_JOB)
            .job
            .status,
        crate::daemon::PluginJobStatus::Failed { .. }
    ));
    routed!(
        client.plugin_job("missing:with space"),
        PLUGIN_JOB,
        NOT_FOUND,
        "job_not_found"
    );

    routed!(
        client.sandbox_image_status(false, ""),
        "/api/sandbox/image-status"
    );
    const IMAGE: &str = "contract/not-configured:latest";
    routed!(
        client.sandbox_image_pull(IMAGE),
        "/api/sandbox/image-pull",
        BAD_REQUEST,
        "unknown_image"
    );
    routed!(
        client.sandbox_image_cancel(IMAGE, Some(1)),
        "/api/sandbox/image-pull/cancel",
        BAD_REQUEST,
        "unknown_image"
    );
    routed!(
        client.sandbox_image_dismiss(&format!("sha256:{}", "a".repeat(64))),
        "/api/sandbox/image-dismiss"
    );
    const LOG_LEVEL: &str = "/api/log-level";
    routed!(client.log_level(None), LOG_LEVEL);
    // Valid extractor payload, invalid semantic value: never change the process-global filter.
    let patch = json!({"level": "contract-invalid-level"});
    routed!(
        client.log_level(Some(&patch)),
        LOG_LEVEL,
        BAD_REQUEST,
        "unknown level"
    );
    routed!(
        client.mutate(Method::PATCH, "/api/log-level", Some(patch.clone())),
        LOG_LEVEL,
        BAD_REQUEST,
        "unknown level"
    );
    routed!(
        client.mutate_with(Method::PATCH, "/api/log-level", |request| request
            .json(&patch)),
        LOG_LEVEL,
        BAD_REQUEST,
        "unknown level"
    );
    routed!(
        client.mutate_coded(Method::PATCH, "/api/log-level", Some(patch.clone())),
        LOG_LEVEL,
        BAD_REQUEST,
        "unknown level"
    );
    routed!(
        client.mutate_coded_within(
            Method::PATCH,
            "/api/log-level",
            Some(patch),
            Duration::from_secs(10)
        ),
        LOG_LEVEL,
        BAD_REQUEST,
        "unknown level"
    );
    // Install only after the workerless contracts above have been exercised.
    state.acp_supervisor.test_insert_worker(&id).await;
    let lease = state.acp_supervisor.running_lease(&id).unwrap();
    {
        let instances = state.instances.read().await;
        let row = instances.iter().find(|row| row.id == id).unwrap();
        state.acp_supervisor.test_bind_native_scope(&lease, row);
    }
    use crate::acp::approvals::ApprovalDecision;
    for (decision, option_id, expected) in [
        (
            ApprovalDecisionWire::Allow,
            Some("reject-once".to_string()),
            Some((ApprovalDecision::Allow, Some("reject-once".to_string()))),
        ),
        (
            ApprovalDecisionWire::Deny,
            None,
            Some((ApprovalDecision::Deny, None)),
        ),
        (ApprovalDecisionWire::Cancelled, None, None),
    ] {
        let answered = state
            .acp_supervisor
            .test_park_approval(&id, "nonce:with space")
            .await;
        routed!(
            client.resolve_approval(&id, "nonce:with space", decision, option_id),
            "/api/sessions/{id}/acp/approvals/{nonce}"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), answered)
                .await
                .expect("HTTP approval must release the parked responder")
                .expect("the worker must receive the explicit decision"),
            expected
        );
    }
    use crate::acp::elicitations::{parse_elicitation, AnswerValue, ElicitationRequest};
    let elicitation = parse_elicitation(
        crate::acp::approvals::Nonce("nonce:with space".into()),
        &ElicitationRequest {
            request: serde_json::from_value(json!({
                "mode": "form", "sessionId": id, "message": "Your name?",
                "requestedSchema": {
                    "type": "object", "required": ["name"],
                    "properties": {"name": {"type": "string"}}
                }
            }))
            .unwrap(),
            field_order: vec!["name".into()],
        },
        crate::time::Timestamp::now(),
    )
    .unwrap();
    let answered = state
        .acp_supervisor
        .test_park_elicitation(&id, elicitation)
        .await;
    routed!(
        client.resolve_elicitation(
            &id,
            "nonce:with space",
            &ElicitationResolution::Accept {
                answers: [("name".into(), AnswerValue::Text("Ada".into()))].into(),
            }
        ),
        "/api/sessions/{id}/acp/elicitations/{nonce}"
    );
    let answer = tokio::time::timeout(Duration::from_secs(5), answered)
        .await
        .expect("HTTP elicitation must release the parked responder")
        .expect("the worker must receive the answer payload");
    assert_eq!(
        serde_json::to_value(answer).unwrap(),
        json!({"action": "accept", "content": {"name": "Ada"}})
    );
    state.shutdown.cancel();
    server.await.unwrap();

    // This GET has no request payload. Refuse terminal access rather than consulting tmux;
    // the matched-path observation still rejects its legacy None-on-404/SPA fallback.
    let state = test_support::build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["127.0.0.1".into()],
        Vec::new(),
        Some(TOKEN.into()),
        |state| state.read_only = true,
    );
    let (client, mut replies, server) = serve_observed_client_router(state.clone(), TOKEN).await;
    let home = client.home_terminal_page().await;
    let method = RouterReply::assert_next(
        &mut replies,
        "client.home_terminal_page()",
        "/api/home-terminal",
        Some((StatusCode::FORBIDDEN, "read_only")),
    );
    assert_eq!(method, Method::GET);
    assert!(home.unwrap().is_none());
    state.shutdown.cancel();
    server.await.unwrap();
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
