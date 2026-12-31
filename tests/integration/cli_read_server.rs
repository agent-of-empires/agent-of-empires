//! Real runtime router and client coverage.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agent_of_empires::cli::runtime_read::{attempt, ReadOutcome, ReadRequestSource, ScopedCommand};
use agent_of_empires::server::test_support::{
    build_router_for_test, build_test_app_state_cityhall, build_test_app_state_with_policy,
};
use agent_of_empires::server::AppState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TOKEN: &str = "server-token-valid";

/// Isolate app directories from user profiles.
struct TempAppDir {
    _dir: tempfile::TempDir,
    _env: agent_of_empires::server::test_support::RuntimeEnvGuard,
}

impl TempAppDir {
    fn new() -> Self {
        let mut env = agent_of_empires::server::test_support::RuntimeEnvGuard::read_lock();
        let dir = tempfile::tempdir().expect("temp app dir");
        env.bind(dir.path());
        Self {
            _dir: dir,
            _env: env,
        }
    }
}

fn hosts() -> Vec<String> {
    ["127.0.0.1", "localhost", "::1"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Serve the router on an ephemeral loopback port until the test ends.
async fn serve(state: Arc<AppState>) -> SocketAddr {
    serve_router(build_router_for_test(state)).await
}

async fn serve_router(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    address
}

fn read_source(address: SocketAddr, token: Option<&str>) -> ReadRequestSource {
    ReadRequestSource {
        explicit_url: Some(format!("http://{address}")),
        env_url: None,
        token: token.map(OsString::from),
        explicit_profile: None,
        env_profile: None,
    }
}

async fn execute(command: ScopedCommand<'_>, source: &ReadRequestSource) -> ReadOutcome {
    attempt(command, source).await
}

/// A bearer the daemon does not know is refused before the upgrade, and the
/// client reports it as unauthorized rather than a transport failure.
#[tokio::test]
#[serial_test::parallel]
async fn an_unknown_bearer_is_unauthorized() {
    let state =
        build_test_app_state_with_policy(Vec::new(), hosts(), Vec::new(), Some(TOKEN.to_string()));
    let address = serve(state).await;

    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        execute(
            ScopedCommand::Profile,
            &read_source(address, Some("client-token-invalid")),
        ),
    )
    .await
    .expect("the refusal arrives inside the establishment budget");

    assert_eq!(outcome.exit, 4);
    assert_eq!(outcome.stdout, None);
    assert_eq!(
        outcome.stderr.as_deref(),
        Some("daemon read: unauthorized\n")
    );
}

#[tokio::test]
#[serial_test::parallel]
async fn a_locked_down_daemon_reports_its_mode() {
    let state = build_test_app_state_cityhall(Vec::new());
    let address = serve(state).await;

    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        execute(ScopedCommand::Profile, &read_source(address, Some(TOKEN))),
    )
    .await
    .expect("the refusal arrives inside the establishment budget");

    assert_eq!(outcome.exit, 4);
    assert_eq!(outcome.stdout, None);
    let stderr = outcome.stderr.unwrap();
    assert!(
        stderr.starts_with("daemon read: cityhall_mode\n"),
        "{stderr}"
    );
    assert!(!stderr.contains("unauthorized"), "{stderr}");
}

/// The route answers a raw, unauthenticated upgrade request with a 401 and no
/// WebSocket frames: the gate is the router's, ahead of the handler.
#[tokio::test]
#[serial_test::parallel]
async fn the_route_refuses_an_unauthenticated_upgrade_with_401() {
    let state =
        build_test_app_state_with_policy(Vec::new(), hosts(), Vec::new(), Some(TOKEN.to_string()));
    let address = serve(state).await;

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            b"GET /api/runtime/read/ws HTTP/1.1\r\n\
              Host: 127.0.0.1\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Key: AAECAwQFBgcICQoLDA0ODw==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .expect("write request");
    let mut head = [0u8; 4096];
    let read = stream.read(&mut head).await.expect("read response");
    let response = String::from_utf8_lossy(&head[..read]).into_owned();

    assert!(
        response.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
        "unexpected response: {response}"
    );
    assert!(
        !response.contains("101 Switching Protocols"),
        "an unauthenticated caller must not be upgraded: {response}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn the_route_shares_the_daemon_credential_gate() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let _app = TempAppDir::new();
    for (configured_token, cookie, bearer) in [
        (Some(TOKEN), Some(TOKEN), None),
        (Some(TOKEN), Some(TOKEN), Some("wrong-token")),
        (None, None, None),
    ] {
        let state = build_test_app_state_with_policy(
            Vec::new(),
            hosts(),
            Vec::new(),
            configured_token.map(str::to_owned),
        );
        let address = serve(state).await;
        let mut request = format!("ws://{address}/api/runtime/read/ws")
            .into_client_request()
            .unwrap();
        if let Some(cookie) = cookie {
            request
                .headers_mut()
                .insert("Cookie", format!("aoe_token={cookie}").parse().unwrap());
        }
        if let Some(bearer) = bearer {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {bearer}").parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("the credential accepted by daemon auth must admit the runtime read");
        let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
        let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(hello["data"]["protocol_version"], 7);
        assert_eq!(hello["data"]["local_owner"], false);
        assert_eq!(hello["data"]["owner"]["uid"], serde_json::Value::Null);
        socket.close(None).await.unwrap();
        if configured_token.is_none() {
            let outcome = execute(ScopedCommand::Profile, &read_source(address, None)).await;
            assert_eq!(outcome.exit, 0, "{:?}", outcome.stderr);
            assert_eq!(
                outcome.stdout.as_deref(),
                Some("No profiles found.\nRun 'aoe' to create the first profile automatically.\n")
            );
        }
    }
}

/// A served read still reports unknown configuration through the shared preflight.
#[tokio::test]
#[serial_test::serial]
async fn a_served_read_still_runs_the_shared_preflight() {
    use agent_of_empires::session::APP_DIR_NAME_XDG;

    let base = TempAppDir::new();
    let home = std::path::PathBuf::from(base._dir.path());
    let xdg = home.join(".config");
    let app_dir = xdg.join(APP_DIR_NAME_XDG);
    std::fs::create_dir_all(&app_dir).expect("app dir");
    std::fs::write(
        app_dir.join("config.toml"),
        // Disable update checks while exercising unknown-key diagnostics.
        "not_a_real_key = 3\n\n[updates]\nupdate_check_mode = \"off\"\n",
    )
    .expect("config");

    let state =
        build_test_app_state_with_policy(Vec::new(), hosts(), Vec::new(), Some(TOKEN.to_string()));
    let address = serve(state).await;

    // Keep the in-process HTTP task schedulable while the child runs.
    let served = tokio::task::spawn_blocking({
        let (home, xdg) = (home.clone(), xdg.clone());
        move || run_cli(&home, &xdg, address, &["profile"])
    })
    .await
    .expect("the command task joins");

    assert_eq!(served.exit, 0, "served read failed: {}", served.stderr);
    assert!(
        served.stderr.contains("not_a_real_key"),
        "a served read must still report an unrecognized config key: {:?}",
        served.stderr
    );
}

/// `list` asks the Daemon it read, with the same credential, for the plugin notice.
#[tokio::test]
#[serial_test::serial]
async fn list_prints_the_plugin_notice_of_an_authenticated_daemon() {
    use axum::response::IntoResponse;

    let base = TempAppDir::new();
    let home = std::path::PathBuf::from(base._dir.path());
    let xdg = home.join(".config");
    let app_dir = xdg.join(agent_of_empires::session::APP_DIR_NAME_XDG);
    std::fs::create_dir_all(&app_dir).expect("app dir");
    std::fs::write(
        app_dir.join("config.toml"),
        "[updates]\nupdate_check_mode = \"off\"\n",
    )
    .expect("config");
    agent_of_empires::session::get_profile_dir("default").expect("profile dir");
    let mut session = agent_of_empires::session::Instance::new("one", "/tmp/one");
    session.source_profile = "default".into();
    let state =
        build_test_app_state_with_policy(vec![session], hosts(), Vec::new(), Some(TOKEN.into()));
    // A canned cache: a real one needs an installed plugin with a newer release.
    let app = build_router_for_test(state).layer(axum::middleware::from_fn(
        |request: axum::extract::Request, next: axum::middleware::Next| async move {
            let expected = format!("Bearer {TOKEN}");
            let authenticated = request
                .headers()
                .get("authorization")
                .is_some_and(|value| value.as_bytes() == expected.as_bytes());
            if request.uri().path() != "/api/plugins/updates/cached" || !authenticated {
                return next.run(request).await;
            }
            axum::Json(serde_json::json!({
                "pending": [{"id": "acme.kit", "source": "gh:acme/kit", "version": "2.0.0"}]
            }))
            .into_response()
        },
    ));
    let address = serve_router(app).await;

    let run = tokio::task::spawn_blocking(move || run_cli(&home, &xdg, address, &["list"]))
        .await
        .expect("the command task joins");

    assert_eq!(run.exit, 0, "list failed: {}", run.stderr);
    assert!(
        run.stderr.contains("Plugin updates: acme.kit"),
        "{:?} {:?}",
        run.stdout,
        run.stderr
    );
}

struct CliRun {
    exit: i32,
    stdout: String,
    stderr: String,
}

/// Run the CLI against the owned endpoint and child configuration root.
fn run_cli(
    home: &std::path::Path,
    xdg: &std::path::Path,
    address: SocketAddr,
    args: &[&str],
) -> CliRun {
    let output = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", xdg)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("AOE_DAEMON_TOKEN", TOKEN)
        .env_remove("AOE_DAEMON_URL")
        .env_remove("DO_NOT_TRACK")
        .env_remove("AGENT_OF_EMPIRES_PROFILE")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .arg(format!("--daemon-url=http://{address}"))
        .args(args)
        .output()
        .expect("the aoe binary runs");
    CliRun {
        exit: output.status.code().expect("normal child exit"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[tokio::test]
#[serial_test::parallel]
async fn restart_all_router_refuses_unauthorized_epoch_and_remote_caller() -> anyhow::Result<()> {
    use agent_of_empires::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use reqwest::StatusCode;
    use serde_json::{json, Value};

    let _home = TempAppDir::new();
    let state = build_test_app_state_with_policy(vec![], hosts(), vec![], Some(TOKEN.into()));
    let address = serve(state).await;
    let client = reqwest::Client::new();
    let url = format!("http://{address}/api");
    let info: Value = client
        .get(format!("{url}/runtime"))
        .bearer_auth(TOKEN)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let epoch = info["epoch"].as_str().unwrap();
    for (token, epoch, status, code) in [
        ("other-token", epoch, StatusCode::UNAUTHORIZED, None),
        (
            TOKEN,
            "replaced",
            StatusCode::CONFLICT,
            Some("runtime_epoch_mismatch"),
        ),
        (
            TOKEN,
            epoch,
            StatusCode::FORBIDDEN,
            Some("access_policy_denied"),
        ),
    ] {
        let response = client
            .post(format!("{url}/sessions/restart-all"))
            .bearer_auth(token)
            .header(RUNTIME_EPOCH_HEADER, epoch)
            .json(&json!({"parallel":1, "caller":{"context":"/tmp/unused,42,0","pane":"%1"}}))
            .send()
            .await?;
        assert_eq!(response.status(), status);
        if let Some(code) = code {
            assert_eq!(response.headers()[ERROR_CODE_HEADER], code);
        }
    }
    Ok(())
}

#[tokio::test]
#[serial_test::parallel]
async fn cli_restart_all_reports_each_target_without_replaying() -> anyhow::Result<()> {
    use agent_of_empires::daemon::{RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER};
    use axum::{
        routing::{get, post},
        Json,
    };
    use serde_json::{json, Value};

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let store = xdg
        .join(agent_of_empires::session::APP_DIR_NAME_XDG)
        .join("profiles/work/sessions.json");
    std::fs::create_dir_all(store.parent().unwrap())?;
    std::fs::write(&store, "not a local store")?;

    for mode in ["mixed", "lost", "old"] {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = captured.clone();
        let server = axum::Router::new()
            .route("/api/sessions", get(|| async { axum::http::StatusCode::OK }))
            .route("/api/runtime", get(move || async move {
                Json(json!({
                    "protocol_version": agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION,
                    "epoch": "epoch", "namespace": "fixture", "local_owner": false,
                    "profiles": ["work"], "read_only": false, "cityhall_mode": false,
                    "health": {"state": "healthy"},
                    "cli_terminal_restart_all": mode != "old",
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                }))
            }))
            .route("/api/sessions/restart-all", post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                requests.lock().unwrap().push((headers[RUNTIME_EPOCH_HEADER].clone(), body));
                let receipt = [
                    (RUNTIME_EPOCH_HEADER, "epoch"),
                    (RUNTIME_REVISION_HEADER, "2"),
                ];
                let outcome = if mode == "lost" { json!({}) } else { json!({
                    "profile": "work",
                    "targets": [
                        {"id":"a","title":"Fresh","outcome":{"status":"restarted","generation":2,"prior_session_id":"sid-a"}},
                        {"id":"e","title":"Declared","outcome":{"status":"restarted","generation":2,"prior_session_id":"sid-e","resume_command":"/resume sid-e"}},
                        {"id":"b","title":"Refused","outcome":{"status":"failed","code":"resume_failed","resume_session_id":"sid-b"}},
                        {"id":"c","title":"Changed","outcome":{"status":"skipped"}},
                        {"id":"d","title":"Unknown","outcome":{"status":"unconfirmed"}},
                        {"id":"f","title":"Busy","outcome":{"status":"failed","code":"lifecycle_locked"}}
                    ]
                })};
                (receipt, Json(outcome))
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, server).await });
        let path = home.path().to_owned();
        let child_xdg = xdg.clone();
        let result = tokio::task::spawn_blocking(move || {
            run_cli(
                &path,
                &child_xdg,
                address,
                &[
                    "--profile",
                    "work",
                    "session",
                    "restart",
                    "--all",
                    "--parallel",
                    "1",
                ],
            )
        })
        .await?;
        task.abort();
        assert_eq!(result.exit, 1, "{mode}: {}", result.stderr);
        match mode {
            "mixed" => {
                for text in [
                    "Restarted 2/6",
                    "failed for sid sid-a; the old conversation remains in the agent's history",
                    "failed for sid sid-e; reopen the old conversation in the agent with `/resume sid-e`",
                    "sid sid-b; preserved",
                    "Changed: skipped",
                    "Unknown: restart outcome unconfirmed",
                    "Busy: session lifecycle is busy; nothing was restarted",
                ] {
                    assert!(result.stdout.contains(text), "{text}: {}", result.stdout);
                }
            }
            "lost" => assert!(
                result.stderr.contains("Restart batch outcome unconfirmed"),
                "{}",
                result.stderr
            ),
            _ => assert!(result.stderr.contains("upgrade it"), "{}", result.stderr),
        }
        let posts = captured.lock().unwrap();
        assert_eq!(posts.len(), usize::from(mode != "old"));
        if let Some((epoch, body)) = posts.first() {
            assert_eq!(epoch, "epoch");
            assert_eq!(body["profile"], "work");
            assert_eq!(body["parallel"], 1);
            assert!(body["caller"].is_null());
        }
        assert_eq!(std::fs::read_to_string(&store)?, "not a local store");
    }
    Ok(())
}

#[tokio::test]
#[serial_test::parallel]
async fn terminal_restart_uses_the_selected_daemon_once() -> anyhow::Result<()> {
    use agent_of_empires::daemon::{RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER};
    use axum::{
        http::StatusCode,
        routing::{get, post},
        Json,
    };
    use serde_json::{json, Value};

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let store = xdg
        .join(agent_of_empires::session::APP_DIR_NAME_XDG)
        .join("profiles/work/sessions.json");
    std::fs::create_dir_all(store.parent().unwrap())?;
    let decoy = b"not a local session store";
    std::fs::write(&store, decoy)?;

    for (view, mode, text, success, posts) in [
        ("terminal", "ok", "Restarted session", true, 1),
        (
            "terminal",
            "fresh",
            "the old conversation remains in the agent's history",
            true,
            1,
        ),
        (
            "terminal",
            "fresh_declared",
            "reopen the old conversation in the agent with `/resume prior-id`",
            true,
            1,
        ),
        (
            "terminal",
            "resume_failed",
            "Resume failed for sid prior-id; preserved for explicit retry",
            false,
            1,
        ),
        (
            "terminal",
            "unsafe_resume_id",
            "Resume failed after start committed; the conversation is preserved for explicit retry",
            false,
            1,
        ),
        ("terminal", "lost", "Restart outcome unconfirmed", false, 1),
        (
            "terminal",
            "outcome_unconfirmed",
            "Restart outcome unconfirmed",
            false,
            1,
        ),
        ("terminal", "not_found", "404 Not Found", false, 1),
        ("terminal", "old_daemon", "upgrade it", false, 1),
        (
            "terminal",
            "session_archived",
            "session is archived",
            false,
            1,
        ),
        (
            "terminal",
            "session_trashed",
            "session is in trash",
            false,
            1,
        ),
        (
            "terminal",
            "launch_indeterminate",
            "Restart outcome unconfirmed",
            false,
            1,
        ),
        (
            "terminal",
            "surface_unavailable",
            "Structured view only",
            false,
            1,
        ),
        ("structured", "ok", "Restarted session", true, 1),
    ] {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = captured.clone();
        let server = axum::Router::new()
            .route("/api/sessions", get(|| async { StatusCode::OK }))
            .route("/api/runtime", get(|| async {
                Json(json!({
                    "protocol_version": agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION,
                    "epoch": "epoch", "namespace": "fixture", "local_owner": false,
                    "profiles": ["default", "work"], "read_only": false, "cityhall_mode": false,
                    "health": {"state": "healthy"},
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                }))
            }))
            .route("/api/runtime/snapshot", get(move || async move {
                Json(json!({
                    "cursor": {"epoch": "epoch", "revision": 1}, "health": {"state": "healthy"},
                    "capabilities": {"mutations": true, "native_interaction": false},
                    "default_profile": "default",
                    "profiles": [{"name": "default", "groups": [], "projects": []}, {"name": "work", "groups": [], "projects": []}],
                    "workspace_ordering": [], "global_projects": [],
                    "sessions": [
                        {"id": "decoy", "title": "Shared", "profile": "default", "view": "terminal"},
                        {"id": "selected", "title": "Shared", "profile": "work", "view": view}
                    ],
                }))
            }))
            .route("/api/sessions/{id}/restart", post(move |axum::extract::Path(id): axum::extract::Path<String>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                requests.lock().unwrap().push((id, headers[RUNTIME_EPOCH_HEADER].clone(), body));
                let mut receipt = axum::response::Response::builder()
                    .header(RUNTIME_EPOCH_HEADER, "epoch")
                    .header(RUNTIME_REVISION_HEADER, "2");
                let body = match mode {
                    "lost" => "{}".to_owned(),
                    "outcome_unconfirmed" | "not_found" => {
                        let status = if mode == "not_found" {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        };
                        return axum::response::Response::builder().status(status)
                            .header(agent_of_empires::daemon::ERROR_CODE_HEADER, mode)
                            .body(axum::body::Body::empty()).unwrap();
                    }
                    "old_daemon" => {
                        receipt = receipt.status(StatusCode::UNPROCESSABLE_ENTITY);
                        "{}".to_owned()
                    }
                    "resume_failed" | "unsafe_resume_id" => {
                        receipt = receipt.status(StatusCode::CONFLICT)
                            .header(agent_of_empires::daemon::ERROR_CODE_HEADER, "resume_failed");
                        let sid = if mode == "resume_failed" { "prior-id" } else { "never print this\n" };
                        json!({"resume_session_id": sid, "message": "never print this"}).to_string()
                    }
                    "launch_indeterminate" | "session_archived" | "session_trashed" => {
                        receipt = receipt.status(StatusCode::CONFLICT)
                            .header(agent_of_empires::daemon::ERROR_CODE_HEADER, mode);
                        "{}".to_owned()
                    }
                    "surface_unavailable" => {
                        receipt = receipt.status(StatusCode::BAD_REQUEST)
                            .header(agent_of_empires::daemon::ERROR_CODE_HEADER, mode);
                        "{}".to_owned()
                    }
                    _ => json!({"outcome": {
                        "lifecycle_generation": 1, "profile": "work", "target": null,
                        "prior_session_id": mode.starts_with("fresh").then_some("prior-id"),
                        "resume_command": (mode == "fresh_declared").then_some("/resume prior-id")
                    }}).to_string(),
                };
                receipt.body(axum::body::Body::from(body)).unwrap()
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, server).await });
        let path = home.path().to_owned();
        let child_xdg = xdg.clone();
        let result = tokio::task::spawn_blocking(move || {
            run_cli(
                &path,
                &child_xdg,
                address,
                &["--profile", "work", "session", "restart", "Shared"],
            )
        })
        .await?;
        task.abort();

        assert_eq!(result.exit == 0, success, "{mode}: {}", result.stderr);
        let output = if success {
            &result.stdout
        } else {
            &result.stderr
        };
        assert!(output.contains(text), "{mode}: {output}");
        for stream in [&result.stdout, &result.stderr] {
            assert!(!stream.contains("never print this"), "{mode}: {stream}");
        }
        if !success {
            assert!(result.stdout.is_empty(), "{mode}: {}", result.stdout);
        }
        if mode == "not_found" {
            assert!(
                !result.stderr.contains("outcome unconfirmed"),
                "{}",
                result.stderr
            );
        }
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), posts, "{mode}");
        if let Some((id, epoch, body)) = requests.first() {
            assert_eq!(id, "selected");
            assert_eq!(epoch, "epoch");
            assert_eq!(
                body["expected_terminal_profile"].as_str(),
                (view == "terminal").then_some("work"),
                "{view}: {mode}"
            );
            assert!(body["tool"].is_null() && body["profile"].is_null());
        }
        assert_eq!(std::fs::read(&store)?, decoy);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::parallel]
async fn terminal_start_checks_capability_and_never_replays_a_lost_receipt() -> anyhow::Result<()> {
    use agent_of_empires::daemon::{
        RUNTIME_EPOCH_HEADER, RUNTIME_PROTOCOL_VERSION, RUNTIME_REVISION_HEADER,
    };
    use axum::{
        body::{Body, Bytes},
        http::StatusCode,
        response::Response,
        routing::{get, post},
        Json,
    };
    use serde_json::{json, Value};

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let app = xdg.join(agent_of_empires::session::APP_DIR_NAME_XDG);
    let local = app.join("profiles/work/sessions.json");
    std::fs::create_dir_all(local.parent().unwrap())?;
    let decoy = br#"[{"id":"local-decoy","title":"Shared"}]"#;
    std::fs::write(&local, decoy)?;
    for (old, view, outcome, expected, posts) in [
        (true, "terminal", "ok", "aoe serve --restart", 0),
        (
            false,
            "structured",
            "surface_unavailable",
            "Structured view only",
            1,
        ),
        (false, "terminal", "lost", "Start outcome unconfirmed", 1),
        (
            false,
            "terminal",
            "session_archived",
            "session is archived",
            1,
        ),
        (
            false,
            "terminal",
            "session_trashed",
            "session is in trash",
            1,
        ),
        (
            false,
            "terminal",
            "start_failed",
            "check the Daemon logs",
            1,
        ),
        (
            false,
            "terminal",
            "sandbox_login_unsupported",
            "unsupported by this runtime",
            1,
        ),
        (
            false,
            "terminal",
            "sandbox_login_required",
            "aoe sandbox login",
            1,
        ),
        (
            false,
            "terminal",
            "before_start_hook_failed",
            "host_hooks.before_start",
            1,
        ),
        (
            false,
            "terminal",
            "malformed",
            "Start outcome unconfirmed",
            1,
        ),
        (false, "terminal", "ok", "", 1),
        (false, "terminal", "started", "", 1),
        (false, "terminal", "association_replaced", "", 1),
    ] {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = captured.clone();
        let server = axum::Router::new()
            .route("/api/sessions", get(|| async { StatusCode::OK }))
            .route("/api/runtime", get(move || async move {
                let mut info = json!({
                    "protocol_version": RUNTIME_PROTOCOL_VERSION, "epoch": "epoch",
                    "app_version": env!("CARGO_PKG_VERSION"), "cli_terminal_stop": true,
                    "namespace": "fixture", "local_owner": false, "profiles": ["default", "work"],
                    "read_only": false, "cityhall_mode": false, "health": {"state": "healthy"},
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                });
                if !old {
                    info["cli_terminal_start"] = true.into();
                }
                Json(info)
            }))
            .route("/api/runtime/snapshot", get(move || async move {
                Json(json!({
                    "cursor": {"epoch": "epoch", "revision": 1}, "health": {"state": "healthy"},
                    "capabilities": {"mutations": true, "native_interaction": false},
                    "default_profile": "default",
                    "profiles": [
                        {"name": "default", "groups": [], "projects": []},
                        {"name": "work", "groups": [], "projects": []}
                    ],
                    "workspace_ordering": [], "global_projects": [],
                    "sessions": [
                        {"id": "decoy", "title": "Shared", "profile": "default", "view": "terminal", "status": "Running"},
                        {"id": "selected", "title": "Shared", "profile": "work", "view": view, "status": "Running", "lifecycle_generation": 9}
                    ],
                }))
            }))
            .route("/api/sessions/{id}/start", post(move |axum::extract::Path(id): axum::extract::Path<String>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                let epoch = headers.get(RUNTIME_EPOCH_HEADER).cloned();
                requests.lock().unwrap().push((id, epoch, body));
                let mut response = Response::builder();
                let body = match outcome {
                    "lost" => {
                        response = response.header(RUNTIME_EPOCH_HEADER, "epoch")
                            .header(RUNTIME_REVISION_HEADER, "2");
                        Body::from_stream(futures_util::stream::once(async {
                            Err::<Bytes, _>(std::io::Error::other("lost response"))
                        }))
                    }
                    "ok" | "started" | "association_replaced" | "malformed" => {
                        response = response.header(RUNTIME_EPOCH_HEADER, "epoch")
                            .header(RUNTIME_REVISION_HEADER, "2");
                        match outcome {
                            "malformed" => Body::from("{}"),
                            "ok" => Body::from(r#"{"outcome":{"status":"already_ready"}}"#),
                            "started" => Body::from(r#"{"outcome":{"status":"started"}}"#),
                            _ => Body::from(json!({ "outcome": {
                                "status": outcome, "prior_session_id": "original-native-id", "after_failed_resume": true
                            }}).to_string()),
                        }
                    }
                    code => {
                        let status = match code {
                            "start_failed" => StatusCode::INTERNAL_SERVER_ERROR,
                            "before_start_hook_failed" => StatusCode::BAD_GATEWAY,
                            "surface_unavailable" => StatusCode::BAD_REQUEST,
                            _ => StatusCode::CONFLICT,
                        };
                        response = response.status(status)
                            .header(agent_of_empires::daemon::ERROR_CODE_HEADER, code);
                        if code == "start_failed" {
                            response = response.header(RUNTIME_EPOCH_HEADER, "epoch")
                                .header(RUNTIME_REVISION_HEADER, "2");
                            Body::from(r#"{"message":"private-working-directory"}"#)
                        } else {
                            Body::empty()
                        }
                    }
                };
                response.body(body).unwrap()
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, server).await });
        let path = home.path().to_owned();
        let child_xdg = xdg.clone();
        let result = tokio::task::spawn_blocking(move || {
            run_cli(
                &path,
                &child_xdg,
                address,
                &["--profile", "work", "session", "start", "Shared"],
            )
        })
        .await?;
        task.abort();
        assert_eq!(result.exit == 0, expected.is_empty(), "{}", result.stderr);
        assert!(result.stderr.contains(expected), "{}", result.stderr);
        if matches!(
            outcome,
            "start_failed" | "sandbox_login_required" | "before_start_hook_failed"
        ) {
            assert!(
                !result.stderr.contains("outcome unconfirmed"),
                "{}",
                result.stderr
            );
        }
        if outcome == "start_failed" {
            assert!(!result.stderr.contains("private-working-directory"));
        }
        if outcome == "association_replaced" {
            assert!(result
                .stdout
                .contains("original-native-id after a failed resume"));
        } else {
            assert!(!result.stdout.contains("replaced its association"));
            assert!(!result.stdout.contains("new conversation"));
        }
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), posts, "{outcome}: {}", result.stderr);
        if let Some((id, epoch, body)) = requests.first() {
            assert_eq!(id, "selected");
            assert_eq!(epoch.as_ref().unwrap(), "epoch");
            assert_eq!(body["expected_terminal_profile"], "work");
            assert!(body
                .as_object()
                .unwrap()
                .keys()
                .all(|key| { key == "expected_terminal_profile" || key == "size" }));
        }
        assert_eq!(std::fs::read(&local)?, decoy);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::parallel]
async fn add_project_remote_requires_the_fence_and_never_replays_a_lost_receipt(
) -> anyhow::Result<()> {
    use agent_of_empires::daemon::{
        RUNTIME_EPOCH_HEADER, RUNTIME_PROTOCOL_VERSION, RUNTIME_REVISION_HEADER,
    };
    use axum::{
        body::{Body, Bytes},
        http::StatusCode,
        response::Response,
        routing::{get, post},
        Json,
    };
    use serde_json::{json, Value};

    let home = tempfile::tempdir()?;
    std::fs::create_dir(home.path().join("frontend"))?;
    let xdg = home.path().join(".config");
    for (supports_attach, forbidden, expected) in [
        (false, false, "upgrade the Daemon"),
        (true, false, "outcome unconfirmed"),
        (true, true, "Daemon policy refused project attachment"),
    ] {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = captured.clone();
        let server = axum::Router::new()
            .route("/api/sessions", get(|| async { StatusCode::OK }))
            .route("/api/runtime", get(move || async move {
                let mut info = json!({
                    "protocol_version": RUNTIME_PROTOCOL_VERSION, "epoch": "epoch",
                    "app_version": env!("CARGO_PKG_VERSION"), "cli_set_worktree_name": true,
                    "namespace": "fixture", "local_owner": false, "profiles": ["default", "work"],
                    "read_only": false, "cityhall_mode": false, "health": {"state": "healthy"},
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                });
                if supports_attach {
                    info["cli_attach_project"] = true.into();
                }
                ([(RUNTIME_EPOCH_HEADER, "epoch"), (RUNTIME_REVISION_HEADER, "1")], Json(info))
            }))
            .route("/api/runtime/snapshot", get(|| async {
                Json(json!({
                    "cursor": {"epoch": "epoch", "revision": 1}, "health": {"state": "healthy"},
                    "capabilities": {"mutations": true, "native_interaction": false},
                    "default_profile": "default",
                    "profiles": [{"name": "default", "groups": [], "projects": []}, {"name": "work", "groups": [], "projects": []}],
                    "workspace_ordering": [], "global_projects": [],
                    "sessions": [{"id": "decoy", "title": "Shared", "profile": "default"}, {"id": "selected", "title": "Shared", "profile": "work"}],
                }))
            }))
            .route("/api/sessions/{id}/projects", post(move |axum::extract::Path(id): axum::extract::Path<String>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                requests.lock().unwrap().push((id, headers[RUNTIME_EPOCH_HEADER].clone(), body));
                if forbidden {
                    return Response::builder().status(StatusCode::FORBIDDEN)
                        .header(agent_of_empires::daemon::ERROR_CODE_HEADER, "access_policy_denied")
                        .body(Body::from(r#"{"message":"private-daemon-path"}"#)).unwrap();
                }
                Response::builder().header(RUNTIME_EPOCH_HEADER, "epoch").header(RUNTIME_REVISION_HEADER, "2")
                    .body(Body::from_stream(futures_util::stream::once(async {
                        Err::<Bytes, _>(std::io::Error::other("lost response"))
                    }))).unwrap()
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move { axum::serve(listener, server).await });
        let path = home.path().to_owned();
        let xdg = xdg.clone();
        let result = tokio::task::spawn_blocking(move || {
            run_cli(
                &path,
                &xdg,
                address,
                &[
                    "--no-autostart",
                    "--profile",
                    "work",
                    "session",
                    "add-project",
                    "Shared",
                    "frontend",
                    "--attach-existing-branch",
                ],
            )
        })
        .await?;
        task.abort();
        assert_ne!(result.exit, 0);
        assert!(result.stderr.contains(expected), "{}", result.stderr);
        if supports_attach && !forbidden {
            assert!(result.stderr.contains("aoe session show --json selected"));
        }
        let progress = "Attaching 'frontend' to 'Shared'; this can take several minutes.";
        assert_eq!(
            result.stderr.matches(progress).count(),
            usize::from(supports_attach)
        );
        if supports_attach {
            assert!(result.stderr.find(progress).unwrap() < result.stderr.find(expected).unwrap());
        }
        assert!(result.stdout.is_empty(), "{}", result.stdout);
        assert!(!result.stderr.contains("private-daemon-path"));
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), usize::from(supports_attach));
        if let Some((id, epoch, body)) = requests.first() {
            assert_eq!(id, "selected");
            assert_eq!(epoch, "epoch");
            assert_eq!(
                body,
                &json!({"project": "frontend", "expected_profile": "work", "attach_existing_branch": true})
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn set_base_remote_neither_depends_on_local_schema_nor_login_cache() -> anyhow::Result<()> {
    use agent_of_empires::server::{login::LoginManager, test_support};
    use agent_of_empires::session::{Instance, APP_DIR_NAME_XDG};
    use std::os::unix::ffi::OsStringExt;

    let _daemon_home = TempAppDir::new();
    let mut row = Instance::new("Selected session", "/no-local-checkout");
    row.source_profile = "main".into();
    row.base_branch_override = Some("old".into());
    let state = test_support::build_test_app_state_with_policy_configured(
        vec![row],
        hosts(),
        Vec::new(),
        Some(TOKEN.into()),
        |state| state.login_manager = Arc::new(LoginManager::new(Some("set-base test phrase"))),
    );
    test_support::seed_native_rows_for_test(&state).await;
    let address = serve(state.clone()).await;

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let app = xdg.join(APP_DIR_NAME_XDG);
    std::fs::create_dir_all(&app)?;
    let schema = (agent_of_empires::migrations::current_schema_version() + 1).to_string();
    let marker = app.join(".schema_version");
    std::fs::write(&marker, &schema)?;
    std::fs::write(app.join("remote-passphrase-sessions"), b"not a directory")?;

    let run = |endpoint: OsString, authenticated| {
        let home = home.path().to_path_buf();
        let xdg = xdg.clone();
        tokio::task::spawn_blocking(move || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_aoe"));
            command
                .current_dir(&home)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", xdg)
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("AOE_DAEMON_URL", endpoint)
                .env("DO_NOT_TRACK", "1")
                .env_remove("AGENT_OF_EMPIRES_PROFILE")
                .args([
                    "--no-autostart",
                    "--profile",
                    "main",
                    "session",
                    "set-base",
                    "Selected session",
                    "--clear",
                ]);
            if authenticated {
                command
                    .env("AOE_DAEMON_TOKEN", TOKEN)
                    .env("AOE_DAEMON_PASSPHRASE", "set-base test phrase");
            } else {
                command
                    .env_remove("AOE_DAEMON_TOKEN")
                    .env_remove("AOE_DAEMON_PASSPHRASE");
            }
            command.output()
        })
    };
    let invalid = run(OsString::from_vec(vec![0xff]), true).await??;
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("AOE_DAEMON_URL must be valid UTF-8"));

    let app = axum::Router::new().route(
        "/api/runtime",
        axum::routing::get(|| async { (axum::http::StatusCode::BAD_GATEWAY, "offline\tprobe") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let probe_address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = run(format!("http://{probe_address}").into(), false).await;
    server.abort();
    let output = output??;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("offlineprobe"), "{stderr:?}");
    assert!(!stderr.contains('\t'), "{stderr:?}");

    for (capability, health, read_only, message) in [
        (
            "cli_set_base",
            serde_json::json!({"state": "healthy"}),
            false,
            "Daemon does not support strict set-base; upgrade the Daemon",
        ),
        (
            "cli_set_base_selection",
            serde_json::json!({"state": "degraded", "code": "profile_data", "profiles": ["main"]}),
            false,
            "Daemon runtime is not ready",
        ),
        (
            "cli_set_base_selection",
            serde_json::json!({"state": "healthy"}),
            true,
            "Daemon does not allow mutations",
        ),
    ] {
        let mutations = !read_only && health["state"] == "healthy";
        let app = axum::Router::new().route(
            "/api/runtime",
            axum::routing::get(move || async move {
                (
                    [
                        (agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, "probe"),
                        (agent_of_empires::daemon::RUNTIME_REVISION_HEADER, "1"),
                    ],
                    axum::Json(serde_json::json!({
                        "protocol_version": agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION,
                        (capability): true,
                        "epoch": "probe",
                        "namespace": "test",
                        "local_owner": false,
                        "profiles": ["main"],
                        "read_only": read_only,
                        "cityhall_mode": false,
                        "health": health,
                        "interaction_capabilities": {
                            "mutations": mutations, "native_interaction": false
                        },
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let refused = run(format!("http://{address}").into(), true).await;
        server.abort();
        let refused = refused??;
        assert!(!refused.status.success());
        assert!(refused.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }

    let output = run(format!("http://{address}").into(), true).await??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "✓ Cleared diff base override for 'Selected session'\n"
    );
    assert_eq!(std::fs::read_to_string(marker)?, schema);
    let rows = test_support::load_instances_from_disk_for_test("main");
    assert_eq!(rows[0].base_branch_override, None);
    assert_eq!(rows[0].diff_base_generation, 1);
    Ok(())
}

#[tokio::test]
#[serial_test::parallel]
async fn rename_checks_support_and_never_replays_a_lost_receipt() -> anyhow::Result<()> {
    use agent_of_empires::daemon::{
        RUNTIME_EPOCH_HEADER, RUNTIME_PROTOCOL_VERSION, RUNTIME_REVISION_HEADER,
    };
    use axum::{
        body::{Body, Bytes},
        http::StatusCode,
        routing::{get, patch},
        Json,
    };
    use serde_json::{json, Value};

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let decoy = xdg
        .join(agent_of_empires::session::APP_DIR_NAME_XDG)
        .join("profiles/work/sessions.json");
    std::fs::create_dir_all(decoy.parent().unwrap())?;
    std::fs::write(&decoy, br#"[{"id":"local","title":"Shared"}]"#)?;
    for (outcome, expected) in [
        ("unsupported", "upgrade the Daemon"),
        ("lost", "outcome unconfirmed"),
        ("missing", "outcome unconfirmed"),
        ("not-applied", "No rename was applied"),
        (
            "committed",
            "✓ Renamed session: Actual previous title → New",
        ),
        ("group-only", "✓ Updated session: Canonical current title"),
    ] {
        let supports_rename = outcome != "unsupported";
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let server = axum::Router::new()
            .route("/api/sessions", get(|| async { StatusCode::OK }))
            .route("/api/runtime", get(move || async move {
                let mut info = json!({
                    "protocol_version": RUNTIME_PROTOCOL_VERSION, "epoch": "epoch",
                    "namespace": "fixture", "local_owner": false, "profiles": ["default", "work"],
                    "read_only": false, "cityhall_mode": false, "health": {"state": "healthy"},
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                });
                if supports_rename {
                    info["cli_rename"] = true.into();
                }
                ([(RUNTIME_EPOCH_HEADER, "epoch"), (RUNTIME_REVISION_HEADER, "1")], Json(info))
            }))
            .route("/api/runtime/snapshot", get(|| async {
                Json(json!({
                    "cursor": {"epoch": "epoch", "revision": 1}, "health": {"state": "healthy"},
                    "capabilities": {"mutations": true, "native_interaction": false},
                    "default_profile": "default",
                    "profiles": [{"name": "default", "groups": [], "projects": []}, {"name": "work", "groups": [], "projects": []}],
                    "workspace_ordering": [], "global_projects": [],
                    "sessions": [{"id": "decoy", "title": "Shared", "profile": "default"}, {"id": "selected", "title": "Shared", "profile": "work"}],
                }))
            }))
            .route("/api/sessions/{id}", patch(move |axum::extract::Path(id): axum::extract::Path<String>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                sent.send((id, headers[RUNTIME_EPOCH_HEADER].clone(), body)).unwrap();
                if outcome == "not-applied" {
                    return axum::response::Response::builder().status(StatusCode::SERVICE_UNAVAILABLE)
                        .header(agent_of_empires::daemon::ERROR_CODE_HEADER, "rename_not_applied")
                        .body(Body::empty()).unwrap();
                }
                let body = match outcome {
                    "lost" => Body::from_stream(futures_util::stream::once(async {
                        Err::<Bytes, _>(std::io::Error::other("lost response"))
                    })),
                    "missing" => Body::from(r#"{"outcome":{"warnings":[]}}"#),
                    "group-only" => Body::from(r#"{"outcome":{"warnings":[],"cli":{"old_title":"Canonical current title","title":"Canonical current title"}}}"#),
                    _ => Body::from(r#"{"outcome":{"warnings":[],"cli":{"old_title":"Actual previous title","title":"New","new_branch":"team/next"}}}"#),
                };
                axum::response::Response::builder().header(RUNTIME_EPOCH_HEADER, "epoch").header(RUNTIME_REVISION_HEADER, "2")
                    .body(body).unwrap()
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, server).await });
        let (path, xdg) = (home.path().to_owned(), xdg.clone());
        let result = tokio::task::spawn_blocking(move || {
            let mut args = vec![
                "--no-autostart",
                "--profile",
                "work",
                "session",
                "rename",
                "Shared",
                "--group",
                "  ",
            ];
            if outcome != "group-only" {
                args.extend(["--title", "New", "--branch", "team/next"]);
            }
            run_cli(&path, &xdg, address, &args)
        })
        .await?;
        server.abort();
        if matches!(outcome, "committed" | "group-only") {
            assert_eq!(result.exit, 0, "{}", result.stderr);
            assert!(result.stdout.contains(expected), "{}", result.stdout);
            if outcome == "committed" {
                assert!(result
                    .stdout
                    .contains("✓ Branch renamed to: team/next (worktree directory unchanged)"));
            }
        } else {
            assert_ne!(result.exit, 0);
            assert!(result.stdout.is_empty(), "{}", result.stdout);
            assert!(result.stderr.contains(expected), "{}", result.stderr);
            if outcome == "not-applied" {
                assert!(
                    !result.stderr.contains("outcome unconfirmed"),
                    "{}",
                    result.stderr
                );
            }
        }
        if supports_rename {
            let (id, epoch, body) = received.try_recv()?;
            assert_eq!(id, "selected");
            assert_eq!(epoch, "epoch");
            assert_eq!(body["group"], "");
            if outcome == "group-only" {
                assert_eq!(body["cli"], json!({"expected_profile":"work"}));
                assert!(body["title"].is_null());
            } else {
                assert_eq!(body["title"], "New");
                assert_eq!(
                    body["cli"],
                    json!({"expected_profile":"work", "branch":"team/next"})
                );
            }
        }
        assert!(
            received.try_recv().is_err(),
            "rename must not send another mutation"
        );
        assert_eq!(
            std::fs::read(&decoy)?,
            br#"[{"id":"local","title":"Shared"}]"#
        );
    }
    Ok(())
}

#[test]
fn daemon_session_writes_without_autostart_leave_pending_local_migration_untouched(
) -> anyhow::Result<()> {
    use agent_of_empires::session::APP_DIR_NAME_XDG;

    let home = tempfile::tempdir()?;
    let xdg = home.path().join(".config");
    let app = xdg.join(APP_DIR_NAME_XDG);
    let profile = app.join("profiles/main");
    std::fs::create_dir_all(&profile)?;
    std::fs::write(app.join(".schema_version"), "69")?;
    let sessions = br#"[{"id":"s1","title":"old","favorited_at":null}]"#;
    let file = profile.join("sessions.json");
    std::fs::write(&file, sessions)?;
    for args in [
        &["set-base", "s1", "--clear"][..],
        &["add-project", "s1", "frontend"][..],
        &["rename", "s1", "--title", "changed"][..],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_aoe"))
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", &xdg)
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("DO_NOT_TRACK", "1")
            .env_remove("AOE_DAEMON_URL")
            .env_remove("AGENT_OF_EMPIRES_PROFILE")
            .args(["--no-autostart", "session"])
            .args(args)
            .output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("daemon"));
        assert_eq!(std::fs::read_to_string(app.join(".schema_version"))?, "69");
        assert_eq!(std::fs::read(&file)?, sessions);
    }
    Ok(())
}
