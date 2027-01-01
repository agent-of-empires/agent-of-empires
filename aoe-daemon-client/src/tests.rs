use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    Request, Response,
};
use std::{convert::Infallible, future::Future};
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

fn serve_stream<S, H, F, B>(stream: S, handler: H) -> JoinHandle<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let handler = std::sync::Mutex::new(Some(handler));
    tokio::spawn(async move {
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
    })
}

async fn serve_tcp<H, F, B>(handler: H) -> (String, JoinHandle<()>)
where
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_stream(stream, handler).await.unwrap();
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
async fn serve_unix<H, F, B>(path: &std::path::Path, handler: H) -> JoinHandle<()>
where
    H: FnOnce(Request<Incoming>) -> F + Send + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_stream(stream, handler).await.unwrap();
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
        let _ = tx.send(CapturedRequest {
            method: parts.method.to_string(),
            path: path.to_string(),
            epoch: parts
                .headers
                .get(RUNTIME_EPOCH_HEADER)
                .map(|value| value.to_str().unwrap().to_owned()),
        });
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
            "running_hooks",
        ),
        (
            r#"{"error":"sandbox_image_update_failed","message":"Couldn't download the sandbox image: not enough disk space.","stage":"pulling_image","reference":"creation-ref"}"#,
            "Couldn't download the sandbox image: not enough disk space.",
            "pulling_image",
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
    // It says what the removal deletes, which the user has to read before agreeing.
    assert!(unix.should_read_error_body(Some(ApiErrorCode::ContainerRemovalRequired)));
    assert!(!unix.should_read_error_body(None));
    assert!(!bearer.should_read_error_body(Some(ApiErrorCode::CreateHookFailed)));
    assert!(anonymous.should_read_error_body(None));
    for code in [
        ApiErrorCode::AttachProjectRefused,
        ApiErrorCode::AttachBranchExists,
        ApiErrorCode::OutcomeUnconfirmed,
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
    for body in [
        "",
        "PRIVATE_ATTACH_DIAGNOSTIC",
        r#"{"diagnostics":"PRIVATE_ATTACH_DIAGNOSTIC"}"#,
    ] {
        let message = daemon_status_message(code.status(), Some(code), body);
        assert_eq!(
            message,
            "The outcome is unconfirmed. Check canonical state before retrying."
        );
    }
    let public = "Attachment outcome unconfirmed. The session's sandbox container was removed; files outside mounted folders were lost.";
    let body = serde_json::json!({
        "message": public,
        "diagnostics": "PRIVATE_ATTACH_DIAGNOSTIC",
    })
    .to_string();
    let message = daemon_status_message(code.status(), Some(code), &body);
    assert_eq!(message, public);
    assert!(!message.contains("committed"));
    assert!(!message.contains("PRIVATE_ATTACH_DIAGNOSTIC"));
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = calls.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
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
                .await
                .unwrap();
            }
        });
        let result = DaemonClient::new(&base, None)
            .unwrap()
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
        server.abort();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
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
                                remove_container: false,
                                leave_container: false,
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

const EDIT_PRIVATE_PATH: &str = "/private/daemon/sandbox.sock";
const EDIT_LOSS: &str = " The session's sandbox container had already been removed, including files it wrote outside its mounted folders. The next start creates a new container.";

async fn name_edit_patch_error(client: &DaemonClient, worktree_only: bool) -> DaemonClientError {
    if worktree_only {
        client
            .set_worktree_name(
                "sess-1",
                &SetWorktreeNameBody {
                    name: "renamed".into(),
                    rename_branch: false,
                    expected_profile: Some("work".into()),
                    remove_container: true,
                    leave_container: false,
                },
                "epoch-1",
            )
            .await
            .unwrap_err()
    } else {
        client
            .rename_session(
                "sess-1",
                &RenameSessionBody {
                    title: Some("renamed".into()),
                    group: None,
                    profile: None,
                    rename_branch: false,
                    cli: Some(CliRenameOptions {
                        expected_profile: "work".into(),
                        branch: None,
                    }),
                    remove_container: true,
                    leave_container: false,
                },
                "epoch-1",
            )
            .await
            .unwrap_err()
    }
}

async fn check_name_edit_patch(request: Request<Incoming>, worktree_only: bool, unix: bool) {
    assert_eq!(request.method(), reqwest::Method::PATCH);
    assert_eq!(
        request.uri().path(),
        if worktree_only {
            "/api/sessions/sess-1/worktree-name"
        } else {
            "/api/sessions/sess-1"
        }
    );
    assert_eq!(request.headers()[RUNTIME_EPOCH_HEADER], "epoch-1");
    assert_eq!(
        request
            .headers()
            .get(AUTHORIZATION)
            .map(HeaderValue::as_bytes),
        (!unix).then_some(b"Bearer test-token".as_slice()),
    );
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["remove_container"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn name_edit_patch_keeps_slow_typed_loss_notice_without_paths() {
    use futures_util::{stream, StreamExt};
    use hyper::body::Frame;
    use tokio::sync::oneshot;

    for (worktree_only, unix) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let (arrived, observed) = oneshot::channel();
        let (release_headers, headers_released) = oneshot::channel();
        let (started_body, observed_body) = oneshot::channel();
        let (release_body, body_released) = oneshot::channel();
        let handler = move |request| async move {
            check_name_edit_patch(request, worktree_only, unix).await;
            arrived.send(()).unwrap();
            headers_released.await.unwrap();
            let code = ApiErrorCode::SessionRunning;
            let json = Bytes::from(
                serde_json::json!({
                    "error": code.as_str(),
                    "message": format!("Refused at {EDIT_PRIVATE_PATH}.{EDIT_LOSS}"),
                })
                .to_string(),
            );
            let first = stream::iter([Ok::<_, Infallible>(Frame::data(json.slice(..1)))]);
            let rest = stream::once(async move {
                started_body.send(()).unwrap();
                body_released.await.unwrap();
                Ok(Frame::data(json.slice(1..)))
            });
            Response::builder()
                .status(code.status())
                .header(ERROR_CODE_HEADER, code.as_str())
                .body(http_body_util::StreamBody::new(first.chain(rest)))
                .unwrap()
        };
        let (client, server) = if unix {
            let socket = root.path().join("api.sock");
            (
                unix_client(&socket).unwrap(),
                serve_unix(&socket, handler).await,
            )
        } else {
            let (base, server) = serve_tcp(handler).await;
            (
                DaemonClient::new(&base, Some("test-token")).unwrap(),
                server,
            )
        };
        let pending =
            tokio::spawn(async move { name_edit_patch_error(&client, worktree_only).await });
        for (observed, release) in [(observed, release_headers), (observed_body, release_body)] {
            tokio::time::timeout(Duration::from_secs(10), observed)
                .await
                .expect("fixture did not reach the next response phase")
                .unwrap();
            tokio::time::pause();
            tokio::time::advance(DEFAULT_TIMEOUT + Duration::from_secs(1)).await;
            tokio::time::resume();
            let _ = release.send(());
        }
        let error = pending.await.unwrap();
        assert!(
            matches!(
                error,
                DaemonClientError::Status {
                    status: StatusCode::CONFLICT,
                    code: Some(ApiErrorCode::SessionRunning),
                    truncated: false,
                    ..
                }
            ),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("Stop the session"), "{message}");
        assert!(message.ends_with(EDIT_LOSS), "{message}");
        assert!(!format!("{error:?}").contains(EDIT_PRIVATE_PATH));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn name_edit_patch_redacts_legacy_and_invalid_bodies_without_losing_status() {
    let with_notice = serde_json::json!({
        "message": format!("Could not apply the edit at {EDIT_PRIVATE_PATH}.{EDIT_LOSS}"),
    })
    .to_string();
    let legacy = serde_json::json!({
        "error": "container_leave_required",
        "message": EDIT_PRIVATE_PATH,
    })
    .to_string();
    let session_running = Some(ApiErrorCode::SessionRunning);
    let aside_loss = " A sandbox container that had been set aside was removed, including files it held outside its mounted folders.";
    for (status, code, body, truncated, notice) in [
        (409, None, legacy.clone(), false, ""),
        (
            409,
            Some(ApiErrorCode::ContainerLeaveRequired),
            legacy,
            false,
            "",
        ),
        (
            409,
            session_running,
            format!("{{\"message\":\"{EDIT_PRIVATE_PATH}{EDIT_LOSS}"),
            false,
            "",
        ),
        (
            409,
            session_running,
            with_notice.clone() + &" ".repeat(MAX_ERROR_BODY_BYTES),
            true,
            "",
        ),
        (
            403,
            Some(ApiErrorCode::ReadOnly),
            with_notice.clone(),
            false,
            "",
        ),
        (500, None, with_notice, false, EDIT_LOSS),
        (
            409,
            session_running,
            serde_json::json!({"message": format!("Refused at {EDIT_PRIVATE_PATH}.{aside_loss}")})
                .to_string(),
            false,
            aside_loss,
        ),
    ] {
        for worktree_only in [false, true] {
            let body = body.clone();
            let (base, server) = serve_tcp(move |request| async move {
                check_name_edit_patch(request, worktree_only, false).await;
                reply(
                    status,
                    code.into_iter().flat_map(ApiErrorCode::header),
                    body,
                )
            })
            .await;
            let client = DaemonClient::new(&base, Some("test-token")).unwrap();
            let error = name_edit_patch_error(&client, worktree_only).await;
            let DaemonClientError::Status {
                status: got_status,
                code: got_code,
                ref body,
                truncated: got_truncated,
            } = error
            else {
                panic!("expected a status error, got {error:?}");
            };
            assert_eq!(got_status.as_u16(), status);
            assert_eq!(got_code, code);
            assert_eq!(got_truncated, truncated);
            assert_eq!(body, notice);
            if !notice.is_empty() {
                assert!(error.to_string().ends_with(notice));
            }
            assert!(!format!("{error:?}").contains(EDIT_PRIVATE_PATH));
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn name_edit_patch_loss_exception_does_not_apply_to_other_requests() {
    let (base, server) = serve_tcp(|request| async move {
        assert_eq!(request.uri().path(), "/api/sessions/sess-1/stop");
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer test-token");
        reply(
            409,
            ApiErrorCode::SessionRunning.header(),
            serde_json::json!({"message": format!("Refused at {EDIT_PRIVATE_PATH}.{EDIT_LOSS}")})
                .to_string(),
        )
    })
    .await;
    let client = DaemonClient::new(&base, Some("test-token")).unwrap();
    let error = client
        .mutate_session("sess-1", &SessionMutation::Stop, "epoch-1")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, DaemonClientError::Status {
            status: StatusCode::CONFLICT,
            code: Some(ApiErrorCode::SessionRunning),
            body,
            ..
        } if body.is_empty()),
        "{error:?}"
    );
    assert!(!error.to_string().contains(EDIT_LOSS));
    server.await.unwrap();
}

#[test]
fn name_edit_patch_blank_consent_uses_consequence_fallback() {
    for (code, consequence) in [
        (ApiErrorCode::ContainerRemovalRequired, "deletes the files"),
        (
            ApiErrorCode::ContainerLeaveRequired,
            "stays behind with the files",
        ),
    ] {
        let fallback = daemon_status_message(StatusCode::CONFLICT, Some(code), "");
        assert!(fallback.contains(consequence), "{fallback}");
        for message in ["", " \t \n", "\u{1b}"] {
            let body = serde_json::json!({"message": message}).to_string();
            assert_eq!(
                daemon_status_message(StatusCode::CONFLICT, Some(code), &body),
                fallback
            );
        }
        if code == ApiErrorCode::ContainerLeaveRequired {
            assert!(fallback.contains("next start creates a new container"));
            assert!(fallback.contains("keep changing the session's folder"));
        }
    }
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
        let _ = server.await;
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
            let _ = server.await;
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
        (false, false, "secret-token"),
    ] {
        let expected = match cause {
            "wrapper_contract_required" => ManagedResumeCause::WrapperContractRequired,
            "pi_transcript_binding_required" => ManagedResumeCause::PiTranscriptBindingRequired,
            "omp_transcript_binding_required" => ManagedResumeCause::OmpTranscriptBindingRequired,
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
