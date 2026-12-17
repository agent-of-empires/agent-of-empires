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
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    let app = build_router_for_test(state);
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

#[tokio::test]
#[serial_test::parallel]
async fn missing_credentials_are_refused_by_the_daemon_policy() {
    let state =
        build_test_app_state_with_policy(Vec::new(), hosts(), Vec::new(), Some(TOKEN.to_string()));
    let address = serve(state).await;

    let outcome: ReadOutcome = execute(ScopedCommand::Profile, &read_source(address, None)).await;
    assert_eq!(outcome.exit, 4);
    assert_eq!(outcome.stdout, None);
    assert_eq!(
        outcome.stderr.as_deref(),
        Some("daemon read: unauthorized\n")
    );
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
        (false, "structured", "ok", "cannot `aoe session start`", 0),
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

#[test]
fn set_base_no_autostart_leaves_pending_local_migration_untouched() -> anyhow::Result<()> {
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
    let output = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", xdg)
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("DO_NOT_TRACK", "1")
        .env_remove("AOE_DAEMON_URL")
        .env_remove("AGENT_OF_EMPIRES_PROFILE")
        .args(["--no-autostart", "session", "set-base", "s1", "--clear"])
        .output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("daemon"));
    assert_eq!(std::fs::read_to_string(app.join(".schema_version"))?, "69");
    assert_eq!(std::fs::read(file)?, sessions);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn a_failed_host_hook_does_not_poison_runtime_reads() {
    use agent_of_empires::cli::Cli;
    use agent_of_empires::server::test_support;
    use agent_of_empires::session::{Instance, Status};
    use clap::Parser;
    let home = TempAppDir::new();
    let _shell = crate::common::EnvGuard::new(&["SHELL"])
        .and_set("SHELL", which::which("sh").expect("host hooks require sh"));
    agent_of_empires::session::create_profile("main").unwrap();
    agent_of_empires::session::create_profile("healthy").unwrap();
    let failure = agent_of_empires::session::config::repo_config::run_before_session_hooks(
        &["sh -c 'printf \"hook failure evidence\\n\" >&2; exit 7'".into()],
        home._dir.path(),
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(failure.contains("\nstderr:\nhook failure evidence"));
    let mut failed = Instance::new("failed hook row", home._dir.path().to_str().unwrap());
    failed.id = "failed-hook".into();
    failed.tool = "claude".into();
    failed.source_profile = "main".into();
    failed.status = Status::Error;
    failed.last_error.set(failure.clone());
    let mut healthy = Instance::new("healthy independent row", "/healthy-repo");
    healthy.id = "healthy-row".into();
    healthy.tool = "claude".into();
    healthy.source_profile = "healthy".into();
    test_support::seed_instances_on_disk_for_test("main", vec![failed.clone()]);
    test_support::seed_instances_on_disk_for_test("healthy", vec![healthy]);
    let state =
        build_test_app_state_with_policy(vec![failed], hosts(), Vec::new(), Some(TOKEN.into()));
    test_support::accept_runtime_read_cache_for_test(&state).await;
    {
        let mut rows = state.instances.write().await;
        let failed = rows.iter_mut().find(|row| row.id == "failed-hook").unwrap();
        failed.status = Status::Error;
        failed.last_error.set(failure.clone());
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = build_router_for_test(state.clone());
    let shutdown = state.shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .unwrap();
    });
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        let mut request = format!("ws://{address}/api/runtime/read/ws")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let hello = socket.next().await.unwrap().unwrap();
        let hello: serde_json::Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
        assert_eq!(hello["kind"], "hello");
        let snapshot = socket.next().await.unwrap().unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
        assert_eq!(snapshot["kind"], "snapshot");
        let failed = snapshot["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "failed-hook")
            .unwrap();
        assert_eq!(failed["last_error"], failure);
        socket.close(None).await.unwrap();
        while let Some(message) = socket.next().await {
            if matches!(message.unwrap(), Message::Close(_)) {
                break;
            }
        }
        snapshot
    })
    .await
    .unwrap();
    let mut source = read_source(address, Some(TOKEN));
    source.explicit_profile = Some("main".into());
    let cases: &[&[&str]] = &[
        &["aoe", "list", "--json"],
        &["aoe", "status", "--json"],
        &["aoe", "session", "show", "failed-hook", "--json"],
        &["aoe", "session", "list-trash"],
        &["aoe", "group", "list"],
        &["aoe", "profile"],
        &["aoe", "project", "list"],
    ];
    for argv in cases {
        let cli = Cli::parse_from(*argv);
        let outcome = execute(
            agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
            &source,
        )
        .await;
        assert_eq!(outcome.exit, 0, "{argv:?}: {:?}", outcome.stderr);
        if argv.get(2) == Some(&"show") {
            let shown: serde_json::Value =
                serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
            assert_eq!(shown["id"], "failed-hook");
            assert_eq!(shown["status"], "error");
        } else if argv.get(1) == Some(&"list") {
            let listed: serde_json::Value =
                serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
            assert_eq!(listed[0]["id"], "failed-hook");
        } else if argv.get(1) == Some(&"profile") {
            let profiles = outcome.stdout.unwrap();
            assert!(profiles.contains("main") && profiles.contains("healthy"));
        }
    }
    source.explicit_profile = Some("healthy".into());
    let cli = Cli::parse_from(["aoe", "list", "--json"]);
    let outcome = execute(
        agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
        &source,
    )
    .await;
    assert_eq!(outcome.exit, 0, "{:?}", outcome.stderr);
    let listed: serde_json::Value =
        serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
    assert_eq!(listed[0]["id"], "healthy-row");
    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/cli-read/snapshot.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)
        .unwrap()
        .validate(&snapshot["data"])
        .unwrap();
    state.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
#[serial_test::serial]
async fn registered_project_text_and_native_paths_survive_runtime_reads() {
    use agent_of_empires::cli::Cli;
    use agent_of_empires::server::test_support;
    use agent_of_empires::session::{projects, Instance, Project, ProjectScope};
    use clap::Parser;
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/cli-read/snapshot.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)
        .unwrap();
    for (directory, name, branch) in [
        ("team\twork", "native-path", None),
        ("name-project", "display\n\tname", None),
        ("branch-project", "branch-text", Some("feature\nbranch")),
    ] {
        let home = TempAppDir::new();
        agent_of_empires::session::create_profile("main").unwrap();
        agent_of_empires::session::create_profile("healthy").unwrap();
        let path = home._dir.path().join(directory);
        std::fs::create_dir(&path).unwrap();
        let path = path.canonicalize().unwrap();
        let committed = projects::add(
            "main",
            ProjectScope::Global,
            Project::new(name, path.to_str().unwrap(), ProjectScope::Global)
                .with_base_branch(branch.map(str::to_owned)),
            false,
        )
        .unwrap();
        let project = &committed.projects[committed.result];
        let mut main = Instance::new("main row", home._dir.path().to_str().unwrap());
        main.id = "main-row".into();
        main.tool = "claude".into();
        main.source_profile = "main".into();
        let mut healthy = Instance::new("independent healthy row", "/healthy-repo");
        healthy.id = "healthy-row".into();
        healthy.tool = "claude".into();
        healthy.source_profile = "healthy".into();
        test_support::seed_instances_on_disk_for_test("main", vec![main.clone()]);
        test_support::seed_instances_on_disk_for_test("healthy", vec![healthy]);
        let state =
            build_test_app_state_with_policy(vec![main], hosts(), Vec::new(), Some(TOKEN.into()));
        test_support::accept_runtime_read_cache_for_test(&state).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = build_router_for_test(state.clone());
        let shutdown = state.shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
        });
        let mut source = read_source(address, Some(TOKEN));
        source.explicit_profile = Some("main".into());
        let cli = Cli::parse_from(["aoe", "project", "list", "--scope", "global", "--json"]);
        let outcome = execute(
            agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
            &source,
        )
        .await;
        assert_eq!(outcome.exit, 0, "{directory:?}: {:?}", outcome.stderr);
        let listed: serde_json::Value =
            serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
        assert_eq!(
            listed[0]["name"], project.name,
            "registered project missing for {directory:?}"
        );
        assert_eq!(listed[0]["path"], project.path);
        assert_eq!(
            listed[0]["default_base_branch"],
            serde_json::to_value(branch).unwrap()
        );

        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|row| row.id == "main-row")
            .unwrap()
            .project_path = project.path.clone();
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            let mut request = format!("ws://{address}/api/runtime/read/ws")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(hello.to_text().unwrap()).unwrap()
                    ["kind"],
                "hello"
            );
            let snapshot = socket.next().await.unwrap().unwrap();
            let snapshot: serde_json::Value =
                serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
            assert_eq!(snapshot["kind"], "snapshot");
            let row = snapshot["data"]["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "main-row")
                .unwrap();
            assert_eq!(row["project_path"], project.path);
            socket.close(None).await.unwrap();
            while let Some(message) = socket.next().await {
                if matches!(message.unwrap(), Message::Close(_)) {
                    break;
                }
            }
            snapshot
        })
        .await
        .unwrap();
        validator.validate(&snapshot["data"]).unwrap();
        let cases: &[&[&str]] = &[
            &["aoe", "list", "--json"],
            &["aoe", "status", "--json"],
            &["aoe", "session", "show", "main-row", "--json"],
            &["aoe", "session", "list-trash"],
            &["aoe", "group", "list"],
            &["aoe", "profile"],
            &["aoe", "project", "list"],
        ];
        for argv in cases {
            let cli = Cli::parse_from(*argv);
            let outcome = execute(
                agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
                &source,
            )
            .await;
            assert_eq!(
                outcome.exit, 0,
                "{directory:?} {argv:?}: {:?}",
                outcome.stderr
            );
            if argv.get(1) == Some(&"list") {
                let rows: serde_json::Value =
                    serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
                assert_eq!(rows[0]["id"], "main-row");
            }
        }
        source.explicit_profile = Some("healthy".into());
        let cli = Cli::parse_from(["aoe", "list", "--json"]);
        let outcome = execute(
            agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
            &source,
        )
        .await;
        assert_eq!(outcome.exit, 0, "{directory:?}: {:?}", outcome.stderr);
        let rows: serde_json::Value =
            serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
        assert_eq!(rows[0]["id"], "healthy-row");
        state.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
#[serial_test::serial]
async fn archive_and_trash_after_a_clock_correction_remain_readable() {
    use agent_of_empires::cli::Cli;
    use agent_of_empires::server::test_support;
    use agent_of_empires::session::Instance;
    use clap::Parser;

    let _home = TempAppDir::new();
    agent_of_empires::session::create_profile("main").unwrap();
    agent_of_empires::session::create_profile("healthy").unwrap();
    let future = agent_of_empires::time::Timestamp::parse_rfc3339("9999-12-31T23:59:59Z").unwrap();
    let mut live = Instance::new("clock live", "/repo");
    live.id = "live-row".into();
    live.source_profile = "main".into();
    let mut archived = Instance::new("clock archive", "/repo");
    archived.id = "archived-row".into();
    archived.source_profile = "main".into();
    archived.created_at = future;
    archived.archive();
    let mut trashed = Instance::new("clock trash", "/repo");
    trashed.id = "trashed-row".into();
    trashed.source_profile = "main".into();
    trashed.created_at = future;
    trashed.trash();
    assert!(archived.archived_at.unwrap() < future);
    assert!(trashed.trashed_at.unwrap() < future);
    let archived_at = serde_json::to_value(archived.archived_at).unwrap();
    let trashed_at = serde_json::to_value(trashed.trashed_at).unwrap();
    let mut healthy = Instance::new("independent healthy row", "/healthy-repo");
    healthy.id = "healthy-row".into();
    healthy.source_profile = "healthy".into();
    let main = vec![live, archived, trashed];
    test_support::seed_instances_on_disk_for_test("main", main.clone());
    test_support::seed_instances_on_disk_for_test("healthy", vec![healthy.clone()]);
    let mut instances = main;
    instances.push(healthy);
    let state =
        build_test_app_state_with_policy(instances, hosts(), Vec::new(), Some(TOKEN.into()));
    test_support::accept_runtime_read_cache_for_test(&state).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = build_router_for_test(state.clone());
    let shutdown = state.shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .unwrap();
    });
    let mut source = read_source(address, Some(TOKEN));
    source.explicit_profile = Some("main".into());
    let cases: &[&[&str]] = &[
        &["aoe", "list", "--json"],
        &["aoe", "status", "--json"],
        &["aoe", "session", "show", "live-row", "--json"],
        &["aoe", "session", "list-trash"],
        &["aoe", "group", "list"],
        &["aoe", "profile"],
        &["aoe", "project", "list"],
    ];
    for argv in cases {
        let cli = Cli::parse_from(*argv);
        let outcome = execute(
            agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
            &source,
        )
        .await;
        assert_eq!(outcome.exit, 0, "{argv:?}: {:?}", outcome.stderr);
        if argv.get(1) == Some(&"list") {
            let rows: serde_json::Value =
                serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
            let rows = rows.as_array().unwrap();
            let ids: std::collections::BTreeSet<_> =
                rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(
                ids,
                ["live-row", "archived-row", "trashed-row"]
                    .into_iter()
                    .collect()
            );
            for (id, field, timestamp, bucket) in [
                ("archived-row", "archived_at", &archived_at, "archived"),
                ("trashed-row", "trashed_at", &trashed_at, "trashed"),
            ] {
                let row = rows.iter().find(|row| row["id"] == id).unwrap();
                assert_eq!(&row[field], timestamp);
                assert_eq!(row["created_at"], serde_json::to_value(future).unwrap());
                assert_eq!(row["state"], bucket);
            }
        }
        if argv.get(2) == Some(&"list-trash") {
            assert!(outcome.stdout.as_deref().unwrap().contains("clock trash"));
        }
    }
    source.explicit_profile = Some("healthy".into());
    let cli = Cli::parse_from(["aoe", "list", "--json"]);
    let outcome = execute(
        agent_of_empires::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
        &source,
    )
    .await;
    assert_eq!(outcome.exit, 0, "{:?}", outcome.stderr);
    let rows: serde_json::Value = serde_json::from_str(outcome.stdout.as_deref().unwrap()).unwrap();
    assert_eq!(rows[0]["id"], "healthy-row");
    state.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
