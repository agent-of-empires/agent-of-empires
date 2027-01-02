use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    Request, Response,
};
use std::{
    convert::Infallible,
    future::{poll_fn, Future},
    task::Poll,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinHandle;

type TestResponse = Response<Full<Bytes>>;

fn reply(
    status: u16,
    headers: impl IntoIterator<Item = (&'static str, &'static str)>,
    body: impl Into<Bytes>,
) -> TestResponse {
    let mut response = Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    response.body(Full::new(body.into())).unwrap()
}

async fn serve_stream<S, H, F>(stream: S, handler: H)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = TestResponse> + Send + 'static,
{
    let handler = std::sync::Mutex::new(Some(handler));
    let service = hyper::service::service_fn(move |request| {
        let handler = handler
            .lock()
            .unwrap()
            .take()
            .expect("one request per fixture connection");
        async move { Ok::<_, Infallible>(handler(request).await) }
    });
    hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
        .await
        .unwrap();
}

async fn serve_tcp<H, F>(handler: H) -> (String, JoinHandle<()>)
where
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = TestResponse> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_stream(stream, handler).await;
    });
    (base, server)
}

#[cfg(unix)]
pub(crate) fn verify_test_peer(
    stream: &tokio::net::UnixStream,
    _: Option<u32>,
) -> Result<(), DaemonClientError> {
    stream
        .peer_cred()
        .map(|_| ())
        .map_err(|_| DaemonClientError::PeerIdentity)
}

#[cfg(unix)]
pub(crate) fn unix_client(
    path: impl Into<std::path::PathBuf>,
) -> Result<DaemonClient, DaemonClientError> {
    DaemonClient::new_unix(UnixTransport::new(path, verify_test_peer))
}

#[cfg(unix)]
async fn serve_unix<H, F>(path: &std::path::Path, handler: H) -> JoinHandle<()>
where
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = TestResponse> + Send + 'static,
{
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_stream(stream, handler).await;
    })
}

async fn serve_mutation_once(
    route: &'static str,
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: impl Into<Bytes>,
    tx: tokio::sync::oneshot::Sender<CapturedRequest>,
) -> String {
    let body = body.into();
    serve_tcp(move |request| async move {
        let (parts, incoming) = request.into_parts();
        let path = parts.uri.path();
        let segments = path.split('/');
        let route = route.split('/');
        assert_eq!(segments.clone().count(), route.clone().count());
        assert!(
            segments
                .zip(route)
                .all(|(got, want)| got == want || want == "{id}"),
            "unexpected request path: {path}"
        );
        incoming.collect().await.unwrap();
        tx.send(CapturedRequest {
            method: parts.method.to_string(),
            path: path.to_string(),
            epoch: parts
                .headers
                .get(RUNTIME_EPOCH_HEADER)
                .map(|value| value.to_str().unwrap().to_owned()),
        })
        .expect("request capture receiver must remain live");
        reply(status, headers, body)
    })
    .await
    .0
}

#[test]
fn default_profile_is_the_row_the_daemon_marks() {
    let rows: Vec<ProfileRow> = serde_json::from_str(
        r#"[{"name":"main","is_default":false},{"name":"work","is_default":true,"description":"x"}]"#,
    )
    .unwrap();
    assert_eq!(default_of(rows).as_deref(), Some("work"));
    assert_eq!(default_of(Vec::new()), None);
}

#[test]
fn creation_failure_discloses_only_the_public_contract_remotely() {
    let private = r#"{"error":"validation_failed","message":"private configured command SECRET","stage":"SECRET","reference":"SECRET"}"#;
    let remote = public_creation_failure(private, false);
    assert!(!remote.contains("SECRET"));
    assert!(public_creation_failure(private, true).contains("private configured command"));
    assert!(!public_creation_failure("raw stderr SECRET", false).contains("SECRET"));
    for (public, message, stage) in [
        (
            r#"{"error":"hook_failed","message":"An on_create hook exited with code 7.","stage":"running_hooks","reference":"creation-ref"}"#,
            "exited with code 7",
            "Running on_create hooks",
        ),
        (
            r#"{"error":"sandbox_image_update_failed","message":"Couldn't download the sandbox image: not enough disk space.","stage":"pulling_image","reference":"creation-ref"}"#,
            "Couldn't download the sandbox image: not enough disk space.",
            "Pulling latest image",
        ),
        (
            r#"{"error":"create_failed","message":"failed","stage":"building_image","reference":"creation-ref"}"#,
            "failed",
            "Building the sandbox image",
        ),
    ] {
        let rendered = public_creation_failure(public, false);
        assert!(rendered.contains(message), "{rendered}");
        assert!(rendered.contains(stage), "{rendered}");
        assert!(rendered.contains("creation-ref"), "{rendered}");
    }
    let unavailable = r#"{"error":"agent_unavailable","message":"Agent 'x' needs its plugin. Install it with: aoe plugin install gh:o/x"}"#;
    assert!(public_creation_failure(unavailable, false).contains("aoe plugin install gh:o/x"));
    let default = r#"{"error":"default_agent_unresolved","message":"Unknown tool: x\nsession.default_tool names it: change it, or pass --tool <tool>."}"#;
    assert!(public_creation_failure(default, false).contains("pass --tool <tool>"));
}

#[cfg(unix)]
#[test]
fn error_body_policy_exposes_hook_failures_only_to_local_owner() {
    let unix = unix_client("/tmp/aoe-test.sock").expect("unix client");
    let bearer = DaemonClient::new("http://localhost", Some("token")).expect("bearer client");
    let anonymous = DaemonClient::new("http://localhost", None).expect("anonymous client");

    assert!(unix.should_read_error_body(Some(ApiErrorCode::CreateHookFailed)));
    assert!(!unix.should_read_error_body(None));
    assert!(!bearer.should_read_error_body(Some(ApiErrorCode::CreateHookFailed)));
    assert!(anonymous.should_read_error_body(None));
    for code in [
        ApiErrorCode::AttachProjectRefused,
        ApiErrorCode::AttachBranchExists,
    ] {
        assert!(unix.should_read_error_body(Some(code)));
        assert!(!bearer.should_read_error_body(Some(code)));
        assert!(!anonymous.should_read_error_body(Some(code)));
    }
}
#[test]
fn maintenance_refusals_explain_the_operation_without_a_remote_body() {
    for (code, guidance) in [
        (ApiErrorCode::ResumeTargetRefused, "conversation ID"),
        (ApiErrorCode::ImportRefused, "import mode"),
        (ApiErrorCode::StaleTarget, "fresh preview"),
    ] {
        let remote = daemon_status_message(code.status(), Some(code), "");
        assert!(remote.contains(guidance), "{remote}");
        let local = daemon_status_message(
            code.status(),
            Some(code),
            r#"{"message":"Exact local detail"}"#,
        );
        assert_eq!(local, "Exact local detail");
    }
}

#[test]
fn unconfirmed_outcome_does_not_claim_a_commit() {
    let code = ApiErrorCode::OutcomeUnconfirmed;
    let message = daemon_status_message(code.status(), Some(code), "");
    assert!(message.contains("unconfirmed"));
    assert!(!message.contains("committed"));
}

#[test]
fn committed_outcome_accepts_missing_revision_but_rejects_stale_epoch() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(RUNTIME_EPOCH_HEADER, HeaderValue::from_static("current"));
    assert!(validate_receipt_epoch(&headers, "current").is_ok());
    assert!(validate_receipt_epoch(&headers, "previous").is_err());
    headers.append(RUNTIME_EPOCH_HEADER, HeaderValue::from_static("current"));
    assert!(validate_receipt_epoch(&headers, "current").is_err());
}

#[test]
fn mutation_receipt_requires_an_unambiguous_current_cursor() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(RUNTIME_EPOCH_HEADER, HeaderValue::from_static("current"));
    headers.insert(RUNTIME_REVISION_HEADER, HeaderValue::from_static("7"));
    assert_eq!(
        mutation_cursor(&headers, "current").unwrap(),
        RuntimeCursor {
            epoch: "current".into(),
            revision: 7
        }
    );
    for (name, values) in [
        (RUNTIME_EPOCH_HEADER, &["previous"][..]),
        (RUNTIME_EPOCH_HEADER, &["current", "current"][..]),
        (RUNTIME_REVISION_HEADER, &["7", "7"][..]),
        (RUNTIME_REVISION_HEADER, &["0"][..]),
        (RUNTIME_REVISION_HEADER, &[][..]),
    ] {
        let original = headers.remove(name).unwrap();
        for value in values {
            headers.append(name, HeaderValue::from_static(value));
        }
        assert!(matches!(
            mutation_cursor(&headers, "current"),
            Err(DaemonClientError::InvalidMutationReceipt)
        ));
        headers.remove(name);
        headers.insert(name, original);
    }
}
#[derive(Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    epoch: Option<String>,
}

async fn next_request(rx: tokio::sync::oneshot::Receiver<CapturedRequest>) -> CapturedRequest {
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .expect("daemon request arrives")
        .expect("request capture")
}

#[tokio::test]
async fn group_move_does_not_repeat_a_refusal_or_an_unconfirmed_write() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    for (status, reply_epoch) in [
        (422, None),
        (200, None),
        (200, Some("replaced-epoch")),
        (200, Some("epoch-1")),
    ] {
        // Keep the HTTP client's retry policy, but avoid a loopback TCP connect
        // per case on macOS. Only the socket underneath reqwest changes.
        // A long TMPDIR can exhaust the 104-byte socket path on macOS.
        #[cfg(unix)]
        let root = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(unix)]
        let (listener, client) = {
            let path = root.path().join("api.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let mut client = DaemonClient::new("http://127.0.0.1", None).unwrap();
            client.http = native_http_client_builder(&client.sessions_url, false)
                .unwrap()
                .unix_socket(path)
                .build()
                .unwrap();
            (listener, client)
        };
        #[cfg(not(unix))]
        let (listener, client) = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            (listener, DaemonClient::new(&base, None).unwrap())
        };
        let (done, mut shutdown) = tokio::sync::oneshot::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = calls.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = tokio::select! {
                    biased;
                    connection = listener.accept() => connection.unwrap(),
                    _ = &mut shutdown => break,
                };
                let captured = captured.clone();
                serve_stream(stream, move |request| async move {
                    assert_eq!(request.method(), "PATCH");
                    captured.fetch_add(1, Ordering::Relaxed);
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                        serde_json::json!({
                            "destination": {"profile": "work", "path": "team/new"},
                            "identifier": "session",
                        })
                    );
                    if let Some(epoch) = reply_epoch {
                        reply(
                            status,
                            [
                                (RUNTIME_EPOCH_HEADER, epoch),
                                (RUNTIME_REVISION_HEADER, "8"),
                            ],
                            r#"{"previous_group":"before"}"#,
                        )
                    } else {
                        reply(status, [], "")
                    }
                })
                .await;
            }
        });
        let result = client
            .move_session_group(
                "session",
                GroupLocation {
                    profile: "work".into(),
                    path: "team/new".into(),
                },
                "session".into(),
                "epoch-1",
            )
            .await;
        _ = done.send(());
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("fixture finishes the last request")
            .expect("fixture task");
        match (status, reply_epoch) {
            (422, _) => assert!(matches!(
                result,
                Err(DaemonClientError::Status { status, .. }) if status == StatusCode::UNPROCESSABLE_ENTITY
            )),
            (_, Some("epoch-1")) => assert_eq!(result.unwrap().outcome.previous_group, "before"),
            _ => assert!(matches!(
                result,
                Err(DaemonClientError::InvalidMutationReceipt)
            )),
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1, "{status} {reply_epoch:?}");
    }
}

#[tokio::test]
async fn strict_set_base_requires_a_matching_commit_receipt() {
    let baseline = RuntimeCursor {
        epoch: "one".into(),
        revision: 7,
    };
    let mut body = SetBaseBody {
        profile: "default".into(),
        identifier: "id".into(),
        selected_repo: Some("api".into()),
        base_branch: None,
        repo: None,
        expected_generation: Some(2),
    };
    for (epoch, revision, repo, expected, observed, generation, valid) in [
        ("one", None, "api", Some(2), 2, 3, false),
        ("two", Some("8"), "api", Some(2), 2, 3, false),
        ("one", Some("7"), "api", Some(2), 2, 3, false),
        ("one", Some("8"), "web", Some(2), 2, 3, false),
        ("one", Some("8"), "api", Some(2), 2, 3, true),
        ("one", Some("8"), "api", Some(2), 2, 4, false),
        ("one", Some("8"), "api", None, 9, 8, false),
        ("one", Some("8"), "api", None, 9, 9, false),
        ("one", Some("8"), "api", None, 9, 10, true),
        ("one", Some("8"), "api", None, 9, 11, true),
    ] {
        body.expected_generation = expected;
        let mut headers = vec![(RUNTIME_EPOCH_HEADER, epoch)];
        if let Some(revision) = revision {
            headers.push((RUNTIME_REVISION_HEADER, revision));
        }
        let payload = serde_json::json!({
            "session_id": "sess-1", "title": "Title", "repo": repo,
            "base_branch": null, "generation": generation,
        })
        .to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let base =
            serve_mutation_once("/api/sessions/sess-1/diff-base", 200, headers, payload, tx).await;
        let result = DaemonClient::new(&base, None)
            .unwrap()
            .set_base("sess-1", &body, &baseline, observed)
            .await;
        if valid {
            assert_eq!(result.unwrap().generation, generation);
        } else {
            assert!(matches!(
                result,
                Err(DaemonClientError::InvalidMutationReceipt)
            ));
        }
        let request = next_request(rx).await;
        assert_eq!(request.method, "POST");
        assert_eq!(request.epoch.as_deref(), Some("one"));
    }
}

#[tokio::test]
async fn strict_set_base_preserves_typed_refusals_with_credentials() {
    let baseline = RuntimeCursor {
        epoch: "one".into(),
        revision: 7,
    };
    let body = SetBaseBody {
        profile: "default".into(),
        identifier: "id".into(),
        selected_repo: None,
        base_branch: None,
        repo: None,
        expected_generation: Some(2),
    };
    for (status, code, payload, expected) in [
        (
            409,
            "diff_base_superseded",
            r#"{"reason":"generation_mismatch","expected":2,"actual":3}"#,
            SetBaseRefusal::GenerationMismatch {
                expected: 2,
                actual: 3,
            },
        ),
        (
            400,
            "set_base_repo_refused",
            r#"{"reason":"repo_required","available":["api","web"]}"#,
            SetBaseRefusal::RepoRequired {
                available: vec!["api".into(), "web".into()],
            },
        ),
    ] {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let base = serve_mutation_once(
            "/api/sessions/sess-1/diff-base",
            status,
            vec![(ERROR_CODE_HEADER, code)],
            payload,
            tx,
        )
        .await;
        let result = DaemonClient::new(&base, Some("token"))
            .unwrap()
            .set_base("sess-1", &body, &baseline, 2)
            .await;
        assert!(
            matches!(result, Err(DaemonClientError::SetBaseRefused(refusal)) if refusal == expected)
        );
        next_request(rx).await;
    }
}

#[test]
fn pin_wire_rejects_partial_and_mixed_selectors() {
    for malformed in [
        serde_json::json!({"profile": "main", "pinned": true}),
        serde_json::json!({"selector": null, "pinned": true}),
        serde_json::json!({"select_pinned": null, "pinned": true}),
        serde_json::json!({"profile": "main", "select_pinned": true}),
        serde_json::json!({"profile": "main", "selector": "title", "select_pinned": true, "pinned": false}),
        serde_json::json!({"profile": "main", "selector": "title", "select_pinned": true, "client_tag": "batch"}),
        serde_json::json!(["main", "title", true]),
    ] {
        assert!(serde_json::from_value::<UpdatePinBody>(malformed).is_err());
    }
    assert!(matches!(
        serde_json::from_str::<UpdatePinBody>(
            r#"{"pinned":false,"client_tag":{"origin":"batch"}}"#
        )
        .unwrap(),
        UpdatePinBody::Unscoped { pinned: false }
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_lifecycle_waits_past_the_default_rpc_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for operation in [
        "ensure",
        "start",
        "restart",
        "container-terminal",
        "tools",
        "attach-project",
    ] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (arrived, observed) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 8192];
            let mut used = 0;
            while !bytes[..used].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let read = stream.read(&mut bytes[used..]).await.unwrap();
                assert!(read > 0);
                used += read;
            }
            arrived.send(()).unwrap();
            released.await.unwrap();
            let body = match operation {
                "restart" => {
                    r#"{"outcome":{"lifecycle_generation":2,"profile":"work","target":null}}"#
                }
                "attach-project" => {
                    r#"{"outcome":{"attached":{"name":"frontend","branch":"feature","branch_created":true,"worktree_path":"/workspace/frontend","moved_to":"/workspace"},"warnings":["fetch warning"],"worker":{"status":"restarted"}}}"#
                }
                _ => {
                    r#"{"tmux_session":"ready","status":"alive","lifecycle_generation":2,"profile":"work"}"#
                }
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{}: epoch-1\r\n{}: 17\r\n\r\n{body}",
                body.len(), RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER,
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let client = unix_client(&socket).unwrap();
        let pending = tokio::spawn(async move {
            let body = StartSessionBody::default();
            match operation {
                "ensure" => client
                    .ensure_agent("session", &body, "epoch-1")
                    .await
                    .map(|receipt| receipt.cursor),
                "start" => {
                    client
                        .mutate_session("session", &SessionMutation::Start(body), "epoch-1")
                        .await
                }
                "restart" => client
                    .restart_session("session", &RestartSessionBody::default(), "epoch-1")
                    .await
                    .map(|receipt| receipt.cursor),
                "attach-project" => {
                    let receipt = client
                        .attach_session_project(
                            "session",
                            &AttachProjectBody {
                                project: "frontend".into(),
                                attach_existing_branch: false,
                                expected_profile: Some("work".into()),
                            },
                            "epoch-1",
                        )
                        .await?;
                    assert_eq!(
                        receipt.outcome.attached.worktree_path,
                        "/workspace/frontend"
                    );
                    assert_eq!(receipt.outcome.attached.branch, "feature");
                    assert_eq!(receipt.outcome.warnings, ["fetch warning"]);
                    assert!(matches!(
                        receipt.outcome.worker,
                        AttachedWorkerOutcome::Restarted
                    ));
                    Ok(receipt.cursor)
                }
                "container-terminal" => client
                    .ensure_container_terminal("session", 0, &body, "epoch-1")
                    .await
                    .map(|receipt| receipt.cursor),
                "tools" => client
                    .ensure_tool(
                        "session",
                        &EnsureToolBody {
                            tool_name: "shell".into(),
                            size: None,
                            adoption: None,
                            only_if_running: false,
                        },
                        "epoch-1",
                    )
                    .await
                    .map(|receipt| receipt.cursor),
                _ => unreachable!(),
            }
        });
        observed.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(DEFAULT_TIMEOUT + Duration::from_secs(1)).await;
        tokio::time::resume();
        release.send(()).unwrap();
        let receipt = pending
            .await
            .unwrap()
            .expect("slow preparation retains its receipt");
        assert_eq!(
            receipt,
            RuntimeCursor {
                epoch: "epoch-1".into(),
                revision: 17
            },
            "{operation}"
        );
        server.await.unwrap();
    }
}

async fn await_fixture_arrival<T: std::fmt::Debug>(
    arrival: impl Future<Output = ()>,
    pending: &mut JoinHandle<T>,
) {
    tokio::select! {
        biased;
        () = arrival => {},
        result = pending => panic!("client completed before the expected fixture request: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("fixture request did not arrive"),
    }
}

#[tokio::test]
async fn sandbox_preparation_tcp_and_suggestions_outlive_default_rpc_deadline() {
    for (suggestion, prefix) in [
        (false, ""),
        (true, ""),
        (false, "/aoe"),
        (true, "/aoe/"),
        (false, "/aoe//"),
        (true, "/aoe//"),
        (false, "/proxy/api/aoe/api/"),
        (true, "/proxy/api/aoe/api"),
    ] {
        let (arrived, observed) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let (base, server) = serve_tcp(move |request| async move {
            assert_eq!(request.method(), hyper::Method::POST);
            assert_eq!(
                request.uri().path(),
                format!(
                    "{}{}",
                    prefix.strip_suffix('/').unwrap_or(prefix),
                    if suggestion {
                        "/api/suggestions/start"
                    } else {
                        "/api/sessions/session/restart"
                    }
                )
            );
            assert_eq!(request.headers()["authorization"], "Bearer prefix-token");
            assert!(request
                .headers()
                .contains_key(preparation::PREPARATION_KEY_HEADER));
            arrived.send(()).unwrap();
            released.await.unwrap();
            reply(
                200,
                [
                    (RUNTIME_EPOCH_HEADER, "epoch-1"),
                    (RUNTIME_REVISION_HEADER, "2"),
                ],
                if suggestion {
                    r#"{"started":true}"#
                } else {
                    r#"{"outcome":{"lifecycle_generation":2,"profile":"work","target":null}}"#
                },
            )
        })
        .await;
        let client = DaemonClient::new(&format!("{base}{prefix}"), Some("prefix-token")).unwrap();
        let mut pending = tokio::spawn(async move {
            if suggestion {
                client
                    .start_suggestion(&serde_json::json!({}))
                    .await
                    .map(|_| ())
            } else {
                client
                    .restart_session("session", &RestartSessionBody::default(), "epoch-1")
                    .await
                    .map(|_| ())
            }
        });
        await_fixture_arrival(
            async { observed.await.expect("preparation request arrived") },
            &mut pending,
        )
        .await;
        tokio::time::pause();
        tokio::time::advance(DEFAULT_TIMEOUT + Duration::from_secs(1)).await;
        tokio::time::resume();
        release.send(()).unwrap();
        pending
            .await
            .unwrap()
            .expect("preparation response survives the ordinary deadline");
        server.await.unwrap();
    }
}

#[derive(Clone, Copy)]
enum WireProgress {
    Advancing,
    Frozen,
    WrongOperation,
}

#[tokio::test]
async fn preparation_tcp_progress_keeps_public_prefix_and_canonical_switch_identity() {
    let mut cases = tokio::task::JoinSet::new();
    for configured_suffix in ["/aoe//", "/proxy/api/aoe/api"] {
        for operation in [
            "/api/sessions/session/acp/disable",
            "/api/sessions/session/acp/switch-agent",
            "/api/sessions/session/acp/switch-provider",
        ] {
            for progress in [
                WireProgress::Advancing,
                WireProgress::Frozen,
                WireProgress::WrongOperation,
            ] {
                cases.spawn(tcp_progress_contract(
                    configured_suffix,
                    operation,
                    progress,
                ));
            }
        }
    }
    while let Some(result) = cases.join_next().await {
        result.unwrap();
    }
}

async fn tcp_progress_contract(
    configured_suffix: &'static str,
    operation: &'static str,
    progress: WireProgress,
) {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    // Run isolated cases concurrently with ample real-I/O scheduling slack.
    // Eight observed lookups are causally necessary to release the POST, and
    // span more than one quiet window even if every response is immediate.
    let window = Duration::from_secs(3);
    let prefix = configured_suffix
        .strip_suffix('/')
        .unwrap_or(configured_suffix);
    let posts = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(AtomicUsize::new(0));
    let key = Arc::new(Mutex::new(String::new()));
    let (release, proceed) = tokio::sync::oneshot::channel();
    let release = Arc::new(Mutex::new(Some(release)));
    let proceed = Arc::new(Mutex::new(Some(proceed)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, mut stopped) = tokio::sync::oneshot::channel();
    let mut server = tokio::spawn({
        let posts = posts.clone();
        let polls = polls.clone();
        let key = key.clone();
        async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = tokio::select! {
                    biased;
                    result = connections.join_next(), if !connections.is_empty() => {
                        result.unwrap().expect("TCP fixture handler panicked");
                        continue;
                    }
                    _ = &mut stopped => break,
                    accepted = listener.accept() => accepted.unwrap(),
                };
                let posts = posts.clone();
                let polls = polls.clone();
                let key = key.clone();
                let release = release.clone();
                let proceed = proceed.clone();
                connections.spawn(async move {
                    let stalled_post = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let request_stalled = stalled_post.clone();
                    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                        let request_stalled = request_stalled.clone();
                        let posts = posts.clone();
                        let polls = polls.clone();
                        let key = key.clone();
                        let release = release.clone();
                        let proceed = proceed.clone();
                        async move {
                            assert_eq!(request.headers()["authorization"], "Bearer fixture");
                            assert_eq!(request.headers()[RUNTIME_EPOCH_HEADER], "epoch-1");
                            let response = if request.method() == hyper::Method::POST {
                                assert_eq!(request.uri().path(), format!("{prefix}{operation}"));
                                assert_eq!(request.uri().query(), Some("index=2"));
                                posts.fetch_add(1, Ordering::SeqCst);
                                *key.lock().unwrap() = request.headers()
                                    [preparation::PREPARATION_KEY_HEADER]
                                    .to_str()
                                    .unwrap()
                                    .to_owned();
                                let proceed =
                                    proceed.lock().unwrap().take().expect("one original POST");
                                request_stalled.store(true, Ordering::SeqCst);
                                proceed
                                    .await
                                    .expect("advancing progress releases the original POST");
                                request_stalled.store(false, Ordering::SeqCst);
                                reply(200, [], "original response")
                            } else {
                                assert_eq!(request.method(), hyper::Method::GET);
                                assert_eq!(
                                    request.uri().path(),
                                    format!("{prefix}/api/preparations/{}", key.lock().unwrap())
                                );
                                assert!(request.uri().query().is_none());
                                let revision = polls.fetch_add(1, Ordering::SeqCst) + 1;
                                if revision == 8 {
                                    release
                                        .lock()
                                        .unwrap()
                                        .take()
                                        .expect("one release")
                                        .send(())
                                        .unwrap();
                                }
                                reply(
                                    200,
                                    [],
                                    serde_json::to_vec(&preparation::PreparationProgress {
                                        epoch: "epoch-1".into(),
                                        profile: "work".into(),
                                        operation: if matches!(
                                            progress,
                                            WireProgress::WrongOperation
                                        ) {
                                            operation.replacen(
                                                "/sessions/session/",
                                                "/sessions/other/",
                                                1,
                                            )
                                        } else {
                                            operation.to_owned()
                                        },
                                        revision: if matches!(progress, WireProgress::Frozen) {
                                            1
                                        } else {
                                            revision as u64
                                        },
                                    })
                                    .unwrap(),
                                )
                            };
                            Ok::<_, Infallible>(response)
                        }
                    });
                    if let Err(error) = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await
                    {
                        // Only the deliberately stalled original POST is cancelled
                        // when frozen or mismatched progress exhausts its window.
                        assert!(!matches!(progress, WireProgress::Advancing));
                        assert!(stalled_post.load(Ordering::SeqCst));
                        let cancelled_io = std::error::Error::source(&error)
                            .and_then(|source| source.downcast_ref::<std::io::Error>())
                            .is_some_and(|error| {
                                matches!(
                                    error.kind(),
                                    std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::UnexpectedEof
                                )
                            });
                        assert!(
                            error.is_incomplete_message()
                                || error.is_closed()
                                || error.is_canceled()
                                || cancelled_io,
                            "unexpected fixture I/O error: {error}"
                        );
                    }
                });
            }
            connections.abort_all();
            while let Some(result) = connections.join_next().await {
                if let Err(error) = result {
                    assert!(
                        error.is_cancelled(),
                        "TCP fixture handler panicked: {error}"
                    );
                }
            }
        }
    });
    let http = native_http_client(&native_url(&base).unwrap(), false).unwrap();
    let request = http
        .post(format!("{base}{prefix}{operation}?index=2"))
        .header("authorization", "Bearer fixture")
        .header(RUNTIME_EPOCH_HEADER, "epoch-1")
        .json(&serde_json::json!({"expected_profile": "work"}))
        .timeout(Duration::from_millis(1))
        .build()
        .unwrap();
    let sessions_url = sessions_url(&format!("{base}{configured_suffix}")).unwrap();
    let result = tokio::select! {
        result = &mut server => panic!("TCP fixture exited before transport: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(10),
            transport::execute_with_preparation_window(&http, request, &sessions_url, window),
        ) => result.expect("transport preparation contract is bounded"),
    };
    if matches!(progress, WireProgress::Advancing) {
        assert_eq!(
            decode_text(result.unwrap()).await.unwrap(),
            "original response"
        );
        assert!(polls.load(Ordering::SeqCst) >= 8);
    } else {
        assert!(matches!(result, Err(DaemonClientError::Timeout)));
        assert!(polls.load(Ordering::SeqCst) < 8);
    }
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert!(polls.load(Ordering::SeqCst) > 0);
    shutdown.send(()).expect("TCP fixture is still monitored");
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("TCP fixture shutdown is bounded")
        .expect("TCP fixture and all connection assertions succeeded");
}

#[tokio::test]
async fn preparation_transport_rejects_lookalike_prefixes_and_other_origins() {
    for case in 0..4 {
        let path = if case == 0 {
            "/aoe-extra/api/sessions/session/ensure"
        } else {
            "/aoe/api/sessions/session/ensure"
        };
        let (base, server) = serve_tcp(move |request| async move {
            assert_eq!(request.method(), hyper::Method::POST);
            assert_eq!(request.uri().path(), path);
            assert!(!request
                .headers()
                .contains_key(preparation::PREPARATION_KEY_HEADER));
            reply(200, [], "ordinary")
        })
        .await;
        let configured = match case {
            0 => format!("{base}/aoe"),
            1 => base.replace("127.0.0.1", "localhost") + "/aoe",
            2 => "http://127.0.0.1:1/aoe".into(),
            3 => format!("{base}/proxy/api/aoe/api"),
            _ => unreachable!(),
        };
        let http = native_http_client(&native_url(&base).unwrap(), false).unwrap();
        let request = http.post(format!("{base}{path}")).build().unwrap();
        let response = transport::execute(&http, request, &sessions_url(&configured).unwrap())
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ordinary");
        server.await.unwrap();
    }
}

/// Gate headers on an observed request, then stall the body until client EOF.
async fn serve_stalled_http_body() -> (
    String,
    JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (arrived, observed) = tokio::sync::oneshot::channel();
    let (release, proceed) = tokio::sync::oneshot::channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut buf).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buf[..count]);
        }
        arrived.send(()).unwrap();
        proceed.await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n{")
            .await
            .unwrap();
        assert_eq!(stream.read(&mut buf).await.unwrap(), 0);
    });
    (base, server, observed, release)
}

async fn ordinary_body_deadline_contract(method: reqwest::Method, consumer: usize, explicit: bool) {
    // These are independent user-facing contracts, not transport metadata or constants.
    let budget = Duration::from_secs(if explicit { 30 } else { 15 });
    let (base, server, observed, release) = serve_stalled_http_body().await;
    let http = native_http_client(&native_url(&base).unwrap(), false).unwrap();
    let mut request = http.request(method, format!("{base}/api/runtime"));
    if explicit {
        request = request.timeout(budget);
    }
    let request = request.build().unwrap();
    let configured = sessions_url(&base).unwrap();
    let start = tokio::time::Instant::now();
    let mut pending =
        tokio::spawn(async move { transport::execute(&http, request, &configured).await });
    await_fixture_arrival(
        async { observed.await.expect("ordinary request arrived") },
        &mut pending,
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(tokio::time::Instant::now() < start + budget - Duration::from_secs(1));
    // Never await real socket headers on an idle paused runtime: its automatic
    // timer advancement could exhaust the budget before the peer is scheduled.
    tokio::time::resume();
    release.send(()).unwrap();
    let mut response = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("released headers arrive promptly")
        .unwrap()
        .unwrap();
    let result = {
        let body = async move {
            match consumer {
                0 => response
                    .text()
                    .await
                    .map(|_| ())
                    .map_err(transport::request_error),
                1 => decode_json::<serde_json::Value>(response).await.map(|_| ()),
                2 => discard_bounded_body(&mut response).await,
                3 => DaemonClient::new(&base, None)
                    .unwrap()
                    .read_error_body(&mut response)
                    .await
                    .map(|_| ()),
                4 => decode_text(response).await.map(|_| ()),
                _ => unreachable!(),
            }
        };
        tokio::pin!(body);
        tokio::time::pause();
        assert!(tokio::time::Instant::now() < start + budget - Duration::from_secs(1));
        assert!(
            poll_fn(|cx| Poll::Ready(body.as_mut().poll(cx).is_pending())).await,
            "body must wait for its original budget"
        );
        tokio::time::advance(
            (start + budget - Duration::from_secs(1)) - tokio::time::Instant::now(),
        )
        .await;
        assert!(
            poll_fn(|cx| Poll::Ready(body.as_mut().poll(cx).is_pending())).await,
            "ordinary deadline must not be shortened"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::timeout_at(start + budget + Duration::from_secs(2), &mut body)
            .await
            .expect("header wait must count against the original body deadline")
    };
    assert!(matches!(result, Err(DaemonClientError::Timeout)));
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("client cancellation closes the body")
        .unwrap();
}

#[tokio::test]
async fn ordinary_http_default_deadline_reaches_raw_response_body() {
    for method in [reqwest::Method::GET, reqwest::Method::POST] {
        for consumer in 0..5 {
            ordinary_body_deadline_contract(method.clone(), consumer, false).await;
        }
    }
}

#[tokio::test]
async fn ordinary_http_explicit_deadline_includes_header_wait() {
    ordinary_body_deadline_contract(reqwest::Method::GET, 0, true).await;
}

#[tokio::test]
async fn restart_request_encodes_the_session_id_as_one_path_segment() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let base = serve_mutation_once(
        "/api/sessions/{id}/restart",
        200,
        vec![
            (RUNTIME_EPOCH_HEADER, "epoch-1"),
            (RUNTIME_REVISION_HEADER, "2"),
        ],
        r#"{"id":"sess/a?b","lifecycle_generation":4,"profile":"root-profile","outcome":{"lifecycle_generation":5,"profile":"target-profile","target":{"tmux_session":"prepared-pane","status":"restarted","lifecycle_generation":5,"profile":"target-profile"}}}"#,
        tx,
    )
    .await;
    let client = DaemonClient::new(&base, None).unwrap();
    let receipt = client
        .restart_session("sess/a?b", &RestartSessionBody::default(), "epoch-1")
        .await
        .unwrap();
    assert_eq!(receipt.cursor.epoch, "epoch-1");
    assert_eq!(receipt.cursor.revision, 2);
    assert_eq!(receipt.outcome.lifecycle_generation, 5);
    assert_eq!(receipt.outcome.profile, "target-profile");
    let target = receipt.outcome.target.unwrap();
    assert_eq!(target.tmux_session, "prepared-pane");
    assert_eq!(target.lifecycle_generation, 5);
    assert_eq!(target.profile, "target-profile");
    let captured = next_request(rx).await;
    assert_eq!(captured.path, "/api/sessions/sess%2Fa%3Fb/restart");
}

#[tokio::test]
async fn unauthorized_maps_by_status_without_body_or_token() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let base = serve_mutation_once(
        "/api/sessions/{id}/stop",
        401,
        Vec::new(),
        "secret-body",
        tx,
    )
    .await;
    let client = DaemonClient::new(&base, Some("secret-token")).expect("test client");
    let error = client
        .mutate_session("sess-1", &SessionMutation::Stop, "epoch-1")
        .await
        .expect_err("unauthorized must fail");
    assert!(
        matches!(
            error,
            DaemonClientError::Status {
                status,
                code: None,
                ref body,
                ..
            } if status == StatusCode::UNAUTHORIZED && body.is_empty()
        ),
        "401 must be identifiable by status alone with no retained body, got: {error:?}"
    );
    assert!(
        !format!("{client:?}").contains("secret-token"),
        "client debug must not leak the bearer token"
    );
    assert!(
        !format!("{error}").contains("secret"),
        "error display must not reflect the response body"
    );
    let captured = next_request(rx).await;
    assert_eq!(captured.path, "/api/sessions/sess-1/stop");
}

#[test]
fn purge_waits_past_the_default_timeout_for_hooks() {
    let client = DaemonClient::new("http://127.0.0.1:1", None).unwrap();
    let request = client
        .purge_request("sess-1", &DeleteSessionBody::default())
        .unwrap()
        .build()
        .unwrap();
    let timeout = request.timeout().copied().unwrap();
    assert_eq!(timeout, PURGE_DEADLINE + DEFAULT_TIMEOUT);
    assert!(timeout > DEFAULT_TIMEOUT);
}

#[tokio::test]
async fn committed_mutation_errors_require_finite_code_and_matching_cursor() {
    let client = DaemonClient::new("http://localhost", Some("secret-token")).unwrap();
    for (status, code, epoch, revision, committed, invalid) in [
        (500, "start_failed", "epoch-1", "3", true, false),
        (409, "resume_failed", "epoch-1", "3", true, false),
        (409, "launch_indeterminate", "epoch-1", "3", true, false),
        (409, "launch_indeterminate", "foreign", "3", false, true),
        (
            409,
            "launch_indeterminate",
            "epoch-1",
            "absent",
            false,
            true,
        ),
        (
            409,
            "launch_indeterminate",
            "absent",
            "absent",
            false,
            false,
        ),
        (409, "purge_failed", "epoch-1", "3", true, false),
        (409, "managed_resume_refused", "epoch-1", "3", true, false),
        (
            409,
            "sandbox_migration_deferred",
            "epoch-1",
            "3",
            true,
            false,
        ),
        (500, "sandbox_migration_failed", "epoch-1", "3", true, false),
        (
            409,
            "sandbox_migration_deferred",
            "absent",
            "absent",
            false,
            true,
        ),
        (
            500,
            "sandbox_migration_failed",
            "absent",
            "absent",
            false,
            true,
        ),
        (
            409,
            "sandbox_migration_deferred",
            "foreign",
            "3",
            false,
            true,
        ),
        (500, "sandbox_migration_failed", "epoch-1", "0", false, true),
        (409, "managed_resume_refused", "foreign", "3", false, true),
        (409, "managed_resume_refused", "epoch-1", "0", false, true),
        (
            409,
            "managed_resume_refused",
            "absent",
            "absent",
            false,
            false,
        ),
        (
            409,
            "managed_resume_refused",
            "epoch-1",
            "absent",
            false,
            true,
        ),
        (
            409,
            "managed_resume_refused",
            "epoch-1",
            "3, 4",
            false,
            true,
        ),
        (500, "managed_resume_refused", "epoch-1", "3", false, false),
        (
            409,
            "managed_resume_refused, resume_failed",
            "epoch-1",
            "3",
            false,
            false,
        ),
        (409, "MANAGED_RESUME_REFUSED", "epoch-1", "3", false, false),
        (409, "purge_failed", "foreign", "3", false, true),
        (409, "purge_failed", "epoch-1", "0", false, true),
        (409, "purge_failed", "absent", "absent", false, true),
        (500, "purge_failed", "epoch-1", "3", false, false),
        (409, "resume_failed", "foreign", "3", false, true),
        (409, "resume_failed", "epoch-1", "0", false, true),
        (409, "resume_failed", "epoch-1", "3, 4", false, true),
        (409, "unknown", "epoch-1", "3", false, false),
        (403, "resume_failed", "epoch-1", "3", false, false),
    ] {
        let case = format!("{status} {code} {epoch} {revision}");
        let mut headers = vec![(ERROR_CODE_HEADER, code)];
        if epoch != "absent" {
            headers.push((RUNTIME_EPOCH_HEADER, epoch));
        }
        if revision != "absent" {
            headers.push((RUNTIME_REVISION_HEADER, revision));
        }
        let mut response = Response::builder().status(status);
        for (name, value) in headers {
            response = response.header(name, value);
        }
        let response = reqwest::Response::from(response.body("secret-body").unwrap());
        let error = client
            .check_response(
                response,
                false,
                Some(&HeaderValue::from_static("epoch-1")),
                ErrorDetails::Default,
            )
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret"), "{case}: {error}");
        let expected = if committed {
            matches!(&error, DaemonClientError::Committed { cursor, .. } if cursor.epoch == "epoch-1" && cursor.revision == 3)
        } else if invalid {
            matches!(error, DaemonClientError::InvalidMutationReceipt)
        } else {
            matches!(error, DaemonClientError::Status { .. })
        };
        assert!(expected, "{case}: {error:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_requests_that_carry_an_epoch_adopt_a_committed_error() {
    for (action, method, path, status, code) in [
        (
            "start",
            "POST",
            "/api/sessions/sess-1/start",
            500,
            "start_failed",
        ),
        (
            "purge",
            "DELETE",
            "/api/sessions/sess-1",
            409,
            "purge_failed",
        ),
        (
            "plain",
            "POST",
            "/api/sessions/sess-1/start",
            409,
            "resume_failed",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let server = serve_unix(&socket, move |request| async move {
            assert_eq!(request.method(), method);
            assert_eq!(request.uri().path(), path);
            let sent = request.headers().get(RUNTIME_EPOCH_HEADER);
            let expected = (action != "plain").then(|| HeaderValue::from_static("epoch-1"));
            assert_eq!(sent, expected.as_ref());
            request.into_body().collect().await.unwrap();
            reply(
                status,
                [
                    (ERROR_CODE_HEADER, code),
                    (RUNTIME_EPOCH_HEADER, "epoch-1"),
                    (RUNTIME_REVISION_HEADER, "3"),
                ],
                "",
            )
        })
        .await;
        let client = unix_client(&socket).unwrap();
        let error = match action {
            "start" => client
                .mutate_session(
                    "sess-1",
                    &SessionMutation::Start(StartSessionBody::default()),
                    "epoch-1",
                )
                .await
                .unwrap_err(),
            "purge" => client
                .purge_session("sess-1", &DeleteSessionBody::default(), "epoch-1")
                .await
                .unwrap_err(),
            _ => client
                .request_response(client.http.post(format!("http://localhost{path}")))
                .await
                .unwrap_err(),
        };
        let expected = if action == "plain" {
            matches!(error, DaemonClientError::Status { .. })
        } else {
            matches!(&error, DaemonClientError::Committed { cursor, .. } if cursor.epoch == "epoch-1" && cursor.revision == 3)
        };
        assert!(expected, "{action}: {error:?}");
        server.await.unwrap();
    }
}

#[test]
fn indeterminate_launch_never_reflects_private_probe_diagnostics() {
    let error = DaemonClientError::Status {
        status: StatusCode::CONFLICT,
        code: Some(ApiErrorCode::LaunchIndeterminate),
        body: "private-path=/secret/store credential=secret-token".into(),
        truncated: false,
    };
    let public = error.to_string();
    assert!(public.contains("could not be verified"));
    assert!(!public.contains("committed"));
    assert!(!public.contains("secret"));
    let committed = DaemonClientError::Committed {
        cursor: RuntimeCursor {
            epoch: "epoch-1".into(),
            revision: 3,
        },
        code: ApiErrorCode::LaunchIndeterminate,
        message: None,
    };
    let committed = committed.to_string();
    assert!(committed.contains("committed"));
    assert!(committed.contains("preserved"));
}

#[tokio::test]
async fn unreachable_daemon_surfaces_transport_error() {
    let port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        listener.local_addr().expect("ephemeral addr").port()
    };
    let client = DaemonClient::new(&format!("http://127.0.0.1:{port}"), None).expect("test client");
    let error = client
        .mutate_session("sess-1", &SessionMutation::Stop, "epoch-1")
        .await
        .expect_err("unreachable daemon must fail");
    assert!(
        matches!(error, DaemonClientError::Transport),
        "unreachable daemon must surface a transport error with no local write, got: {error:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cli_creation_hook_details_stay_available_only_to_the_unix_owner() {
    for (unix, authenticated) in [(true, false), (false, false), (false, true)] {
        let root = tempfile::tempdir().unwrap();
        let handler = |req: Request<Incoming>| async move {
            assert_eq!(req.uri().path(), "/api/sessions");
            assert_eq!(req.method(), reqwest::Method::POST);
            req.into_body().collect().await.unwrap();
            reply(
                400,
                ApiErrorCode::CreateHookFailed.header(),
                "on_create hook failed: LOCAL_HOOK_SENTINEL",
            )
        };
        let (client, server) = if unix {
            let path = root.path().join("api.sock");
            (
                unix_client(&path).unwrap(),
                serve_unix(&path, handler).await,
            )
        } else {
            let (url, server) = serve_tcp(handler).await;
            (
                DaemonClient::new(&url, authenticated.then_some("credential")).unwrap(),
                server,
            )
        };
        let body = serde_json::from_value(serde_json::json!({
            "path": "/tmp", "tool": "claude", "cli": {},
        }))
        .unwrap();
        let error = client
            .create_session(&body, "epoch", PromptOrigin::Unknown)
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            DaemonClientError::Status {
                status: StatusCode::BAD_REQUEST,
                code: Some(ApiErrorCode::CreateHookFailed),
                ..
            }
        ));
        assert_eq!(error.to_string().contains("LOCAL_HOOK_SENTINEL"), unix);
        server.abort();
        if let Err(error) = server.await {
            assert!(error.is_cancelled(), "{error}");
        }
    }
}

#[tokio::test]
async fn empty_trash_waits_for_a_slow_batch_within_its_own_deadline() {
    for timeout in [Duration::from_millis(50), Duration::from_secs(10)] {
        let (base, server) = serve_tcp(|req| async move {
            assert_eq!(req.uri().path(), "/api/sessions/empty-trash");
            req.into_body().collect().await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            reply(
                200,
                [
                    (RUNTIME_EPOCH_HEADER, "epoch-1"),
                    (RUNTIME_REVISION_HEADER, "3"),
                ],
                r#"{"sessions":[],"failures":[]}"#,
            )
        })
        .await;
        let client = DaemonClient::new(&base, None).unwrap();
        let body = EmptyTrashBody {
            profile: "work".into(),
        };
        let result = client.empty_trash_within(&body, "epoch-1", timeout).await;
        if timeout < Duration::from_secs(1) {
            assert!(
                matches!(result, Err(DaemonClientError::Timeout)),
                "{result:?}"
            );
            server.abort();
            if let Err(error) = server.await {
                assert!(error.is_cancelled(), "{error}");
            }
        } else {
            assert_eq!(result.unwrap().cursor.revision, 3);
            server.await.unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn managed_resume_refusal_does_not_reflect_private_bodies() {
    for (unix, authenticated, cause) in [
        (false, false, "wrapper_contract_required"),
        (false, true, "wrapper_contract_required"),
        (true, false, "wrapper_contract_required"),
        (false, false, "pi_transcript_binding_required"),
        (false, true, "pi_transcript_binding_required"),
        (true, false, "pi_transcript_binding_required"),
        (false, false, "omp_transcript_binding_required"),
        (false, true, "omp_transcript_binding_required"),
        (true, false, "omp_transcript_binding_required"),
        (false, true, "previous_probe_failed"),
        (false, true, "previous_probe_failed_in_sandbox_transcript"),
        (true, false, "automatic_resume_disabled"),
        (false, false, "secret-token"),
    ] {
        let expected = match cause {
            "wrapper_contract_required" => ManagedResumeCause::WrapperContractRequired,
            "pi_transcript_binding_required" => ManagedResumeCause::PiTranscriptBindingRequired,
            "omp_transcript_binding_required" => ManagedResumeCause::OmpTranscriptBindingRequired,
            "previous_probe_failed" => ManagedResumeCause::PreviousProbeFailed,
            "previous_probe_failed_in_sandbox_transcript" => {
                ManagedResumeCause::PreviousProbeFailedInSandboxTranscript
            }
            "automatic_resume_disabled" => ManagedResumeCause::AutomaticResumeDisabled,
            _ => ManagedResumeCause::ExecutionContextUnattested,
        };
        let handler = move |req: Request<Incoming>| async move {
            assert_eq!(req.uri().path(), "/api/sessions/sess-1/start");
            req.into_body().collect().await.unwrap();
            reply(
                409,
                [
                    (ERROR_CODE_HEADER, "managed_resume_refused"),
                    (MANAGED_RESUME_CAUSE_HEADER, cause),
                    (RUNTIME_EPOCH_HEADER, "epoch-1"),
                    (RUNTIME_REVISION_HEADER, "3"),
                ],
                "private-path=/secret/store native-id=secret-id credential=secret-token",
            )
        };
        for committed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("api.sock");
            let (client, server, url) = if unix {
                (
                    unix_client(&socket).unwrap(),
                    serve_unix(&socket, handler).await,
                    "http://localhost".into(),
                )
            } else {
                let (url, server) = serve_tcp(handler).await;
                let client =
                    DaemonClient::new(&url, authenticated.then_some("secret-token")).unwrap();
                (client, server, url)
            };
            let error = if committed {
                client
                    .mutate_session(
                        "sess-1",
                        &SessionMutation::Start(StartSessionBody::default()),
                        "epoch-1",
                    )
                    .await
                    .unwrap_err()
            } else {
                client
                    .request_response(client.http.post(format!("{url}/api/sessions/sess-1/start")))
                    .await
                    .unwrap_err()
            };
            let message = error.to_string();
            assert_eq!(message, expected.message());
            assert!(!format!("{error:?}").contains("secret"));
            assert!(!message.contains("secret"), "{message}");
            if expected == ManagedResumeCause::PreviousProbeFailedInSandboxTranscript {
                assert!(
                    message.contains("set-session-id <session> \"\""),
                    "{message}"
                );
                assert!(!message.contains("<native-id>"), "{message}");
                assert!(!message.contains("--store"), "{message}");
            }
            if expected == ManagedResumeCause::WrapperContractRequired {
                assert!(message.contains("session.agent_execution_as"), "{message}");
                assert!(message.contains("session.agent_config_dir"), "{message}");
            }
            if matches!(
                expected,
                ManagedResumeCause::PiTranscriptBindingRequired
                    | ManagedResumeCause::OmpTranscriptBindingRequired
            ) {
                let agent = if expected == ManagedResumeCause::PiTranscriptBindingRequired {
                    "Pi"
                } else {
                    "OMP"
                };
                assert!(
                    message
                        .split(|ch: char| !ch.is_ascii_alphanumeric())
                        .any(|token| token == agent),
                    "{message}"
                );
            }
            if committed {
                assert!(
                    matches!(error, DaemonClientError::Committed { cursor, code, message: None }
                    if cursor.revision == 3 && code == ApiErrorCode::ManagedResumeRefused(expected))
                );
            } else {
                assert!(
                    matches!(error, DaemonClientError::Status { code: Some(code), body, .. }
                    if code == ApiErrorCode::ManagedResumeRefused(expected) && body.is_empty())
                );
            }
            server.await.unwrap();
        }
    }
}
