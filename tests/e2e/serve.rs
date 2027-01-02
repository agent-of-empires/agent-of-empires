//! Real daemon lifecycle and serve-dialog flows.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{
    app_dir_in, bind_saved_port, pick_free_port, pid_alive, require_node, require_tmux,
    wait_for_port, wait_until, TuiTestHarness,
};

#[cfg(unix)]
fn seed_orphan_cleanup(h: &TuiTestHarness, names: &[&str]) -> PathBuf {
    use agent_of_empires::session::{Instance, Status, WorktreeInfo};

    let rows: Vec<_> = names
        .iter()
        .map(|name| {
            let path = h.home_path().join(name);
            let mut row = Instance::new(name, path.to_str().unwrap());
            row.status = Status::Stopped;
            row.worktree_info = Some(WorktreeInfo {
                branch: (*name).into(),
                main_repo_path: h.home_path().to_string_lossy().into_owned(),
                managed_by_aoe: true,
                created_at: agent_of_empires::time::Timestamp::now(),
                base_branch: None,
            });
            row
        })
        .collect();
    let path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
    path
}

const SERVE_FIXTURE_PASSPHRASE: &str = "fixture-serve-settings-passphrase";

fn tunnel_settings_harness(name: &str) -> TuiTestHarness {
    let mut h = TuiTestHarness::new_in_tmp(name);
    h.stop_daemon_on_drop();
    h.remove_env("AOE_SERVE_PORT");
    h.set_env("AOE_SERVE_PASSPHRASE", SERVE_FIXTURE_PASSPHRASE);
    let bin = h.install_path_command("cloudflared");
    std::fs::write(
        bin.join("cloudflared"),
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n\
         [ -e \"$HOME/fail-tunnel\" ] && exit 1\n\
         echo 'https://fixture.trycloudflare.com' >&2\nexec sleep 3600\n",
    )
    .unwrap();
    h
}

fn read_daemon_launch(h: &TuiTestHarness) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(daemon_launch_path(h)).unwrap()).unwrap()
}

#[test]
#[parallel]
fn serve_settings_survive_autostart() {
    let mut h = tunnel_settings_harness("serve_settings");
    let port = pick_free_port().to_string();
    h.run_cli_ok(&["serve", "--core-only"]);
    let core_pid = daemon_pid(&h).unwrap();
    let output = h.run_cli(&["serve", "--remote", "--no-tailscale", "--port", &port]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(out.contains("Waiting for the Daemon"), "{out}");
    assert_eq!(
        stderr.matches("https://fixture.trycloudflare.com").count(),
        1
    );
    if cfg!(feature = "web") {
        assert!(stderr.contains("Scan this QR code"), "{stderr}");
    }
    let pid = daemon_pid(&h).unwrap();
    assert_ne!(pid, core_pid);
    let unchanged = h.run_cli_ok(&["serve", "--remote", "--no-open"]);
    assert!(unchanged.contains("no restart was needed"), "{unchanged}");
    assert_eq!(daemon_pid(&h), Some(pid));

    h.run_cli_ok(&["serve", "--stop"]);
    h.remove_env("AOE_SERVE_PASSPHRASE");
    let error = h.run_cli_exit(2, &["list"]);
    assert!(
        error.contains("Set AOE_SERVE_PASSPHRASE and try again")
            && error.contains("aoe serve --core-only"),
        "{error}"
    );
    h.set_env("AOE_SERVE_PASSPHRASE", SERVE_FIXTURE_PASSPHRASE);
    h.run_cli_ok(&["list"]);
    let launch = read_daemon_launch(&h);
    assert_eq!(launch["port"], port.parse::<u16>().unwrap());
    assert_eq!(launch["remote"], true);
}

#[test]
#[parallel]
fn serve_settings_tui_can_turn_off_autostart() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("serve_settings_tui");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    h.spawn_tui();
    h.wait_for_ready();
    h.send_keys("s");
    h.wait_for("Settings");
    h.send_keys("/");
    h.type_text("Web dashboard on autostart");
    h.wait_for("Web dashboard on autostart");
    h.send_keys("Enter");
    h.send_keys("Enter");
    h.send_keys("C-s");
    let config = app_dir_in(h.home_path()).join("config.toml");
    wait_until(Duration::from_secs(5), Duration::from_millis(25), || {
        let raw = std::fs::read_to_string(&config).map_err(|error| error.to_string())?;
        let saved: toml::Table = toml::from_str(&raw).map_err(|error| error.to_string())?;
        (saved["serve"]["enabled"].as_bool() == Some(false))
            .then_some(())
            .ok_or_else(|| h.capture_screen())
    });
    h.send_keys("Escape");
    h.send_keys("Escape");
    h.wait_for_ready();
    h.send_keys("q");
    h.wait_for("Quit Agent of Empires");
    h.send_keys("y");
    h.wait_for_exit(Duration::from_secs(10));
    h.run_cli_ok(&["serve", "--stop"]);
    h.run_cli_ok(&["list"]);
    assert_eq!(read_daemon_launch(&h)["core_only"], true);
}

#[test]
#[parallel]
fn serve_settings_failed_replacement_preserves_config_and_rollback() {
    let h = tunnel_settings_harness("serve_settings_failure");
    let port = pick_free_port().to_string();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&["serve", "--remote", "--no-tailscale", "--port", &port]);
    let pid = daemon_pid(&h);
    let config = app_dir_in(h.home_path()).join("config.toml");
    let saved = std::fs::read(&config).unwrap();
    let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let taken = occupied.local_addr().unwrap().port().to_string();
    let error = h.run_cli_err(&["serve", "--port", &taken, "--no-open"]);
    assert!(
        error.contains(&format!("Cannot bind Web Daemon to 127.0.0.1:{taken}")),
        "{error}"
    );
    assert_eq!(daemon_pid(&h), pid);
    assert_eq!(std::fs::read(&config).unwrap(), saved);

    std::fs::write(h.home_path().join("fail-tunnel"), "").unwrap();
    let error = h.run_cli_err(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    assert!(error.contains("aoe serve --rollback"), "{error}");
    assert_eq!(std::fs::read(&config).unwrap(), saved);
    std::fs::remove_file(h.home_path().join("fail-tunnel")).unwrap();
    h.run_cli_ok(&["serve", "--rollback"]);
    let launch = read_daemon_launch(&h);
    assert_eq!(launch["port"], port.parse::<u16>().unwrap());
    assert_eq!(launch["remote"], true);
}

#[test]
#[parallel]
fn serve_settings_resolve_auth_again_for_changed_host() {
    let mut h = TuiTestHarness::new_in_tmp("serve_settings_host");
    h.stop_daemon_on_drop();
    h.set_env("AOE_SERVE_PASSPHRASE", "fixture-serve-settings-passphrase");
    let port = pick_free_port().to_string();
    h.run_cli_ok(&[
        "serve",
        "--port",
        &port,
        "--auth",
        "passphrase",
        "--no-open",
    ]);
    let output = h.run_cli(&["serve", "--host", "0.0.0.0", "--no-open"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("SECURITY WARNING: Binding to 0.0.0.0")
    );
    let launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(daemon_launch_path(&h)).unwrap()).unwrap();
    assert_eq!(launch["auth_mode"], "token");
    assert_eq!(launch["port"], port.parse::<u16>().unwrap());
}

#[test]
#[parallel]
fn serve_settings_preserve_token_mode_second_factor() {
    let mut h = TuiTestHarness::new_in_tmp("serve_settings_second_factor");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_SERVE_PORT");
    const SECRET: &str = "fixture-original-serve-passphrase";
    h.set_env("AOE_SERVE_PASSPHRASE", "");
    h.run_cli_ok(&["serve", "--core-only"]);
    let pid = daemon_pid(&h).unwrap();
    let config = app_dir_in(h.home_path()).join("config.toml");
    let before = std::fs::read(&config).unwrap();
    let port = pick_free_port().to_string();
    let refused = h.run_cli_err(&["serve", "--port", &port, "--auth", "token", "--no-open"]);
    assert!(
        refused.contains("passphrase must not be empty"),
        "{refused}"
    );
    assert_eq!(daemon_pid(&h), Some(pid));
    assert_eq!(std::fs::read(config).unwrap(), before);

    h.set_env("AOE_SERVE_PASSPHRASE", SECRET);
    h.run_cli_ok(&["serve", "--port", &port, "--auth", "token", "--no-open"]);
    assert_original_passphrase_login(&h, SECRET);

    h.set_env("AOE_SERVE_PASSPHRASE", "fixture-other-shell-passphrase");
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    assert_original_passphrase_login(&h, SECRET);
    let pid = daemon_pid(&h);
    let refused = h.run_cli_err(&[
        "serve",
        "--auth",
        "token",
        "--passphrase",
        "fixture-new-passphrase",
        "--no-open",
    ]);
    assert!(
        refused.contains("passphrase protecting saved logins"),
        "{refused}"
    );
    assert_eq!(daemon_pid(&h), pid);
    assert_original_passphrase_login(&h, SECRET);
    h.run_cli_ok(&["serve", "--stop"]);

    h.remove_env("AOE_SERVE_PASSPHRASE");
    let error = h.run_cli_err(&["acp", "status", "no-such-session"]);
    assert!(
        error.contains("Set AOE_SERVE_PASSPHRASE and try again"),
        "{error}"
    );
    assert!(!daemon_pid_path(&h).exists());

    let logins = app_dir_in(h.home_path()).join("login_sessions.toml");
    let saved = std::fs::read(&logins).unwrap();
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    assert_eq!(std::fs::read(logins).unwrap(), saved);
}

#[test]
#[parallel]
fn serve_settings_preserve_saved_restrictions_on_private_promotion() {
    let mut h = TuiTestHarness::new_in_tmp("serve_settings_restrictions");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_CITYHALL_MODE");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--read-only",
        "--cityhall",
        "--behind-proxy",
        "--allowed-host",
        "portal.example",
        "--allowed-origin",
        "https://portal.example:8443",
        "--no-open",
    ]);
    let read = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(daemon_launch_path(&h)).unwrap()).unwrap()
    };
    let restricted = read();

    h.run_cli_ok(&["serve", "--stop"]);
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    let promoted = read();
    for field in [
        "read_only",
        "cityhall",
        "behind_proxy",
        "allowed_host",
        "allowed_origin",
    ] {
        assert_eq!(promoted[field], restricted[field], "{field}");
    }
    assert_eq!(promoted["read_only"], true);
    assert_eq!(promoted["cityhall"], true);

    h.run_cli_ok(&["serve", "--stop"]);
    h.run_cli_ok(&["serve", "--core-only"]);
    let socket = app_dir_in(h.home_path()).join("daemon/api.sock");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            agent_of_empires::daemon::local_unix_client(socket)
                .unwrap()
                .patch_settings(&serde_json::json!({"serve": {"enabled": false}}))
                .await
                .unwrap();
        });
    h.run_cli_ok(&[
        "serve",
        "--port",
        &pick_free_port().to_string(),
        "--no-open",
    ]);
    let promoted = read();
    assert_eq!(promoted["read_only"], false);
    assert_eq!(promoted["cityhall"], false);
}

#[cfg(unix)]
#[test]
#[parallel]
fn serve_settings_refuse_pre_transport_daemon_without_disk_fallback() {
    use std::os::unix::process::CommandExt;

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }

    let h = TuiTestHarness::new_in_tmp("serve_settings_legacy");
    let app = app_dir_in(h.home_path());
    let config = app.join("config.toml");
    let before = std::fs::read(&config).unwrap();
    nix::unistd::mkfifo(
        &h.home_path().join("serve"),
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let child = ChildGuard(
        std::process::Command::new("cat")
            .arg0("aoe")
            .arg("serve")
            .current_dir(h.home_path())
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    std::fs::write(daemon_pid_path(&h), pid.to_string()).unwrap();
    let error = h.run_cli_err(&["serve", "--host", "localhost", "--port", "43210"]);
    assert!(
        error.contains("does not support updating Web serving settings"),
        "{error}"
    );
    assert!(pid_alive(pid as i32));
    assert_eq!(daemon_pid(&h), Some(pid));
    assert_eq!(std::fs::read(config).unwrap(), before);
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn policy_promotion_retires_runtime_socket_and_reports_ready_with_new_policy() {
    use agent_of_empires::daemon::{local_unix_client, RuntimeFrame, RuntimeSnapshot};
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{error::ProtocolError, Error, Message};

    let mut h = TuiTestHarness::new_in_tmp("policy_promotion");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_CITYHALL_MODE");
    h.remove_env("AOE_CITYHALL_BUNDLE_URL");
    h.remove_env("AOE_CITYHALL_BUNDLE_TOKEN");
    h.run_cli_ok(&["serve", "--core-only"]);
    let socket = app_dir_in(h.home_path()).join("daemon/api.sock");
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (mut updates, _) = tokio_tungstenite::client_async("ws://localhost/api/runtime/ws", stream)
        .await
        .unwrap();
    let hello = tokio::time::timeout(Duration::from_secs(10), updates.next())
        .await
        .expect("predecessor did not send Hello")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let RuntimeFrame::Hello(old) = serde_json::from_str::<RuntimeFrame<RuntimeSnapshot>>(&hello)
        .expect("decode predecessor Hello")
    else {
        panic!("expected predecessor Hello");
    };
    assert!(!old.read_only && !old.cityhall_mode);

    let notify_path = h.home_path().join("ready.sock");
    let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();
    let port = pick_free_port();
    let mut successor = tokio::process::Command::from(h.cli_command(&[
        "serve",
        "--foreground",
        "--no-open",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--behind-proxy",
        "--auth",
        "passphrase",
        "--passphrase",
        "fixture-passphrase",
        "--read-only",
        "--cityhall",
        "--allowed-host",
        "aoe.example.test",
        "--allowed-origin",
        "https://ui.example.test",
    ]))
    .env("NOTIFY_SOCKET", notify_path)
    .kill_on_drop(true)
    .spawn()
    .unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let mut buf = [0; 1024];
        loop {
            let len = notify.recv(&mut buf).await.unwrap();
            if buf[..len]
                .split(|byte| *byte == b'\n')
                .any(|line| line == b"READY=1")
            {
                break;
            }
        }
    })
    .await
    .expect("policy successor never sent READY=1");

    // Probe on the first readiness signal, without waiting for a later health check.
    let sdk = local_unix_client(&socket).unwrap();
    let ready = sdk
        .runtime_info_for_peer(successor.id().unwrap())
        .await
        .unwrap();
    assert_ne!(ready.epoch, old.epoch);
    assert!(ready.local_owner && ready.read_only && ready.cityhall_mode);
    assert!(!ready.interaction_capabilities.mutations);
    assert!(!ready.interaction_capabilities.native_interaction);
    assert_ready_policy(&socket, port).await;

    // This is the predecessor's already-upgraded socket, not a new connection.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match updates.next().await {
                None
                | Some(Ok(Message::Close(_)))
                | Some(Err(
                    Error::ConnectionClosed
                    | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake),
                )) => break,
                // A buffered Ping can trigger an automatic Pong after the peer has closed.
                Some(Err(Error::Io(error))) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("unexpected predecessor WebSocket error: {error}"),
            }
        }
    })
    .await
    .expect("predecessor WebSocket survived the policy change");
    h.run_cli_ok(&["serve", "--stop"]);
    assert!(successor.wait().await.unwrap().success());
}

#[cfg(unix)]
async fn assert_ready_policy(socket: &std::path::Path, port: u16) {
    use agent_of_empires::daemon::ApiErrorCode;
    use reqwest::StatusCode;

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for (host, origin, status) in [
        (
            "aoe.example.test",
            "https://ui.example.test",
            StatusCode::UNAUTHORIZED,
        ),
        (
            "other.example.test",
            "https://ui.example.test",
            StatusCode::FORBIDDEN,
        ),
        (
            "aoe.example.test",
            "https://other.example.test",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let response = client
            .get(format!("http://127.0.0.1:{port}/api/sessions"))
            .header("Host", host)
            .header("Origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{host}, {origin}");
        if status == StatusCode::UNAUTHORIZED {
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["error"], "login_required");
        } else {
            let [(header, value)] = ApiErrorCode::AccessPolicyDenied.header();
            assert_eq!(response.headers().get(header).unwrap(), value);
        }
    }

    let owner = reqwest::Client::builder()
        .unix_socket(socket)
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for (path, code) in [
        ("sessions", ApiErrorCode::ReadOnly),
        ("projects", ApiErrorCode::CityhallMode),
    ] {
        let response = owner
            .post(format!("http://localhost/api/{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        let [(header, value)] = code.header();
        assert_eq!(response.headers().get(header).unwrap(), value);
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn last_local_writers_refuse_an_unreachable_daemon() {
    use std::{io::Write, process::Stdio};

    let h = TuiTestHarness::new_in_tmp("cli-writers-offline");
    let rows = seed_orphan_cleanup(&h, &["orphan"]);
    let store = h.home_path().join(".claude/projects/import");
    std::fs::create_dir_all(&store).unwrap();
    let transcript = serde_json::json!({"cwd": h.home_path(), "type": "user", "message": {"content": "Import me"}});
    std::fs::write(store.join("conversation.jsonl"), transcript.to_string()).unwrap();

    let before = std::fs::read(&rows).unwrap();
    for command in [
        &["session", "import", "--all", "--yes"][..],
        &["session", "set-session-id", "orphan", ""],
        &["worktree", "cleanup", "--force"],
    ] {
        let mut child = h
            .cli_command(&[&["--daemon-url", "http://127.0.0.1:0"][..], command].concat())
            .current_dir(h.home_path())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Refusal can close stdin before the confirmation reaches the child.
        if let Err(error) = child.stdin.take().unwrap().write_all(b"yes\n") {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe,
                "{command:?}: write confirmation: {error}"
            );
        }
        let output = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command:?}");
        assert!(
            error.contains("endpoint")
                || error.contains("transport")
                || error.contains("unreachable"),
            "{command:?}: {error}"
        );
        assert_eq!(std::fs::read(&rows).unwrap(), before, "{command:?}");
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_import_and_resume_target_commit_through_the_running_daemon() {
    use agent_of_empires::session::{Instance, ResumeIntent};

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli-import-resume");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_CITYHALL_MODE");
    let daemon_store = h.home_path().join("daemon-claude");
    h.set_env("CLAUDE_CONFIG_DIR", daemon_store.to_str().unwrap());
    h.run_cli_ok(&["serve", "--core-only"]);
    h.remove_env("CLAUDE_CONFIG_DIR");
    let store = h.home_path().join(".claude");
    let transcripts = store.join("projects/import");
    std::fs::create_dir_all(&transcripts).unwrap();
    let transcript = serde_json::json!({"cwd": h.home_path(), "type": "user", "message": {"content": "Import me"}});
    std::fs::write(
        transcripts.join("conversation.jsonl"),
        transcript.to_string(),
    )
    .unwrap();

    let preview = h.run_cli_ok(&["session", "import", "--all", "--dry-run"]);
    assert!(
        preview.contains("Import me")
            && preview.contains("Dry run")
            && preview.contains(store.to_str().unwrap())
    );
    let rows = h.try_read_sessions();
    assert!(rows.is_null() || rows.as_array().is_some_and(Vec::is_empty));
    h.run_cli_ok(&["session", "import", "--all", "--yes", "--group", "imports"]);
    let row: Instance = serde_json::from_value(h.read_sessions()[0].clone()).unwrap();
    assert_eq!(row.resume_intent, ResumeIntent::Use("conversation".into()));
    assert_eq!(row.group_path, "imports");
    let duplicate = h.run_cli_ok(&["session", "import", "--all", "--yes"]);
    assert!(duplicate.contains("1 already imported"));

    h.run_cli_ok(&["session", "set-session-id", &row.id, ""]);
    let row: Instance = serde_json::from_value(h.read_sessions()[0].clone()).unwrap();
    assert_eq!(row.resume_intent, ResumeIntent::Cleared);
}

#[cfg(unix)]
#[test]
#[parallel]
fn full_worktree_cleanup_confirms_rows_and_checkouts_on_the_daemon() {
    use agent_of_empires::git::GitWorktree;
    use std::{io::Write, process::Stdio};

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli-worktree-cleanup");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_CITYHALL_MODE");
    std::fs::write(h.home_path().join("blocked"), b"not a directory").unwrap();
    let rows = seed_orphan_cleanup(&h, &["orphan", "with-history", "blocked/checkout"]);
    let mut existing = h.read_sessions();
    existing[1]["agent_session_id"] = serde_json::json!("retained-conversation");
    let retained_id = existing[1]["id"].as_str().unwrap().to_owned();
    std::fs::write(&rows, serde_json::to_vec(&existing).unwrap()).unwrap();
    let repo = h.project_path();
    crate::harness::init_git_repo(&repo);
    let checkout = h.home_path().join("checkout");
    GitWorktree::new(repo.clone())
        .unwrap()
        .create_worktree("feature", &checkout, true, None)
        .unwrap();
    h.run_cli_ok(&["serve", "--core-only"]);

    let run = |consent: &str| {
        let mut child = h
            .cli_command(&["worktree", "cleanup", "--force"])
            .current_dir(&repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(consent.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let before = std::fs::read(&rows).unwrap();
    assert!(run("no\n").contains("Cleanup cancelled"));
    assert_eq!(std::fs::read(&rows).unwrap(), before);
    assert!(checkout.is_dir());
    let applied = run("yes\n");
    assert!(
        applied.contains("Cleanup complete: 2 items removed"),
        "{applied}"
    );
    assert!(
        applied.contains(&format!(
            r#"Kept "with-history" ({retained_id}): it has a saved conversation"#
        )) && applied.contains(&format!("aoe rm --purge {retained_id}")),
        "{applied}"
    );
    assert!(
        applied.contains("checkout could not be verified"),
        "{applied}"
    );
    let remaining = h.read_sessions();
    let remaining: Vec<_> = remaining
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["title"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, ["with-history", "blocked/checkout"]);
    assert!(!checkout.exists());
}

#[cfg(unix)]
#[test]
#[parallel]
fn orphan_cleanup_cli_previews_declines_and_applies() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("orphan-cleanup-cli");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    std::fs::write(h.home_path().join("blocked"), b"not a directory").unwrap();
    let rows = seed_orphan_cleanup(&h, &["blocked/checkout", "orphan"]);
    let before = std::fs::read(&rows).unwrap();
    let offline = h.run_cli(&[
        "--no-autostart",
        "worktree",
        "cleanup",
        "--sessions-only",
        "--force",
    ]);
    assert!(!offline.status.success());
    assert_eq!(std::fs::read(&rows).unwrap(), before);
    h.run_cli_ok(&["serve", "--core-only"]);
    let before = std::fs::read(&rows).unwrap();
    let entries = || {
        std::fs::read_dir(rows.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before_entries = entries();
    let worktree = ["worktree", "cleanup", "--sessions-only"];
    let preview = h.run_cli_ok(&worktree);
    assert!(preview.contains("orphan") && preview.contains("Dry-run"));
    assert!(preview.contains("could not be verified") && preview.contains("blocked/checkout"));
    assert!(preview.contains("A parent path is not a directory"));
    let offset = h.run_cli_ok(&[
        "worktree",
        "cleanup",
        "--sessions-only",
        "--offset",
        "1",
        "--force",
    ]);
    assert!(offset.contains("blocked/checkout") && !offset.contains("Remove these"));
    assert_eq!(std::fs::read(&rows).unwrap(), before);
    assert_eq!(entries(), before_entries);

    let args = ["worktree", "cleanup", "--sessions-only", "--force"];
    let cancelled = h.run_cli_with_stdin(&args, "");
    assert!(cancelled.status.success());
    assert!(String::from_utf8_lossy(&cancelled.stdout).contains("Cleanup cancelled"));
    assert_eq!(std::fs::read(&rows).unwrap(), before);

    let done = h.run_cli_with_stdin(&args, "yes\n");
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(String::from_utf8_lossy(&done.stdout).contains("Removed Session"));
    let rows: Vec<agent_of_empires::session::Instance> =
        serde_json::from_slice(&std::fs::read(rows).unwrap()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.title.as_str())
            .collect::<Vec<_>>(),
        ["blocked/checkout"]
    );
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn orphan_cleanup_apply_refuses_unchecked_checkout_without_writing() {
    use agent_of_empires::daemon::{
        local_unix_client, ApiErrorCode, DaemonClientError, OrphanSessionApplyBody,
        OrphanSessionPlanBody,
    };

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("orphan-cleanup-unchecked");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    let rows = seed_orphan_cleanup(&h, &["orphan", "blocked/checkout"]);
    h.run_cli_ok(&["serve", "--core-only"]);
    let sdk = local_unix_client(app_dir_in(h.home_path()).join("daemon/api.sock")).unwrap();
    let (info, _) = sdk.runtime_info_with_cursor().await.unwrap();
    let plan = sdk
        .plan_orphan_sessions(
            &OrphanSessionPlanBody {
                profile: None,
                prepare_apply: true,
                offset: 0,
            },
            &info.epoch,
        )
        .await
        .unwrap()
        .outcome;
    assert_eq!(plan.sessions.len(), 2);

    let before = std::fs::read(&rows).unwrap();
    std::fs::write(h.home_path().join("blocked"), b"not a directory").unwrap();
    let apply = OrphanSessionApplyBody {
        plan_id: plan.plan_id.unwrap(),
        discard: false,
    };
    assert!(matches!(
        sdk.apply_orphan_session_plan(&apply, &info.epoch).await,
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::CleanupInventoryUnavailable),
            ..
        })
    ));
    assert_eq!(std::fs::read(&rows).unwrap(), before);
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn orphan_cleanup_apply_refuses_wrong_epoch_and_never_expands_a_plan() {
    use agent_of_empires::daemon::{
        local_unix_client, ApiErrorCode, DaemonClientError, OrphanSessionApplyBody,
        OrphanSessionPlanBody,
    };

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("orphan-cleanup-fence");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    std::fs::create_dir(h.home_path().join("late")).unwrap();
    let rows = seed_orphan_cleanup(&h, &["remove", "returning", "late", "rebound"]);
    h.run_cli_ok(&["serve", "--core-only"]);
    let sdk = local_unix_client(app_dir_in(h.home_path()).join("daemon/api.sock")).unwrap();
    let (info, _) = sdk.runtime_info_with_cursor().await.unwrap();
    let plan = sdk
        .plan_orphan_sessions(
            &OrphanSessionPlanBody {
                profile: Some("default".into()),
                prepare_apply: true,
                offset: 0,
            },
            &info.epoch,
        )
        .await
        .unwrap()
        .outcome;
    assert_eq!(plan.sessions.len(), 3);

    let abandoned = sdk
        .plan_orphan_sessions(
            &OrphanSessionPlanBody {
                profile: Some("default".into()),
                prepare_apply: true,
                offset: 0,
            },
            &info.epoch,
        )
        .await
        .unwrap()
        .outcome
        .plan_id
        .unwrap();
    let mut discard = OrphanSessionApplyBody {
        plan_id: abandoned,
        discard: true,
    };
    assert!(sdk
        .apply_orphan_session_plan(&discard, &info.epoch)
        .await
        .unwrap()
        .outcome
        .removed
        .is_empty());
    discard.discard = false;
    assert!(matches!(
        sdk.apply_orphan_session_plan(&discard, &info.epoch).await,
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::StaleTarget),
            ..
        })
    ));

    let body = OrphanSessionApplyBody {
        plan_id: plan.plan_id.unwrap(),
        discard: false,
    };
    assert!(matches!(
        sdk.apply_orphan_session_plan(&body, "wrong-epoch").await,
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::RuntimeEpochMismatch),
            ..
        })
    ));
    std::fs::create_dir(h.home_path().join("returning")).unwrap();
    std::fs::remove_dir(h.home_path().join("late")).unwrap();
    let mut current: Vec<agent_of_empires::session::Instance> =
        serde_json::from_slice(&std::fs::read(&rows).unwrap()).unwrap();
    current
        .iter_mut()
        .find(|row| row.title == "rebound")
        .unwrap()
        .project_path = h
        .home_path()
        .join("other-missing-path")
        .to_str()
        .unwrap()
        .into();
    let replacement = rows.with_extension("tmp");
    std::fs::write(&replacement, serde_json::to_vec(&current).unwrap()).unwrap();
    std::fs::rename(replacement, &rows).unwrap();

    let result = sdk
        .apply_orphan_session_plan(&body, &info.epoch)
        .await
        .unwrap()
        .outcome;
    assert_eq!(result.removed.len(), 1);
    assert_eq!(result.kept.len(), 2);
    assert!(matches!(
        sdk.apply_orphan_session_plan(&body, &info.epoch).await,
        Err(DaemonClientError::Status {
            code: Some(ApiErrorCode::StaleTarget),
            ..
        })
    ));
    let rows: Vec<agent_of_empires::session::Instance> =
        serde_json::from_slice(&std::fs::read(rows).unwrap()).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.title.as_str())
            .collect::<Vec<_>>(),
        ["returning", "late", "rebound"]
    );
}

#[cfg(unix)]
#[test]
#[parallel]
fn orphan_cleanup_progresses_in_confirmed_batches() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("orphan-cleanup-batches");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    let names: Vec<_> = (0..513).map(|index| format!("orphan-{index:03}")).collect();
    let mut names: Vec<_> = names.iter().map(String::as_str).collect();
    std::fs::write(h.home_path().join("blocked"), b"not a directory").unwrap();
    names.push("blocked/checkout");
    seed_orphan_cleanup(&h, &names);
    h.run_cli_ok(&["serve", "--core-only"]);

    let preview = h.run_cli_ok(&["worktree", "cleanup", "--sessions-only"]);
    assert!(preview.contains("Showing 512 of 513 orphaned Sessions"));
    assert!(preview.contains("blocked/checkout"));
    assert!(!preview.contains("orphan-512"));
    let later = h.run_cli_ok(&["worktree", "cleanup", "--sessions-only", "--offset", "512"]);
    assert!(later.contains("orphan-512"));
    assert!(!later.contains("orphan-000"));
    let result = h.run_cli_with_stdin(
        &["worktree", "cleanup", "--sessions-only", "--force"],
        "yes\n",
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );

    let remaining = h.run_cli_ok(&["worktree", "cleanup", "--sessions-only"]);
    assert!(remaining.contains("orphan-512"));
    assert!(!remaining.contains("orphan-000"));
}

/// Resolve the daemon's PID file inside the harness's isolated home.
/// Mirrors `crate::session::get_app_dir`'s platform split.
fn daemon_pid_path(h: &TuiTestHarness) -> PathBuf {
    crate::harness::app_dir_in(h.home_path()).join("serve.pid")
}

/// Resolve the daemon's persisted launch-state file inside the harness's
/// isolated home.
fn daemon_launch_path(h: &TuiTestHarness) -> PathBuf {
    crate::harness::app_dir_in(h.home_path()).join("serve.launch")
}

fn daemon_pid(h: &TuiTestHarness) -> Option<u32> {
    std::fs::read_to_string(daemon_pid_path(h))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Primary URL published by the running daemon, token included.
fn primary_serve_url(h: &TuiTestHarness) -> Option<String> {
    let raw = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url")).ok()?;
    raw.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

fn serve_url_parts(url: &str) -> Result<(u16, String), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let port = parsed
        .port()
        .ok_or_else(|| format!("serve.url has no explicit port: {url}"))?;
    let token = parsed
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| format!("serve.url has no token: {url}"))?;
    Ok((port, token))
}

fn loopback_serve_endpoint(h: &TuiTestHarness) -> Result<(u16, String), String> {
    let raw = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url"))
        .map_err(|error| error.to_string())?;
    let url = raw
        .lines()
        .map(|line| line.split_once('\t').map_or(line, |(_, url)| url).trim())
        .find(|url| url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:"))
        .ok_or("successor loopback URL not published")?;
    serve_url_parts(url)
}

/// Ask the running daemon whether it still requires the passphrase gate.
fn login_status_required(port: u16, token: &str) -> Result<bool, String> {
    let url = format!("http://127.0.0.1:{port}/api/login/status?token={token}");
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| error.to_string())?
            .get(&url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let body: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
        if !status.is_success() {
            return Err(format!("GET {url} returned {status}: {body}"));
        }
        body["required"]
            .as_bool()
            .ok_or_else(|| format!("login status has no `required` flag: {body}"))
    })
}

/// Requires token mode with a passphrase; neither gate may bypass the other.
pub(super) fn assert_original_passphrase_login(h: &TuiTestHarness, passphrase: &str) {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let (port, token) = loopback_serve_endpoint(h).expect("successor endpoint");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}/api/login");
        let body = serde_json::json!({
            "passphrase": passphrase,
            "device_binding_secret": URL_SAFE_NO_PAD.encode([0x5Au8; 32]),
        });
        for (bearer, expected) in [
            (None, reqwest::StatusCode::UNAUTHORIZED),
            (Some(token.as_str()), reqwest::StatusCode::OK),
        ] {
            let mut request = client.post(&url).json(&body);
            if let Some(token) = bearer {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.expect("successor login response");
            assert_eq!(response.status(), expected);
        }
    });
}

fn wait_for_published_dashboard(h: &TuiTestHarness) -> (u16, String) {
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let url = primary_serve_url(h).ok_or("serve.url missing")?;
        let (port, token) = serve_url_parts(&url)?;
        if !wait_for_port(port, Duration::from_secs(1)) {
            return Err(format!("daemon port {port} is not bound"));
        }
        Ok((port, token))
    })
}

fn wait_for_local_dashboard(h: &TuiTestHarness) -> (u16, String) {
    let parts = wait_for_published_dashboard(h);
    // The dialog ignores R while it is still Starting; wait for the Active footer.
    h.wait_for("R: restart");
    parts
}

fn restart_local_from_tui(h: &TuiTestHarness) -> u32 {
    let before = daemon_pid(h).expect("serve.pid missing before restart");
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let pid = daemon_pid(h).ok_or("serve.pid missing after restart")?;
        if pid == before {
            return Err(format!("successor still reports predecessor PID {before}"));
        }
        if !pid_alive(pid as i32) {
            return Err(format!("successor PID {pid} is not alive"));
        }
        Ok(pid)
    })
}

/// Wait for the published daemon to answer and return its passphrase requirement.
fn wait_for_login_status(h: &TuiTestHarness) -> bool {
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let url = primary_serve_url(h).ok_or("serve.url missing")?;
        let (port, token) = serve_url_parts(&url)?;
        login_status_required(port, &token)
    })
}

/// Re-execute Local flows with no interface connected to the host network.
pub(super) fn isolated_local_network() -> bool {
    #[cfg(target_os = "linux")]
    {
        const MARKER: &str = "AOE_LOCAL_NETWORK_TEST";
        const ACK: &str = "AOE_LOCAL_NETWORK_ACK";
        let thread = std::thread::current();
        let test = thread.name().expect("named test thread");
        if std::env::var(MARKER).as_deref() == Ok(test) {
            std::fs::write(std::env::var_os(ACK).expect("child acknowledgment"), test)
                .expect("acknowledge confined test");
            return true;
        }
        let binary = std::path::Path::new(env!("CARGO_BIN_EXE_aoe"))
            .canonicalize()
            .unwrap();
        let binary_dir = binary.parent().unwrap();
        let directory = tempfile::tempdir_in(binary_dir).unwrap();
        let acknowledgment = directory.path().join("entered");
        let manifest = env!("CARGO_MANIFEST_DIR");
        let executable = std::env::current_exe().unwrap();
        let executable_dir = executable.parent().unwrap();
        let output = std::process::Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-net",
                "--uid",
                "0",
                "--gid",
                "0",
                "--cap-add",
                "CAP_NET_ADMIN",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/etc",
                "/etc",
                "--symlink",
                "usr/bin",
                "/bin",
                "--symlink",
                "usr/lib",
                "/lib",
                "--symlink",
                "usr/lib64",
                "/lib64",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--bind",
                manifest,
                manifest,
            ])
            .arg("--bind")
            .arg(binary_dir)
            .arg(binary_dir)
            .arg("--ro-bind")
            .arg(executable_dir)
            .arg(executable_dir)
            .args(["--", "sh", "-ec"])
            .arg(
                "ip link set lo up; \
                 ip link add aoe-fixture type dummy; \
                 ip address add 192.0.2.1/32 dev aoe-fixture; \
                 ip link set aoe-fixture up; \
                 printf ready > \"$AOE_LOCAL_NETWORK_ACK\"; exec \"$@\"",
            )
            .arg("aoe-local-network")
            .arg(&executable)
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(MARKER, test)
            .env(ACK, &acknowledgment)
            .env_remove("AOE_SERVE_PASSPHRASE")
            .env_remove("AOE_CITYHALL_MODE")
            .env_remove("TMUX")
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return local_network_unavailable("bubblewrap is unavailable");
            }
            Err(error) => panic!("launch confined Local flow: {error}"),
        };
        if !acknowledgment.exists() && !output.status.success() {
            return local_network_unavailable(&format!(
                "network namespace setup unavailable: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        assert_eq!(std::fs::read_to_string(acknowledgment).unwrap(), test);
        assert!(
            output.status.success(),
            "confined Local flow failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        local_network_unavailable("Linux network namespaces are required")
    }
}

fn local_network_unavailable(reason: &str) -> bool {
    assert!(
        std::env::var_os("AOE_REQUIRE_LOCAL_NETWORK_TESTS").is_none(),
        "Required Local restart coverage unavailable: {reason}"
    );
    eprintln!("Skipping Local flow: {reason}");
    false
}

#[test]
#[parallel]
fn tui_disconnect_hides_sessions_and_explicit_reconnect_restores_them() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("offline_reconnect");
    h.stop_daemon_on_drop();
    let old_title = "offline-visible-session";
    let new_title = "renamed-while-offline";
    let mut row =
        agent_of_empires::session::Instance::new(old_title, h.project_path().to_str().unwrap());
    let sessions_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    std::fs::write(
        &sessions_path,
        serde_json::to_vec(std::slice::from_ref(&row)).unwrap(),
    )
    .unwrap();
    h.spawn_tui();
    h.wait_for(old_title);

    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(
        stopped.contains("Stopped aoe serve daemon (PID "),
        "{stopped}"
    );
    h.wait_for("[ r Reconnect ]");
    h.assert_screen_not_contains(old_title);

    row.title = new_title.into();
    std::fs::write(&sessions_path, serde_json::to_vec(&[row]).unwrap()).unwrap();

    h.send_keys("n");
    let screen = h.capture_screen();
    assert!(screen.contains("Not responding"), "{screen}");
    assert!(!screen.contains(new_title), "{screen}");

    h.send_keys("r");
    h.wait_for_timeout(new_title, Duration::from_secs(30));
    let screen = h.capture_screen();
    assert!(!screen.contains(old_title), "{screen}");
    assert!(!screen.contains("Not responding"), "{screen}");
}

#[test]
#[parallel]
fn tui_revives_a_dead_agent_only_after_daemon_reconnect() {
    use agent_of_empires::tmux::Session;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("agent_revival");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_CITYHALL_MODE");
    h.set_env("AOE_TEST_PANE_SOURCE", "tui-marker");
    h.append_config(
        r#"environment = ["AOE_TEST_PANE_VALUE=global-marker"]
[tmux]
vt_live = false"#,
    );
    let profile = app_dir_in(h.home_path()).join("profiles/launch-env");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.toml"),
        r#"environment = ["AOE_TEST_PANE_VALUE=$AOE_TEST_PANE_SOURCE"]"#,
    )
    .unwrap();

    let launches = h.home_path().join("agent-launches");
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        format!(
            r#"#!/bin/sh
set -eu
marker=${{AOE_TEST_PANE_VALUE-unset}}
printf '%s\n' "$marker" >> {}
printf 'Launch source: %s\n' "$marker"
while IFS= read -r line && [ -n "$line" ]; do
    printf 'Agent replied: %s\n' "$line"
done
"#,
            shell_words::quote(launches.to_str().unwrap()),
        ),
    )
    .unwrap();
    h.tmux_new_detached("seed-tmux-environment", "exec cat");
    let start_daemon = |h: &TuiTestHarness, marker: &str| {
        let start = h
            .cli_command(&["serve", "--core-only", "--daemon"])
            .env("AOE_TEST_PANE_SOURCE", marker)
            .output()
            .unwrap();
        assert!(start.status.success(), "{start:?}");
        daemon_pid(h).expect("core daemon PID")
    };
    let original = start_daemon(&h, "initial-daemon");
    let title = "Agent revival";
    let project = h.project_path();
    let id = parse_session_id(&h.run_cli_ok(&[
        "-p",
        "launch-env",
        "add",
        project.to_str().unwrap(),
        "-t",
        title,
    ]));
    h.run_cli_ok(&["-p", "launch-env", "session", "start", &id]);
    h.spawn(&["--no-autostart", "-p", "launch-env"]);
    h.wait_for_runtime_ready();
    h.wait_for("Launch source: initial-daemon");

    let target = format!("={}:^", Session::generate_name(&id, title));
    let tmux = |args: &[&str]| {
        let output = h.tmux().args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let pane = tmux(&["display-message", "-p", "-t", &target, "#{pane_id}"]);
    let pane = pane.trim();
    tmux(&["set-option", "-p", "-t", pane, "remain-on-exit", "on"]);
    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(stopped.contains(&format!("Stopped aoe serve daemon (PID {original})")));
    h.wait_for("[ r Reconnect ]");
    h.send_session_keys(pane, "Enter");
    let panes = || tmux(&["list-panes", "-a", "-F", "#{pane_id} #{pane_dead}"]);
    let dead = format!("{pane} 1");
    let offline = wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
        let current = panes();
        if current.lines().any(|line| line == dead) {
            Ok(current)
        } else {
            Err(current)
        }
    });
    h.send_keys("Enter");
    h.assert_screen_contains("[ r Reconnect ]");
    assert_eq!(panes(), offline, "offline input changed the tmux panes");
    assert_eq!(daemon_pid(&h), None, "offline input started a Daemon");

    let read_launches = || std::fs::read_to_string(&launches).unwrap();
    assert_eq!(read_launches(), "initial-daemon\n");
    let replacement = start_daemon(&h, "revival-daemon");
    h.send_keys("r");
    h.wait_for_runtime_ready();
    h.wait_for(title);
    assert_eq!(panes(), offline, "reconnect changed the tmux panes");
    assert_eq!(read_launches(), "initial-daemon\n");

    h.send_keys("Enter");
    h.wait_for("● LIVE");
    h.wait_for("Launch source: revival-daemon");
    h.type_text("revival-probe");
    h.send_keys("Enter");
    h.wait_for("Agent replied: revival-probe");
    assert_eq!(
        tmux(&["display-message", "-p", "-t", &target, "#{pane_dead}"]).trim(),
        "0"
    );
    assert_eq!(read_launches(), "initial-daemon\nrevival-daemon\n");
    assert_eq!(daemon_pid(&h), Some(replacement));
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_creation_hooks_preserve_borrowed_scratch_resources() {
    use agent_of_empires::daemon::{
        ApiErrorCode, CreateSessionBody, CreationTrustRequest, DaemonClientError, PromptOrigin,
        RUNTIME_EPOCH_HEADER,
    };
    require_tmux!();
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        agent_of_empires::test_require::skip_or_fail("curl unavailable");
        return;
    }
    let real_git = which::which("git").expect("git is available");
    // Host git never runs repo hooks, so a `git` shim stands in for the
    // checkout: it runs `probe` around `git worktree add`.
    let add_shim = |probe: &std::path::Path, after: bool| {
        let run = format!("[ \"$is_add\" = 7 ] && sh {probe:?}");
        let body = if after {
            format!("{real_git:?} \"$@\"; rc=$?; {run}; exit $rc")
        } else {
            format!("{run}; exec {real_git:?} \"$@\"")
        };
        format!(
            "#!/bin/sh\n( while [ \"$1\" = -c ]; do shift 2; done; [ \"$1\" = worktree ] && [ \"$2\" = add ] && exit 7 ); is_add=$?\n{body}\n"
        )
    };
    for stage in [
        "on_create",
        "post_checkout",
        "checkout_failure",
        "invalid_target",
        "trust_before_git",
        "cancel_on_launch",
    ] {
        let mut h = TuiTestHarness::new_in_tmp("native_creation_resources");
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        h.stop_daemon_on_drop();
        let bin = h.install_path_command("creation-agent");
        let agent = bin.join("creation-agent");
        std::fs::write(&agent, "#!/bin/sh\nexec sleep 120\n").unwrap();
        let app = crate::harness::app_dir_in(h.home_path());
        let config_path = app.join("config.toml");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str(&format!(
            "\n[session.custom_agents]\ncreation-agent = {}\n",
            serde_json::to_string(agent.to_str().unwrap()).unwrap()
        ));
        std::fs::write(&config_path, &config).unwrap();
        let failed_checkout = h.home_path().join("failed-checkout-path");
        if stage == "checkout_failure" {
            let git = h.install_path_command("git").join("git");
            std::fs::write(&git, format!(
            "#!/bin/sh\n( while [ \"$1\" = -c ]; do shift 2; done; if [ \"$1\" = worktree ] && [ \"$2\" = add ]; then mkdir -p \"$3\"; printf preserved > \"$3/foreign-file\"; printf '%s' \"$3\" > {failed_checkout:?}; echo checkout-refused >&2; exit 1; fi ) || exit 1\nexec {real_git:?} \"$@\"\n"
        )).unwrap();
        }
        if matches!(stage, "post_checkout" | "trust_before_git") {
            let probe = h.home_path().join(if stage == "post_checkout" {
                "purge-owner.sh"
            } else {
                "trust-probe.sh"
            });
            let git = h.install_path_command("git").join("git");
            std::fs::write(&git, add_shim(&probe, stage == "post_checkout")).unwrap();
        }
        let daemon = h.run_cli(&["serve", "--core-only"]);
        assert!(
            daemon.status.success(),
            "{}",
            String::from_utf8_lossy(&daemon.stderr)
        );
        let socket = app.join("daemon/api.sock");
        let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
        let epoch = sdk.runtime_info().await.unwrap().epoch;
        let owner_body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title":"scratch owner", "path":"", "tool":"creation-agent", "scratch":true,
            "profile":"default",
        }))
        .unwrap();
        let owner = sdk
            .create_session(&owner_body, &epoch, PromptOrigin::Unknown)
            .await
            .unwrap()
            .outcome;
        let marker = PathBuf::from(&owner.project_path).join("borrowed-resource");
        std::fs::write(&marker, "must survive the owner purge").unwrap();
        if stage != "on_create" {
            let repo = git2::Repository::init(&owner.project_path).unwrap();
            let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
                .unwrap();
        }
        if stage == "invalid_target" {
            let blocked = h.home_path().join("not-a-directory");
            std::fs::write(&blocked, "preserve the obstruction").unwrap();
            config.push_str(&format!(
                "\n[worktree]\npath_template = {}\n",
                serde_json::to_string(blocked.join("checkout").to_str().unwrap()).unwrap()
            ));
            std::fs::write(&config_path, &config).unwrap();
        }
        let entered = h.home_path().join("launch-entered");
        let release = h.home_path().join("launch-release");
        if stage == "cancel_on_launch" {
            let command = format!("touch {entered:?}; i=0; while [ ! -f {release:?} ] && [ \"$i\" -lt 200 ]; do i=$((i+1)); sleep 0.05; done; test -f {release:?}");
            config.push_str(&format!(
                "\n[hooks]\non_launch = [{}]\n",
                serde_json::to_string(&command).unwrap()
            ));
            std::fs::write(&config_path, &config).unwrap();
        }
        let hook = h.home_path().join("purge-owner.sh");
        std::fs::write(&hook, format!(r#"#!/bin/sh
set -eu
curl --max-time 5 -fsS --unix-socket "{socket}" -H '{header}: {epoch}' -H 'Content-Type: application/json' -X DELETE --data '{{}}' http://localhost/api/sessions/{id} > /dev/null
"#, socket = socket.display(), header = RUNTIME_EPOCH_HEADER, id = owner.id)).unwrap();
        if stage == "on_create" {
            config.push_str(&format!(
                "\n[hooks]\non_create = [{}]\n",
                serde_json::to_string(&format!("sh {hook:?}")).unwrap()
            ));
            std::fs::write(&config_path, config).unwrap();
        }
        let trust_seen = h.home_path().join("trust-seen");
        if stage == "trust_before_git" {
            let source = PathBuf::from(&owner.project_path);
            let repo_config = source.join(".agent-of-empires/config.toml");
            std::fs::create_dir_all(repo_config.parent().unwrap()).unwrap();
            std::fs::write(repo_config, "[hooks]\non_create = [\"true\"]\n").unwrap();
            let hooks = agent_of_empires::session::HooksConfig {
                on_create: vec!["true".into()],
                ..Default::default()
            };
            let hash = agent_of_empires::session::config::repo_config::compute_hooks_hash(&hooks);
            let trust = app.join("trusted_repos.toml");
            std::fs::write(h.home_path().join("trust-probe.sh"), format!(r#"#!/bin/sh
if grep -Fq 'hooks_hash = "{hash}"' {trust:?}; then printf approved > {trust_seen:?}; else printf missing > {trust_seen:?}; fi
"#)).unwrap();
        }
        let mut borrower_body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title":"scratch borrower", "path":owner.project_path, "tool":"creation-agent",
            "profile":"default",
            "worktree_enabled": stage != "on_create",
            "worktree_branch": (stage != "on_create").then_some("borrower"),
            "create_new_branch": stage != "on_create",
            "trust_hooks": (stage == "trust_before_git").then_some(true),
        }))
        .unwrap();
        if stage == "trust_before_git" {
            let source = PathBuf::from(&owner.project_path);
            let mcp_path = source.join(".mcp.json");
            let mcp = r#"{"mcpServers":{"local":{"command":"fixture-mcp","env":{"API_TOKEN":"secret-before-review"}},"remote":{"type":"http","url":"https://example.invalid/mcp","headers":{"Authorization":"secret-header"}}}}"#;
            std::fs::write(&mcp_path, mcp).unwrap();
            let request = CreationTrustRequest {
                path: owner.project_path.clone(),
                profile: Some("default".into()),
                scratch: false,
                generated_worktree_branch: None,
                create_new_branch: false,
            };
            let review = sdk.review_creation_trust(&request, &epoch).await.unwrap();
            let wire = serde_json::to_string(&review).unwrap();
            assert!(
                wire.contains("API_TOKEN")
                    && wire.contains("Authorization")
                    && wire.contains("fixture-mcp")
            );
            assert!(!wire.contains("secret-before-review") && !wire.contains("secret-header"));
            assert!(!app.join("trusted_repos.toml").exists());
            borrower_body.trust_review = Some(review.fingerprint);
            std::fs::write(
                &mcp_path,
                mcp.replace("secret-before-review", "secret-after-review"),
            )
            .unwrap();
            assert!(
                matches!(sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown).await,
                Err(DaemonClientError::Status { code: Some(ApiErrorCode::CreationTrustChanged), body, .. })
                    if !["secret-before-review", "secret-after-review", "secret-header"]
                        .iter().any(|secret| body.contains(secret)))
            );
            assert!(!app.join("trusted_repos.toml").exists());
            let repo = git2::Repository::open(&source).unwrap();
            assert!(repo
                .find_branch("borrower", git2::BranchType::Local)
                .is_err());
            let rows = sdk.list_sessions(None).await.unwrap().sessions;
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                [owner.id.as_str()]
            );
            borrower_body.trust_review = Some(
                sdk.review_creation_trust(&request, &epoch)
                    .await
                    .unwrap()
                    .fingerprint,
            );
        }
        let creation = if stage == "cancel_on_launch" {
            let cancel = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !entered.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
                let rows = sdk.list_sessions(None).await.unwrap().sessions;
                let pending = rows.iter().find(|row| row.id != owner.id).unwrap();
                sdk.cancel_creation(&pending.id, &epoch).await.unwrap();
                std::fs::write(&release, "continue").unwrap();
            };
            let (result, ()) = tokio::join!(
                sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown),
                cancel
            );
            assert!(
                matches!(&result, Err(DaemonClientError::Status { status, code: Some(ApiErrorCode::CreationCancelled), .. }) if *status == reqwest::StatusCode::CONFLICT),
                "{result:?}"
            );
            result
        } else {
            sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown)
                .await
        };
        if matches!(
            stage,
            "checkout_failure" | "invalid_target" | "cancel_on_launch"
        ) {
            assert!(creation.is_err());
            if stage == "checkout_failure" {
                let checkout = std::fs::read_to_string(&failed_checkout).unwrap();
                assert_eq!(
                    std::fs::read(PathBuf::from(checkout).join("foreign-file")).unwrap(),
                    b"preserved"
                );
            }
            let repo = git2::Repository::open(&owner.project_path).unwrap();
            assert!(repo
                .find_branch("borrower", git2::BranchType::Local)
                .is_err());
            let rows = sdk.list_sessions(None).await.unwrap().sessions;
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                vec![owner.id.as_str()]
            );
            assert_eq!(
                std::fs::read_to_string(marker).unwrap(),
                "must survive the owner purge"
            );
            continue;
        }
        let borrower = creation.unwrap().outcome;
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "must survive the owner purge"
        );
        let rows = sdk.list_sessions(None).await.unwrap().sessions;
        if stage == "trust_before_git" {
            assert_eq!(std::fs::read(&trust_seen).unwrap(), b"approved");
            assert!(rows.iter().any(|row| row.id == owner.id));
        } else {
            assert!(!rows.iter().any(|row| row.id == owner.id));
        }
        assert!(rows.iter().any(|row| row.id == borrower.id));
    }
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_agent_hooks_can_reenter_without_releasing_launch_ownership() {
    use agent_of_empires::{
        daemon::{
            RuntimeSnapshot, StartSessionBody, RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER,
        },
        session::{Instance, Status},
    };
    require_tmux!();
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        agent_of_empires::test_require::skip_or_fail("curl unavailable");
        return;
    }
    for operation in ["ensure", "start"] {
        let mut h = TuiTestHarness::new_in_tmp("native_agent_hooks");
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        h.stop_daemon_on_drop();
        let bin = h.install_path_command("hook-agent");
        let agent = bin.join("hook-agent");
        let launched = h.home_path().join("agent-launched");
        std::fs::write(
            &agent,
            format!("#!/bin/sh\nprintf started >> {launched:?}\nexec sleep 120\n"),
        )
        .unwrap();
        let hook = h.home_path().join("reenter.sh");
        let completed = h.home_path().join("hook-completed");
        let app = crate::harness::app_dir_in(h.home_path());
        let config_path = app.join("config.toml");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str(&format!(
            "\n[session.custom_agents]\nhook-agent = {}\n[hooks]\non_launch = [{}]\n",
            serde_json::to_string(&agent.to_str().unwrap()).unwrap(),
            serde_json::to_string(&format!("sh {hook:?}")).unwrap(),
        ));
        std::fs::write(config_path, config).unwrap();
        let mut row = Instance::new("hook launch", h.project_path().to_str().unwrap());
        row.tool = "hook-agent".into();
        row.command = agent.to_string_lossy().into_owned();
        row.status = Status::Stopped;
        let id = row.id.clone();
        std::fs::write(
            app.join("profiles/default/sessions.json"),
            serde_json::to_vec(&[row]).unwrap(),
        )
        .unwrap();
        let daemon = h.run_cli(&["serve", "--core-only"]);
        assert!(
            daemon.status.success(),
            "{}",
            String::from_utf8_lossy(&daemon.stderr)
        );
        let socket = app.join("daemon/api.sock");
        let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
        let epoch = sdk.runtime_info().await.unwrap().epoch;
        let http = reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let terminal: serde_json::Value = http
            .post(format!("http://localhost/api/sessions/{id}/terminal"))
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let terminal_name = terminal["tmux_session"].as_str().unwrap();
        assert!(terminal.get("agent_pane_id").is_none());
        assert!(terminal.get("agent_pane_identity").is_none());
        std::fs::write(&hook, format!(r#"#!/bin/sh
set -eu
if [ -f "{completed}" ]; then exit 0; fi
curl --max-time 3 -fsS --unix-socket "{socket}" -H '{header}: {epoch}' -H 'Content-Type: application/json' --data '{{"name":"hook-created"}}' http://localhost/api/profiles > /dev/null
test "$(curl --max-time 3 -sS -o /dev/null -w '%{{http_code}}' --unix-socket "{socket}" -H '{header}: {epoch}' -X POST http://localhost/api/sessions/{id}/stop)" = 409
tmux -S "$AOE_TMUX_SOCKET" kill-session -t "={terminal_name}"
printf done > "{completed}"
"#, completed = completed.display(), socket = socket.display(), header = RUNTIME_EPOCH_HEADER)).unwrap();
        let response = http
            .post(format!("http://localhost/api/sessions/{id}/{operation}"))
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({"size": {"cols": 137, "rows": 41}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let receipt_epoch = response
            .headers()
            .get(RUNTIME_EPOCH_HEADER)
            .expect("missing publication epoch")
            .to_str()
            .unwrap()
            .to_owned();
        let receipt_revision: u64 = response
            .headers()
            .get(RUNTIME_REVISION_HEADER)
            .expect("missing publication revision")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let started_response: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&completed).expect("hook could not reenter the daemon"),
            "done"
        );
        if operation == "start" {
            assert_eq!(
                started_response["auxiliary"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["target"]["kind"] == "host" && item["target"]["index"] == 0)
                    .and_then(|item| item["state"].as_str()),
                Some("absent"),
                "start republished a pre-hook observation"
            );
        } else {
            assert_eq!(started_response["status"], "restarted");
            assert!(started_response.get("agent_pane_id").is_none());
            assert!(started_response.get("agent_pane_identity").is_none());
        }
        let snapshot: RuntimeSnapshot = http
            .get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot.cursor.epoch, receipt_epoch);
        assert!(snapshot.cursor.revision >= receipt_revision);
        let started = snapshot
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(started.lifecycle_reservation.is_none());
        assert_eq!(
            started.agent_pane.state,
            agent_of_empires::session::PanePresence::Alive
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !launched.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "owner did not launch after its hook"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let ready = sdk
            .ensure_agent(&id, &StartSessionBody::default(), &epoch)
            .await
            .unwrap();
        assert_eq!(
            started.agent_pane.tmux_session.as_deref(),
            Some(ready.outcome.tmux_session.as_str())
        );
        let grid = std::process::Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args([
                "display-message",
                "-p",
                "-t",
                &format!("={}:^.0", ready.outcome.tmux_session),
                "#{pane_width}x#{pane_height} #{pane_id} #{pane_pid} #{pane_current_command}",
            ])
            .output()
            .unwrap();
        assert!(
            grid.status.success(),
            "{}",
            String::from_utf8_lossy(&grid.stderr)
        );
        let grid = std::str::from_utf8(&grid.stdout).unwrap().trim();
        let (size, pane) = grid.split_once(' ').unwrap();
        let (pane_id, process) = pane.split_once(' ').unwrap();
        let (pane_pid, command) = process.split_once(' ').unwrap();
        assert_eq!(size, "137x41");
        assert!(ready.outcome.agent_process_confirmed);
        assert_eq!(ready.outcome.agent_pane_id.as_deref(), Some(pane_id));
        let identity = ready
            .outcome
            .agent_pane_identity
            .as_ref()
            .expect("warm ensure omitted the live agent identity");
        assert_eq!(identity.pane_id, pane_id);
        assert_eq!(identity.pane_pid, pane_pid.parse::<u32>().unwrap());
        assert!(identity.foreground_pid > 0);
        assert_eq!(identity.foreground_command, command);
        assert_eq!(ready.cursor.epoch, epoch);
        assert_eq!(
            std::fs::read_to_string(&launched).unwrap(),
            "started",
            "warm ensure relaunched the agent"
        );
        if operation == "ensure" {
            let first = agent_of_empires::tmux::Session::generate_name(&id, "first");
            let second = agent_of_empires::tmux::Session::generate_name(&id, "second");
            let tmux = |args: &[&str]| {
                let output = std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(h.home_path().join("tmux.sock"))
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            tmux(&[
                "rename-session",
                "-t",
                &format!("={}:", ready.outcome.tmux_session),
                &first,
            ]);
            tmux(&["new-session", "-d", "-s", &second, "sleep 120"]);
            let inventory = || {
                let output = std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(h.home_path().join("tmux.sock"))
                    .args([
                        "list-panes",
                        "-a",
                        "-F",
                        "#{session_id}|#{session_name}|#{pane_id}|#{pane_pid}|#{pid}",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let mut rows = String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                rows.sort();
                rows
            };
            let before = inventory();
            assert_eq!(
                before.len(),
                2,
                "fixture must contain both physical candidates"
            );
            let ambiguous = sdk
                .ensure_agent(&id, &StartSessionBody::default(), &epoch)
                .await;
            assert_eq!(
                inventory(),
                before,
                "ambiguous admission changed physical sessions; SDK result: {ambiguous:?}"
            );
            assert!(
                ambiguous.is_err(),
                "ambiguous existing agents admitted another launch: {ambiguous:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&launched).unwrap(),
                "started",
                "ambiguous observation relaunched the agent"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let observed: RuntimeSnapshot = http
                    .get("http://localhost/api/runtime/snapshot")
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let agent = &observed
                    .contents
                    .sessions
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .agent_pane;
                if agent.state == agent_of_empires::session::PanePresence::Unknown {
                    assert!(
                        agent.tmux_session.is_none(),
                        "unknown identity retained a transport target"
                    );
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "ambiguous Agent remained attachable: {agent:?}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tmux(&["kill-session", "-t", &format!("={second}:")]);
            tmux(&[
                "rename-session",
                "-t",
                &format!("={first}:"),
                &ready.outcome.tmux_session,
            ]);
            assert!(h.run_cli(&["serve", "--stop"]).status.success());
            let readonly = h.run_cli(&["serve", "--core-only", "--read-only"]);
            assert!(
                readonly.status.success(),
                "{}",
                String::from_utf8_lossy(&readonly.stderr)
            );
            let readonly_epoch = sdk.runtime_info().await.unwrap().epoch;
            let viewing = sdk
                .ensure_agent(&id, &StartSessionBody::default(), &readonly_epoch)
                .await
                .unwrap();
            let killed = std::process::Command::new("tmux")
                .arg("-S")
                .arg(h.home_path().join("tmux.sock"))
                .args([
                    "kill-session",
                    "-t",
                    &format!("={}:", viewing.outcome.tmux_session),
                ])
                .output()
                .unwrap();
            assert!(
                killed.status.success(),
                "{}",
                String::from_utf8_lossy(&killed.stderr)
            );
            assert!(matches!(
                sdk.ensure_agent(&id, &StartSessionBody::default(), &readonly_epoch)
                    .await,
                Err(agent_of_empires::daemon::DaemonClientError::Status {
                    code: Some(agent_of_empires::daemon::ApiErrorCode::ReadOnly),
                    ..
                })
            ));
            assert_eq!(
                std::fs::read_to_string(&launched).unwrap(),
                "started",
                "read-only ensure revived the agent"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn daemon_trash_restore_purge_preserves_collisions_and_allows_retry() {
    use agent_of_empires::{
        daemon::RuntimeSnapshot,
        session::{Instance, Status, WorktreeInfo},
    };

    let mut h = TuiTestHarness::new_in_tmp("native_restore_collision");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let repo = h.project_path();
    let worktree = h.home_path().join("worktree");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=E2E",
                "-c",
                "user.email=e2e@example.invalid",
            ])
            .args(args)
            .env("HOME", h.home_path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--initial-branch=main"]);
    std::fs::write(repo.join("payload.txt"), "restore payload\n").unwrap();
    git(&["add", "payload.txt"]);
    git(&["commit", "-m", "fixture"]);
    git(&[
        "worktree",
        "add",
        "-b",
        "feature/restore",
        worktree.to_str().unwrap(),
    ]);
    let mut row = Instance::new("restore collision", worktree.to_str().unwrap());
    row.status = Status::Stopped;
    row.worktree_info = Some(WorktreeInfo {
        branch: "feature/restore".into(),
        main_repo_path: repo.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: agent_of_empires::time::Timestamp::now(),
        base_branch: None,
    });
    let id = row.id.clone();
    let app = crate::harness::app_dir_in(h.home_path());
    std::fs::write(
        app.join("profiles/default/sessions.json"),
        serde_json::to_vec(&[row]).unwrap(),
    )
    .unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let client = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let base = format!("http://localhost/api/sessions/{id}");
    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let initial: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let epoch = initial.cursor.epoch;
    let moved = sdk
        .trash_session(
            &id,
            &agent_of_empires::daemon::TrashSessionBody::default(),
            &epoch,
        )
        .await
        .unwrap();
    assert!(matches!(
        moved.outcome.relocation,
        agent_of_empires::daemon::TrashRelocationOutcome::Relocated { warning: None }
    ));
    let moved: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let moved_row = moved
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    let first_trash_lifecycle_id = moved_row
        .trash_lifecycle_id
        .as_ref()
        .expect("trash snapshot must expose its durable identity");
    let holding = PathBuf::from(&moved_row.project_path);
    assert!(!worktree.exists());
    assert_eq!(
        std::fs::read_to_string(holding.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    std::fs::create_dir(&worktree).unwrap();
    let sentinel = worktree.join("unrelated.txt");
    std::fs::write(&sentinel, "keep me").unwrap();
    let rejected = client.post(format!("{base}/restore")).send().await.unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::CONFLICT);
    assert!(!rejected
        .headers()
        .contains_key(agent_of_empires::daemon::RUNTIME_REVISION_HEADER));
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep me");
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_some());
    assert_eq!(std::path::Path::new(&row.project_path), holding);
    std::fs::remove_file(sentinel).unwrap();
    std::fs::remove_dir(&worktree).unwrap();
    let restored = client.post(format!("{base}/restore")).send().await.unwrap();
    assert_eq!(
        restored.status(),
        reqwest::StatusCode::OK,
        "{}",
        restored.text().await.unwrap()
    );
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_none());
    assert!(row.trash_lifecycle_id.is_none());
    assert_eq!(row.status, Status::Stopped.wire_str());
    assert_eq!(std::path::Path::new(&row.project_path), worktree);
    assert!(!holding.exists());
    assert_eq!(
        std::fs::read_to_string(worktree.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    std::fs::create_dir(&holding).unwrap();
    let sentinel = holding.join("unrelated.txt");
    std::fs::write(&sentinel, "keep holding").unwrap();
    let response = client.post(format!("{base}/trash")).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let outcome: serde_json::Value = response.json().await.unwrap();
    assert_eq!(outcome["outcome"]["relocation"]["status"], "failed");
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep holding");
    assert_eq!(
        std::fs::read_to_string(worktree.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_some());
    assert!(row.trash_lifecycle_id.is_some());
    assert_ne!(
        row.trash_lifecycle_id.as_ref(),
        Some(first_trash_lifecycle_id)
    );
    assert_eq!(std::path::Path::new(&row.project_path), worktree);
    use agent_of_empires::daemon::{
        ApiErrorCode, DaemonClientError, DeleteSessionBody, PurgeOutcome, RuntimeFrame,
    };
    use futures_util::StreamExt;
    let stream = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let (mut updates, _) = tokio_tungstenite::client_async("ws://localhost/api/runtime/ws", stream)
        .await
        .unwrap();
    let dirty = worktree.join("dirty.txt");
    std::fs::write(&dirty, "preserve until forced").unwrap();
    let refused = sdk
        .purge_session(
            &id,
            &DeleteSessionBody {
                delete_worktree: true,
                expected_trash: true,
                expected_trashed_at: Some(
                    agent_of_empires::time::Timestamp::parse_rfc3339(
                        row.trashed_at.as_ref().unwrap(),
                    )
                    .unwrap(),
                ),
                expected_generation: Some(row.lifecycle_generation),
                expected_trash_lifecycle_id: row.trash_lifecycle_id.clone(),
                ..Default::default()
            },
            &epoch,
        )
        .await
        .expect_err("dirty worktree purge must fail");
    let DaemonClientError::Committed {
        cursor: failed_cursor,
        code,
        message: None,
    } = refused
    else {
        panic!("dirty purge must preserve its committed failure receipt: {refused}");
    };
    assert_eq!(code, ApiErrorCode::PurgeFailed);
    assert_eq!(failed_cursor.epoch, epoch);
    assert!(failed_cursor.revision > snapshot.cursor.revision);
    assert_eq!(
        std::fs::read_to_string(&dirty).unwrap(),
        "preserve until forced"
    );
    let retained: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(retained.cursor.epoch, failed_cursor.epoch);
    assert!(retained.cursor.revision >= failed_cursor.revision);
    let retained = retained
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(retained.status, Status::Error.wire_str());
    assert!(retained.lifecycle_reservation.is_none());
    assert_eq!(retained.failed_purge_forced, Some(false));
    assert_eq!(retained.trash_lifecycle_id, row.trash_lifecycle_id);
    let receipt = sdk
        .purge_session(
            &id,
            &DeleteSessionBody {
                delete_worktree: true,
                delete_branch: true,
                force_failed: true,
                expected_trash: true,
                expected_trashed_at: Some(
                    agent_of_empires::time::Timestamp::parse_rfc3339(
                        retained.trashed_at.as_ref().unwrap(),
                    )
                    .unwrap(),
                ),
                expected_generation: Some(retained.lifecycle_generation),
                expected_trash_lifecycle_id: retained.trash_lifecycle_id.clone(),
                ..Default::default()
            },
            &epoch,
        )
        .await
        .unwrap();
    assert!(
        matches!(receipt.outcome, PurgeOutcome::Deleted { ref cleanup_errors, .. } if cleanup_errors.is_empty())
    );
    let reflected = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = updates.next().await.unwrap().unwrap();
            let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                continue;
            };
            if let RuntimeFrame::Snapshot(snapshot) =
                serde_json::from_str::<RuntimeFrame>(&text).unwrap()
            {
                if snapshot.cursor.revision >= receipt.cursor.revision {
                    break snapshot;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reflected.cursor.epoch, receipt.cursor.epoch);
    assert!(!reflected.contents.sessions.iter().any(|row| row.id == id));
    assert!(!worktree.exists());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep holding");
    assert_eq!(
        std::fs::read_to_string(repo.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    let branch = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["show-ref", "--verify", "refs/heads/feature/restore"])
        .output()
        .unwrap();
    assert!(!branch.status.success());
    updates.close(None).await.unwrap();
}

/// Core-only runtime leaves Web idle; promotion requires explicit TUI reconnect.
#[test]
#[parallel]
fn tui_footer_web_entry_tracks_core_to_web_promotion() {
    require_tmux!();
    let what = if cfg!(feature = "web") { "Web" } else { "API" };
    let mut h = TuiTestHarness::new("serve_footer_entry");
    h.stop_daemon_on_drop();
    h.spawn_tui();
    h.wait_for(" aoe ");
    h.wait_for(&format!("R {what}"));
    assert!(!h.capture_screen().contains(&format!("R \u{25CF} {what}")));

    h.start_daemon();
    h.wait_for("Not responding");
    h.send_keys("r");
    h.wait_for_absent("Not responding", Duration::from_secs(10));
    h.wait_for(&format!("R \u{25CF} {what}"));
}

/// A served dashboard puts a `web ↗` link on the sidebar header; a click opens the URL
/// `aoe serve` wrote, token and all, though the screen never shows the token. A build
/// without the dashboard bundle serves only the API and shows no link.
#[test]
#[parallel]
fn tui_header_web_link_opens_the_served_dashboard() {
    require_tmux!();
    let mut h = TuiTestHarness::new("serve_header_web_link");
    h.stop_daemon_on_drop();
    let opened = h.home_path().join("opened-urls.txt");
    h.set_env("AOE_OPEN_URL_TO", opened.as_os_str());
    h.start_daemon_with(&["--behind-proxy", "--allowed-host", "127.0.0.1", "--no-open"]);
    let url = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url"))
        .expect("serve.url")
        .lines()
        .next()
        .expect("primary URL")
        .to_owned();
    let token = url.split_once("token=").map(|(_, t)| t.to_owned());
    h.spawn_tui_sized(200, 30);
    if !cfg!(feature = "web") {
        // The probe result that lights the R entry is the one that would carry the URL.
        h.wait_for("R \u{25CF} API");
        let screen = h.capture_screen();
        assert!(!screen.contains("web \u{2197}"), "{screen}");
        return;
    }
    h.wait_for("web \u{2197}");
    let screen = h.capture_screen();
    if let Some(token) = &token {
        assert!(
            !screen.contains(token.as_str()),
            "token on screen:\n{screen}"
        );
    }
    let (row, line) = screen
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("web \u{2197}"))
        .map(|(i, l)| (i as u16 + 1, l.to_string()))
        .expect("link row");
    let col = line[..line.find("web \u{2197}").unwrap()].chars().count() as u16 + 2;
    h.send_mouse_click(0, col, row);
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let got = std::fs::read_to_string(&opened).unwrap_or_default();
        (got.trim() == url).then_some(()).ok_or(got)
    });
    h.wait_for("opened the web dashboard");
}

/// `aoe serve` must spawn a child that actually binds the port and
/// stays alive. Regression guard for the self-detection bug where the parent
/// pre-wrote the child's PID into `serve.pid`, then the child re-entered
/// `run()`, found its own PID via `daemon_pid()`, and bailed with
/// "A serve daemon is already running"; about itself.
#[test]
#[parallel]
fn cli_serve_daemon_starts_and_stops_cleanly() {
    let h = TuiTestHarness::new("serve_daemon_lifecycle");
    // Plain `aoe serve` backgrounds; the deprecated `--daemon` does the same and says so.
    let mut plain_port = 0;
    for deprecated in [false, true] {
        let port = pick_free_port();
        if !deprecated {
            plain_port = port;
        }
        let port_s = port.to_string();

        let mut argv = vec![
            "serve",
            "--port",
            &port_s,
            "--no-auth",
            "--behind-proxy",
            "--allowed-host",
            "127.0.0.1",
        ];
        if deprecated {
            argv.push("--daemon");
        }
        let start = h.run_cli(&argv);
        let stdout = String::from_utf8_lossy(&start.stdout);
        let stderr = String::from_utf8_lossy(&start.stderr);
        assert!(
            start.status.success(),
            "aoe serve failed.\nstdout: {stdout}\nstderr: {stderr}",
        );
        assert!(
            stdout.contains("aoe is running in the background"),
            "{stdout}"
        );
        assert!(stdout.contains(&format!(":{port}/")), "{stdout}");
        assert_eq!(
            stderr.contains("--daemon is now the default"),
            deprecated,
            "{stderr}"
        );
        // Only plain `aoe serve` opens its loopback URL, once; the deprecated
        // `--daemon` iteration runs second and must add nothing.
        let opens =
            std::fs::read_to_string(h.home_path().join("browser-opens.txt")).unwrap_or_default();
        let opened: Vec<&str> = opens.lines().collect();
        if cfg!(feature = "web") {
            assert_eq!(opened.len(), 1, "{opens}");
            assert!(opened[0].contains(&format!(":{plain_port}/")), "{opens}");
        } else {
            assert!(opened.is_empty(), "{opens}");
        }

        let pid_path = daemon_pid_path(&h);
        assert!(
            wait_for_port(port, Duration::from_secs(10)),
            "daemon never bound port {} (child likely self-detected and exited).\n\
         pid file exists: {}\n\
         debug.log:\n{}",
            port,
            pid_path.exists(),
            std::fs::read_to_string(pid_path.with_file_name("debug.log")).unwrap_or_default(),
        );

        let pid: i32 = std::fs::read_to_string(&pid_path)
            .expect("serve.pid should exist after daemon starts")
            .trim()
            .parse()
            .expect("serve.pid should contain a valid integer");
        assert!(
            pid_alive(pid),
            "child PID {} not alive after port bind",
            pid
        );

        let stop = h.run_cli(&["serve", "--stop"]);
        assert!(
            stop.status.success(),
            "aoe serve --stop failed.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&stop.stdout),
            String::from_utf8_lossy(&stop.stderr),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !pid_alive(pid),
            "daemon PID {} still alive after --stop",
            pid
        );
        assert!(
            !pid_path.exists(),
            "serve.pid should be cleaned up after --stop, found at {}",
            pid_path.display()
        );
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn daemon_stop_reports_docker_failure_without_blocking_publication() {
    use std::io::{Read, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("runtime_stop_failure");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let entered = h.home_path().join("stop-entered");
    let release = h.home_path().join("stop-release");
    let missing = h.home_path().join("container-missing");
    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            _ = std::fs::write(&self.0, b"");
        }
    }
    let _release = ReleaseOnDrop(release.clone());
    let bin = h.home_path().join("docker-fixture");
    std::fs::create_dir(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" inspect "*) echo 'simulated inspect failure' >&2; exit 17 ;;
  *" stop "*)
    if [ -e '{}' ]; then
      echo 'Error response from daemon: No such container: fixture' >&2
      exit 1
    fi
    touch '{}'
    tries=0
    while [ ! -e '{}' ]; do
      tries=$((tries + 1))
      [ "$tries" -lt 1000 ] || exit 124
      sleep 0.01
    done
    echo 'simulated stop failure' >&2
    exit 19 ;;
esac
exit 0
"#,
            missing.display(),
            entered.display(),
            release.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    h.add_path_dir(&bin);
    let project = h.project_path();
    let added = h.run_cli(&["add", project.to_str().unwrap(), "--title", "stop-failure"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let app = crate::harness::app_dir_in(h.home_path());
    let rows_path = app.join("profiles/default/sessions.json");
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&rows_path).unwrap()).unwrap();
    let row = rows
        .iter_mut()
        .find(|row| row["title"] == "stop-failure")
        .unwrap();
    let id = row["id"].as_str().unwrap().to_owned();
    row["status"] = serde_json::json!("idle");
    row["sandbox_info"] = serde_json::json!({"enabled": true, "image": "fixture", "container_name": format!("aoe-{id}")});
    std::fs::write(&rows_path, serde_json::to_vec(&rows).unwrap()).unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let socket = app.join("daemon/api.sock");
    let mut stopping = UnixStream::connect(&socket).unwrap();
    stopping
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stopping, "POST /api/sessions/{id}/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() {
        assert!(Instant::now() < deadline, "stop never reached Docker");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut capture = UnixStream::connect(&socket).unwrap();
    capture
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    capture
        .write_all(b"GET /api/runtime HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    capture
        .read_to_string(&mut response)
        .expect("resource teardown must not hold publication");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    std::fs::write(&release, b"").unwrap();
    response.clear();
    stopping.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 500"),
        "failed teardown was acknowledged: {response}"
    );
    assert!(!response
        .to_ascii_lowercase()
        .contains("aoe-runtime-revision:"));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&rows_path).unwrap()).unwrap();
    let row = rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(row["status"], "error");
    assert!(row
        .get("lifecycle_reservation")
        .is_none_or(serde_json::Value::is_null));
    std::fs::write(&missing, b"").unwrap();
    let mut retry = UnixStream::connect(&socket).unwrap();
    retry
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(retry, "POST /api/sessions/{id}/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    response.clear();
    retry.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "absent container prevented recovery: {response}"
    );
    let body: serde_json::Value =
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["status"], "Stopped");
    assert!(response
        .to_ascii_lowercase()
        .contains("aoe-runtime-revision:"));
}

#[cfg(unix)]
#[test]
#[parallel]
fn read_only_terminal_view_does_not_create_shell() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("readonly_terminal_lifecycle");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let project = h.project_path();
    let added = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--title",
        "readonly-shell",
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let app = crate::harness::app_dir_in(h.home_path());
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(app.join("profiles/default/sessions.json")).unwrap())
            .unwrap();
    let id = rows
        .iter()
        .find(|row| row["title"] == "readonly-shell")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let started = h.run_cli(&["serve", "--core-only", "--read-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let mut wire = UnixStream::connect(app.join("daemon/api.sock")).unwrap();
    wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(wire, "GET /sessions/{id}/terminal/live-ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 8192);
        let mut byte = [0];
        wire.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
    }
    assert!(headers.starts_with(b"HTTP/1.1 101 "));
    let mut frame = [0; 2];
    wire.read_exact(&mut frame).unwrap();
    assert_eq!(
        frame[0], 0x88,
        "missing shell must close, not stream a new pane"
    );
    assert!(frame[1] <= 125);
    let mut close = vec![0; usize::from(frame[1])];
    wire.read_exact(&mut close).unwrap();
    assert_eq!(close.get(..2), Some(1013u16.to_be_bytes().as_slice()));
    let panes = std::process::Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .unwrap();
    assert!(
        panes.stdout.is_empty(),
        "read-only viewing created a shell: {}",
        String::from_utf8_lossy(&panes.stdout)
    );
}

/// Refusing a disabled TCP replay must preserve the current owner and credentials.
/// A retained launch remains recoverable after the policy permits TCP again.
#[cfg(feature = "web")]
#[test]
#[parallel]
fn cli_serve_disabled_web_replay_preserves_owner_and_credentials() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("disabled_web_replay");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    let passphrase = "retained-web-policy-passphrase";

    h.run_cli_ok(&["serve", "--core-only"]);
    let port = h.start_daemon_with(&["--passphrase", passphrase]);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    let predecessor = daemon_pid(&h).unwrap();
    h.run_cli_err(&["serve", "--restart"]);
    assert_eq!(daemon_pid(&h), Some(predecessor));
    assert_original_passphrase_login(&h, passphrase);

    h.run_cli_ok(&["serve", "--rollback"]);
    h.run_cli_err(&["mcp", "config"]);
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    h.run_cli_ok(&["serve", "--restart"]);
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
    h.run_cli_ok(&["plugin", "enable", "aoe.web"]);
    h.run_cli_ok(&["serve", "--stop"]);

    h.start_daemon_with(&["--passphrase", passphrase]);
    let app = app_dir_in(h.home_path());
    let version_path = app.join(".schema_version");
    let version = std::fs::read(&version_path).unwrap();
    std::fs::write(&version_path, "39").unwrap();
    let workers = app.join("acp-workers");
    block_workers_dir(&workers);
    h.run_cli_err(&["serve", "--restart"]);
    std::fs::remove_file(&workers).unwrap();
    std::fs::create_dir(&workers).unwrap();
    std::fs::write(&version_path, version).unwrap();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    let predecessor = daemon_pid(&h).unwrap();

    h.run_cli_err(&["serve", "--rollback"]);
    assert_eq!(daemon_pid(&h), Some(predecessor));
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
    h.run_cli_err(&["mcp", "config"]);

    h.run_cli_ok(&["plugin", "enable", "aoe.web"]);
    h.run_cli_ok(&["serve", "--rollback"]);
    assert_original_passphrase_login(&h, passphrase);

    let (_, token) = loopback_serve_endpoint(&h).expect("serve endpoint");
    let debug_log = app_dir_in(h.home_path()).join("debug.log");
    let log = wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let log = std::fs::read_to_string(&debug_log).unwrap_or_default();
        if log.contains("passphrase login successful") {
            Ok(log)
        } else {
            Err(format!("no login log line yet: {log}"))
        }
    });
    assert!(!log.contains(passphrase), "the log leaks the passphrase");
    assert!(!log.contains(&token), "the log leaks the serve token");
}

#[cfg(feature = "web")]
#[test]
#[parallel]
fn cli_serve_web_toggle_rejects_active_lifecycle_transaction() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("web_toggle_lifecycle");
    h.stop_daemon_on_drop();
    h.start_daemon_with(&[]);
    let app = app_dir_in(h.home_path());
    let before = std::fs::read(app.join("config.toml")).unwrap();
    let transaction = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("daemon/transaction.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&transaction).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .unix_socket(app.join("daemon/api.sock"))
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let response = client
            .post("http://localhost/api/plugins/aoe.web/enabled")
            .json(&serde_json::json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(
            agent_of_empires::daemon::ApiErrorCode::from_headers(
                response.status(),
                response.headers(),
                false,
            ),
            Some(agent_of_empires::daemon::ApiErrorCode::LifecycleLocked),
        );
    });
    let error = h.run_cli_err(&["--no-autostart", "plugin", "disable", "aoe.web"]);
    assert!(error.contains("HTTP 409"), "{error}");
    assert!(error.contains("busy"), "{error}");
    assert!(!error.contains("aoe serve --stop"), "{error}");
    assert_eq!(std::fs::read(app.join("config.toml")).unwrap(), before);
    drop(transaction);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
}

#[test]
#[parallel]
fn cli_serve_replay_rejects_missing_or_unbound_passphrases() {
    let h = TuiTestHarness::new("serve_restart_secondary_passphrase");
    let port = pick_free_port().to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port,
        "--auth",
        "token",
        "--passphrase",
        "retained-secondary-gate",
    ]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let pid_path = daemon_pid_path(&h);
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let launch_path = daemon_launch_path(&h);
    let original = std::fs::read(&launch_path).unwrap();
    let mut unbound: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unbound.as_object_mut().unwrap().remove("instance_id");
    std::fs::write(&launch_path, serde_json::to_vec(&unbound).unwrap()).unwrap();
    unbound["port"] = pick_free_port().into();
    std::fs::write(
        launch_path.with_file_name("serve.rollback.launch"),
        serde_json::to_vec(&unbound).unwrap(),
    )
    .unwrap();
    let rollback = h.run_cli(&["serve", "--rollback"]);
    assert!(
        !rollback.status.success(),
        "rollback borrowed credentials using only a historical PID"
    );
    assert!(
        pid_alive(pid),
        "unbound rollback stopped the protected daemon"
    );
    std::fs::write(&launch_path, original).unwrap();
    std::fs::remove_file(pid_path.with_file_name("serve.passphrase")).unwrap();
    let restart = h.run_cli(&["serve", "--restart"]);
    assert!(
        !restart.status.success(),
        "restart silently removed the secondary login gate"
    );
    assert!(
        pid_alive(pid),
        "missing credentials stopped the protected daemon"
    );
    let stop = h.run_cli(&["serve", "--stop"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
}

/// Issue #4896: the preserved credential must come from the recorded launch,
/// not from the environment of whichever TUI presses Restart. This restarts
/// from a fresh TUI process whose environment lacks `AOE_SERVE_PASSPHRASE`.
#[test]
#[parallel]
fn tui_local_restart_preserves_the_gate_without_the_env_variable() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    assert!(
        std::env::var_os("AOE_SERVE_PASSPHRASE").is_none(),
        "test requires an unset ambient AOE_SERVE_PASSPHRASE to prove the variable is not the source"
    );

    let mut h = TuiTestHarness::new("serve_local_restart_passphrase_new_tui");
    h.stop_daemon_on_drop();
    h.set_env("AOE_SERVE_PASSPHRASE", "e2e-local-restart-gate");
    h.spawn_tui();
    h.wait_for_ready();

    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("How should this be reachable?");
    h.send_keys("Left");
    h.send_keys("Enter");
    let (port, token) = wait_for_local_dashboard(&h);
    assert!(
        login_status_required(port, &token).unwrap(),
        "the TUI-launched Local dashboard did not enable the passphrase gate"
    );

    // A fresh tmux server is required: tmux pins the global environment from
    // its first client, so reusing the server would leak the old variable.
    h.kill_tui();
    let killed = h.tmux().arg("kill-server").status();
    assert!(
        killed.is_ok_and(|status| status.success()),
        "failed to dispose of the first tmux server"
    );
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.spawn_tui();
    h.wait_for_ready();
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("R: restart");

    let successor = restart_local_from_tui(&h);
    assert!(
        wait_for_login_status(&h),
        "Local restart from a TUI without AOE_SERVE_PASSPHRASE dropped the gate \
         (successor PID {successor}); /api/login/status reported required=false"
    );
    assert_original_passphrase_login(&h, "e2e-local-restart-gate");

    h.wait_for("R: restart");
    std::fs::remove_file(app_dir_in(h.home_path()).join("serve.passphrase")).unwrap();
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    h.wait_for("Dashboard start failed");
    assert_eq!(daemon_pid(&h), Some(successor));
    assert!(
        wait_for_login_status(&h),
        "missing credentials must leave the healthy predecessor gated"
    );
}

/// CLI restart replays the recorded passphrase without requiring
/// `AOE_SERVE_PASSPHRASE` in the caller's environment.
#[test]
#[parallel]
fn cli_serve_restart_replays_the_recorded_passphrase_gate() {
    let mut h = TuiTestHarness::new("serve_cli_restart_passphrase");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.stop_daemon_on_drop();

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "token",
        "--passphrase",
        "e2e-cli-restart-gate",
    ]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );
    let (port, token) = wait_for_published_dashboard(&h);
    assert!(
        login_status_required(port, &token).unwrap(),
        "the CLI-launched daemon did not enable the passphrase gate"
    );

    let before = daemon_pid(&h).expect("serve.pid missing before restart");
    let restart = h.run_cli(&["serve", "--restart"]);
    assert!(
        restart.status.success(),
        "aoe serve --restart failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr),
    );
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let pid = daemon_pid(&h).ok_or("serve.pid missing after restart")?;
        if pid == before {
            return Err(format!("successor still reports predecessor PID {before}"));
        }
        Ok(())
    });
    assert!(
        wait_for_login_status(&h),
        "CLI restart dropped the recorded passphrase gate"
    );
    assert_original_passphrase_login(&h, "e2e-cli-restart-gate");
}

/// #7909: a foreign route on :443 refuses the restart while the predecessor keeps running.
#[test]
#[parallel]
fn cli_tailnet_restart_with_a_foreign_route_keeps_the_daemon_running() {
    let mut h = TuiTestHarness::new("serve_tailnet_restart_refused");
    h.stop_daemon_on_drop();
    let bin = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::harness::write_executable(
        &bin.join("tailscale"),
        r#"#!/bin/sh
route() { printf '{"TCP":{"443":{"HTTPS":true}},"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"%s"}}}}}' "$1"; }
case "$*" in
  "status --json") echo '{"Self":{"DNSName":"fixture.tailnet.ts.net."}}' ;;
  "serve status --json") cat "$AOE_TEST_SERVE_STATE" 2>/dev/null || echo '{}' ;;
  "serve --bg "*) route "$4" > "$AOE_TEST_SERVE_STATE" ;;
  "serve --https=443 off") echo '{}' > "$AOE_TEST_SERVE_STATE" ;;
esac
"#,
    );
    h.add_path_dir(&bin);
    let state = h.home_path().join("serve.json");
    h.set_env("AOE_TEST_SERVE_STATE", &state);
    let port = pick_free_port();
    h.run_cli_ok(&["serve", "--tailnet", "--port", &port.to_string()]);
    let before = daemon_pid(&h).expect("serve.pid missing");

    let foreign = std::fs::read_to_string(&state)
        .unwrap()
        .replace(&port.to_string(), "9");
    std::fs::write(&state, foreign).unwrap();

    let restart = h.run_cli(&["serve", "--restart"]);
    let stderr = String::from_utf8_lossy(&restart.stderr);
    assert!(!restart.status.success(), "{stderr}");
    assert!(stderr.contains("left untouched"), "{stderr}");
    assert_eq!(daemon_pid(&h), Some(before));
    assert!(wait_for_port(port, Duration::from_secs(10)));
}

/// Answer one CityHall bundle request and report its head.
fn serve_one_bundle() -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind bundle");
    let url = format!("http://{}/bundle", listener.local_addr().unwrap());
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept bundle request");
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
            head.push(byte[0]);
        }
        let body = "schema_version = 1\n";
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write fixture bundle response");
        _ = sent.send(String::from_utf8_lossy(&head).into_owned());
    });
    (url, received)
}

/// Neither a tmux server the Daemon starts nor one that was already running
/// hands the Daemon's credentials to a pane, and the Daemon still uses them.
#[test]
#[parallel]
fn serve_keeps_its_secrets_out_of_panes() {
    require_tmux!();
    const SECRETS: [(&str, &str); 4] = [
        ("AOE_SERVE_PASSPHRASE", "e2e-made-up-passphrase"),
        ("AOE_CITYHALL_BUNDLE_TOKEN", "e2e-made-up-bundle"),
        ("AOE_DAEMON_TOKEN", "e2e-made-up-token"),
        ("AOE_DAEMON_PASSPHRASE", "e2e-made-up-client"),
    ];
    // A background launch clears an older server itself too, so that case is foreground.
    for (foreground, server_first) in [(false, false), (true, true)] {
        let case = format!("foreground {foreground}, server first {server_first}");
        let mut h = TuiTestHarness::new("serve_secrets");
        h.stop_daemon_on_drop();
        for (name, value) in SECRETS {
            h.set_env(name, value);
        }
        if server_first {
            h.tmux_new_detached("older", "exec sleep 600");
        }
        let (bundle_url, bundle_request) = serve_one_bundle();
        h.set_env("AOE_CITYHALL_BUNDLE_URL", &bundle_url);
        let port = pick_free_port().to_string();
        let mut args = vec!["serve", "--no-open", "--port", &port];
        let mut daemon = None;
        if foreground {
            args.push("--foreground");
            let child = h
                .cli_command(&args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start foreground daemon");
            daemon = Some(child);
        } else {
            h.run_cli_ok(&args);
        }
        // The Daemon alone holds them from here on, so it is the only possible source.
        for (name, _) in SECRETS {
            h.remove_env(name);
        }

        let request = bundle_request
            .recv_timeout(Duration::from_secs(30))
            .expect("bundle request");
        assert!(
            request.contains("Bearer e2e-made-up-bundle"),
            "{case}: the bundle request lost its token"
        );
        let (port, token) = wait_for_published_dashboard(&h);
        assert!(
            login_status_required(port, &token).unwrap(),
            "{case}: the passphrase gate is off"
        );

        let project = h.project_path();
        let id = h.add_session(&[project.to_str().unwrap(), "--title", "secrets"]);
        h.run_cli_ok(&["session", "start", &id]);
        let pane_env = h.home_path().join("pane-env");
        let probed = h
            .tmux()
            .args(["new-session", "-d", "-s", "probe"])
            .arg(format!(
                "env > {0}.tmp && mv {0}.tmp {0}; exec sleep 600",
                pane_env.display()
            ))
            .status()
            .expect("open a pane");
        assert!(probed.success(), "{case}");
        let seen = wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            std::fs::read_to_string(&pane_env).map_err(|error| error.to_string())
        });
        assert!(seen.contains("TMUX="), "{case}: not a pane environment");
        for (name, _) in SECRETS {
            assert!(
                !seen
                    .lines()
                    .any(|line| line.starts_with(&format!("{name}="))),
                "{case}: a new pane sees {name}"
            );
        }

        h.run_cli_ok(&["serve", "--stop"]);
        if let Some(mut daemon) = daemon {
            daemon.wait().expect("reap foreground daemon");
        }
    }
}

/// The launching command tells when tmux keeps the credentials, and the Daemon still starts.
/// It asks tmux only once the bundle, which can name the server, is applied.
#[test]
#[parallel]
fn serve_tells_when_tmux_keeps_its_secrets() {
    require_tmux!();
    let mut h = TuiTestHarness::new("serve_secrets_kept");
    h.stop_daemon_on_drop();
    let tmux = which::which("tmux").expect("resolve tmux before installing the shim");
    let bundle = app_dir_in(h.home_path()).join("cityhall-bundle.toml");
    let first = h.home_path().join("first-asked");
    let shim = h.install_path_command("tmux").join("tmux");
    std::fs::write(
        shim,
        format!(
            "#!/bin/sh\n[ -e '{first}' ] || {{ [ -e '{bundle}' ] && echo after || echo before; }} > '{first}'\n\
             case \"$*\" in *'set-environment -g -u'*) echo refused >&2; exit 1;; esac\n\
             exec '{tmux}' \"$@\"\n",
            first = first.display(),
            bundle = bundle.display(),
            tmux = tmux.display()
        ),
    )
    .expect("write tmux shim");
    let (bundle_url, _request) = serve_one_bundle();
    h.set_env("AOE_CITYHALL_BUNDLE_URL", &bundle_url);
    h.set_env("AOE_SERVE_PASSPHRASE", "e2e-made-up-passphrase");
    let port = pick_free_port().to_string();
    let output = h.run_cli(&["serve", "--no-open", "--port", &port]);
    let told = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{told}");
    assert!(
        told.lines().any(|line| line.contains("could not remove")
            && line.contains("AOE_SERVE_PASSPHRASE")
            && line.contains("AOE_SERVE_TOKEN")
            && line.contains("(refused)")),
        "{told}"
    );
    assert!(!told.contains("e2e-made-up-passphrase"));
    assert_eq!(std::fs::read_to_string(first).unwrap(), "after\n");
    h.run_cli_ok(&["serve", "--stop"]);
}

#[cfg(unix)]
fn passphrase_terminal_output(h: &TuiTestHarness, args: &[&str]) -> String {
    let output = h
        .tmux()
        .args(args)
        .output()
        .expect("query passphrase terminal");
    assert!(
        output.status.success(),
        "tmux {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

#[cfg(unix)]
fn passphrase_terminal_echo(terminal: &std::fs::File) -> Result<bool, String> {
    use std::os::fd::AsRawFd;

    let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr initializes attributes on success; terminal owns a live PTY fd.
    if unsafe { libc::tcgetattr(terminal.as_raw_fd(), attributes.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: the successful tcgetattr call initialized attributes.
    Ok(unsafe { attributes.assume_init() }.c_lflag & libc::ECHO != 0)
}

/// A `stty -g` snapshot without PENDIN, which macOS raises as kernel state when
/// canonical mode returns. Linux snapshots have no `lflag=` field and pass unchanged.
#[cfg(unix)]
fn passphrase_stty(h: &TuiTestHarness, name: &str) -> String {
    let state = std::fs::read_to_string(h.home_path().join(name)).expect("stty snapshot");
    state
        .split(':')
        .map(|field| match field.strip_prefix("lflag=") {
            Some(flags) => {
                let flags = u64::from_str_radix(flags, 16).expect("stty lflag");
                format!("lflag={:x}", flags & !(libc::PENDIN as u64))
            }
            None => field.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(unix)]
struct PassphraseTerminal<'a> {
    terminal: std::fs::File,
    // Drop the observation fd before closing the pane's PTY.
    _session: PassphraseSession<'a>,
    pid: libc::pid_t,
    exit_path: PathBuf,
}

#[cfg(unix)]
struct PassphraseSession<'a>(&'a TuiTestHarness);

#[cfg(unix)]
impl Drop for PassphraseSession<'_> {
    fn drop(&mut self) {
        _ = self
            .0
            .tmux()
            .args(["kill-session", "-t", "=passphrase"])
            .output();
    }
}

#[cfg(unix)]
struct PassphraseShells {
    /// Unlike Bash, dash does not restore terminal modes when a foreground job stops.
    dash: std::path::PathBuf,
    bash: std::path::PathBuf,
}

/// `None` skips the calling test.
#[cfg(unix)]
fn passphrase_shells() -> Option<PassphraseShells> {
    let shells = which::which("dash")
        .ok()
        .zip(which::which("bash").ok())
        .map(|(dash, bash)| PassphraseShells { dash, bash });
    if shells.is_none() {
        agent_of_empires::test_require::skip_or_fail("dash or bash not available");
    }
    shells
}

#[cfg(unix)]
fn start_passphrase_terminal<'a>(
    h: &'a TuiTestHarness,
    shells: &PassphraseShells,
    port: u16,
) -> PassphraseTerminal<'a> {
    start_passphrase_terminal_with_job_control(h, shells, port, false)
}

#[cfg(unix)]
fn start_passphrase_terminal_with_job_control<'a>(
    h: &'a TuiTestHarness,
    shells: &PassphraseShells,
    port: u16,
    job_control: bool,
) -> PassphraseTerminal<'a> {
    use std::fmt::Write;

    let port = port.to_string();
    let cli = h.cli_command(&[
        "serve",
        "--port",
        &port,
        "--auth",
        "token",
        "--passphrase-stdin",
        "--no-open",
    ]);
    // Reuse CLI isolation, including the browser sink and supervisor exclusions.
    let mut launch = String::from("unset TMUX TMUX_PANE; ");
    for (name, value) in cli.get_envs() {
        let name = name.to_str().unwrap();
        if let Some(value) = value {
            write!(
                launch,
                "export {name}={}; ",
                shell_words::quote(value.to_str().unwrap())
            )
            .unwrap();
        } else {
            write!(launch, "unset {name}; ").unwrap();
        }
    }
    let pid_path = h.home_path().join("prompt-pid");
    let exit_path = h.home_path().join("prompt-exit");
    let inner = format!(
        "printf '%s' \"$$\" > {}; exec {} {}",
        shell_words::quote(pid_path.to_str().unwrap()),
        shell_words::quote(cli.get_program().to_str().unwrap()),
        shell_words::join(cli.get_args().map(|arg| arg.to_str().unwrap())),
    );
    let bash = shell_words::quote(shells.bash.to_str().unwrap());
    let run = if job_control {
        // Interactive Bash can catch inherited ignores; exec then restores defaults.
        format!(
            "set -m; {bash} --noprofile --norc -ic {}; status=$?; prompt=$(cat {}); \
             if kill -0 \"$prompt\" 2>/dev/null; then stty -g > {}; \
             {bash} -c 'read -r -t 10 resume' <> {}; fg %1; status=$?; fi",
            shell_words::quote(&format!("trap ':' TSTP TTIN TTOU; {inner}")),
            shell_words::quote(pid_path.to_str().unwrap()),
            shell_words::quote(h.home_path().join("prompt-stty-stopped").to_str().unwrap()),
            shell_words::quote(h.home_path().join("prompt-continue").to_str().unwrap()),
        )
    } else {
        format!("/bin/sh -c {}; status=$?", shell_words::quote(&inner))
    };
    // Leave HUP at its default so destroying the pane retires the wrapper too.
    write!(
        launch,
        "ulimit -c 0; trap ':' INT TERM QUIT; stty -g > {}; {}; stty -g > {}; \
         printf '%s' \"$status\" > {}; printf ready > {}; {bash} -c {}; exec sleep 600",
        shell_words::quote(h.home_path().join("prompt-stty-before").to_str().unwrap()),
        run,
        shell_words::quote(h.home_path().join("prompt-stty-after").to_str().unwrap()),
        shell_words::quote(exit_path.to_str().unwrap()),
        shell_words::quote(h.home_path().join("prompt-readback").to_str().unwrap()),
        shell_words::quote("read -r -t 10 leftover; printf 'readback:%s\\n' \"$leftover\""),
    )
    .unwrap();
    let launch = format!(
        "{} -c {}",
        shell_words::quote(shells.dash.to_str().unwrap()),
        shell_words::quote(&launch)
    );
    h.tmux_new_detached("passphrase", &launch);
    let session = PassphraseSession(h);
    let tty = passphrase_terminal_output(
        h,
        &["display-message", "-p", "-t", "passphrase", "#{pane_tty}"],
    );
    let terminal = std::fs::File::open(tty).expect("open passphrase PTY for termios observation");
    let pid = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        std::fs::read_to_string(&pid_path)
            .map_err(|error| error.to_string())?
            .parse::<libc::pid_t>()
            .map_err(|error| error.to_string())
    });
    PassphraseTerminal {
        terminal,
        _session: session,
        pid,
        exit_path,
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_serve_passphrase_cleanup_without_exit_marker() {
    use std::process::{Command, Stdio};

    use agent_of_empires::process::{
        process_birth_identity, process_birth_is_live, wait_with_timeout,
    };

    require_tmux!();
    let Some(shells) = passphrase_shells() else {
        return;
    };
    for child_exited in [true, false] {
        let h = TuiTestHarness::new("serve_prompt_cleanup");
        let mut terminal = start_passphrase_terminal(&h, &shells, pick_free_port());
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            passphrase_terminal_output(&h, &["capture-pane", "-p", "-t", "passphrase"])
                .contains("Passphrase:")
                .then_some(())
                .ok_or("prompt not visible".into())
        });
        let pid = terminal.pid as u32;
        let birth = process_birth_identity(pid).unwrap().expect("live CLI");
        if child_exited {
            h.send_session_keys("passphrase", "Enter");
            wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
                match std::fs::read_to_string(&terminal.exit_path).as_deref() {
                    Ok("1") => Ok(()),
                    status => Err(format!("expected empty passphrase to exit: {status:?}")),
                }
            });
            std::fs::remove_file(&terminal.exit_path).unwrap();
            // Stand in for a reused PID with an unrelated, test-owned child.
            let mut sentinel = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
            terminal.pid = sentinel.id() as libc::pid_t;
            drop(terminal);
            drop(sentinel.stdin.take());
            let status = wait_with_timeout(&mut sentinel, Duration::from_secs(5)).unwrap();
            assert!(
                status.is_some_and(|s| s.success()),
                "cleanup signalled the sentinel: {status:?}"
            );
        } else {
            assert!(!terminal.exit_path.exists());
            drop(terminal);
        }
        assert!(!h.tmux_has_session("=passphrase"));
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            (!process_birth_is_live(pid, &birth).unwrap())
                .then_some(())
                .ok_or("prompt CLI survived session teardown".into())
        });
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_serve_passphrase_stdin_prompts_without_terminal_echo() {
    require_tmux!();
    let Some(shells) = passphrase_shells() else {
        return;
    };
    let passphrase = format!(
        "  terminal $'\"\\;&|<>% !\t雪🦦{}  ",
        "long-secret".repeat(500)
    );
    let mut h = TuiTestHarness::new("serve_passphrase_terminal");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["hooks", "approve"]);
    let port = pick_free_port();
    let terminal = start_passphrase_terminal(&h, &shells, port);
    let capture = || {
        passphrase_terminal_output(
            &h,
            &["capture-pane", "-p", "-J", "-S", "-", "-t", "passphrase"],
        )
    };
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        capture()
            .contains("Passphrase:")
            .then_some(())
            .ok_or("passphrase prompt is not visible".into())
    });
    assert!(
        !passphrase_terminal_echo(&terminal.terminal).unwrap(),
        "visible passphrase prompt must already have disabled echo"
    );
    passphrase_terminal_output(&h, &["send-keys", "-t", "passphrase", "-l", &passphrase]);
    h.send_session_keys("passphrase", "Enter");
    wait_until(Duration::from_secs(30), Duration::from_millis(20), || {
        let status = std::fs::read_to_string(h.home_path().join("prompt-exit"))
            .map_err(|error| format!("{error}: {}", capture()))?;
        if status.is_empty() {
            return Err("terminal serve has not written its exit status".into());
        }
        assert_eq!(status, "0", "terminal serve failed: {}", capture());
        Ok(())
    });
    assert_eq!(
        passphrase_stty(&h, "prompt-stty-before"),
        passphrase_stty(&h, "prompt-stty-after"),
        "successful passphrase input did not restore terminal settings"
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon did not bind"
    );
    assert_original_passphrase_login(&h, &passphrase);
    let output = capture();
    for secret in ["terminal $", "long-secret", "雪🦦"] {
        assert!(
            !output.contains(secret),
            "terminal output exposed {secret:?}"
        );
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_serve_passphrase_terminal_errors_restore_settings() {
    require_tmux!();
    let Some(shells) = passphrase_shells() else {
        return;
    };
    let cases = [
        ("empty", Some("Enter"), None, 1),
        ("eof", Some("C-d"), None, 1),
        ("keyboard_int", Some("C-c"), None, 128 + libc::SIGINT),
        ("int", None, Some(libc::SIGINT), 128 + libc::SIGINT),
        ("term", None, Some(libc::SIGTERM), 128 + libc::SIGTERM),
        ("hup", None, Some(libc::SIGHUP), 128 + libc::SIGHUP),
        ("quit", None, Some(libc::SIGQUIT), 128 + libc::SIGQUIT),
    ];
    for (case, key, signal, expected) in cases {
        let mut h = TuiTestHarness::new(&format!("serve_passphrase_terminal_{case}"));
        h.stop_daemon_on_drop();
        h.run_cli_ok(&["hooks", "approve"]);
        let port = pick_free_port();
        let terminal = start_passphrase_terminal(&h, &shells, port);
        let capture = || {
            passphrase_terminal_output(
                &h,
                &["capture-pane", "-p", "-J", "-S", "-", "-t", "passphrase"],
            )
        };
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            capture()
                .contains("Passphrase:")
                .then_some(())
                .ok_or("passphrase prompt is not visible".into())
        });
        assert!(
            !passphrase_terminal_echo(&terminal.terminal).unwrap(),
            "{case}: visible prompt has terminal echo enabled"
        );
        if case != "empty" && case != "eof" {
            passphrase_terminal_output(
                &h,
                &["send-keys", "-t", "passphrase", "-l", "partial-secret-雪"],
            );
        }
        if let Some(key) = key {
            h.send_session_keys("passphrase", key);
        }
        if let Some(signal) = signal {
            // SAFETY: the fixture records the foreground CLI pid before exec.
            assert_eq!(unsafe { libc::kill(terminal.pid, signal) }, 0, "{case}");
        }
        let status = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            let status = std::fs::read_to_string(&terminal.exit_path)
                .map_err(|error| format!("{case}: {error}: {}", capture()))?;
            status.parse::<i32>().map_err(|error| error.to_string())
        });
        assert_eq!(status, expected, "{case}: exit status: {}", capture());
        assert_eq!(
            passphrase_stty(&h, "prompt-stty-before"),
            passphrase_stty(&h, "prompt-stty-after"),
            "{case}: failed input did not restore terminal settings"
        );
        let output = capture();
        assert!(!output.contains("partial-secret"), "{case}: {output}");
        assert!(!output.contains("雪"), "{case}: {output}");
        assert!(
            !app_dir_in(h.home_path()).join("serve.pid").exists(),
            "{case}: failed input started a Daemon"
        );
        assert!(
            std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_err(),
            "{case}: failed input opened the Daemon port"
        );
    }
}

#[cfg(all(unix, debug_assertions))]
fn passphrase_terminal_queued(terminal: &std::fs::File) -> usize {
    use std::os::fd::AsRawFd;

    let mut queued: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int; terminal owns a live PTY fd.
    let result = unsafe { libc::ioctl(terminal.as_raw_fd(), libc::FIONREAD as _, &mut queued) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    queued as usize
}

/// The reader pauses at a gate, so queued input and late signals arrive in a known order.
#[cfg(all(unix, debug_assertions))]
#[test]
#[parallel]
fn cli_serve_passphrase_completion_boundary() {
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::UnixListener;

    require_tmux!();
    let Some(shells) = passphrase_shells() else {
        return;
    };
    const LINE: &str = "boundary-secret-雪";
    const QUEUED: &str = "queued-secret";
    let stop = |signal| (Some(LINE), None, Some(signal), 1, "");
    // (typed line, signal while waiting, signal at the gate, exit status, input left to the shell)
    let cases = [
        ("tstp", stop(libc::SIGTSTP)),
        ("ttin", stop(libc::SIGTTIN)),
        ("ttou", stop(libc::SIGTTOU)),
        ("refused", (Some(""), None, None, 1, "")),
        ("type_ahead", (Some(LINE), None, None, 0, QUEUED)),
        (
            "term_after_stop",
            (
                None,
                Some(libc::SIGTSTP),
                Some(libc::SIGTERM),
                128 + libc::SIGTERM,
                "",
            ),
        ),
    ];
    for (case, (line, waiting, at_gate, expected, left)) in cases {
        let mut h = TuiTestHarness::new(&format!("serve_prompt_boundary_{case}"));
        h.stop_daemon_on_drop();
        h.run_cli_ok(&["hooks", "approve"]);
        let socket = h.home_path().join("prompt-boundary.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        h.set_env("AOE_TEST_PASSPHRASE_BOUNDARY", socket.to_str().unwrap());
        // Pause once the line terminator is readable, or before restoration without one.
        let pause_at = line.map_or(0, |line| line.len() + 1);
        h.set_env("AOE_TEST_PASSPHRASE_BOUNDARY_BYTE", pause_at.to_string());
        let fifo = h.home_path().join("prompt-continue");
        let fifo_c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: the isolated path is NUL-terminated and remains alive for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let port = pick_free_port();
        let terminal = start_passphrase_terminal_with_job_control(&h, &shells, port, true);
        let capture = || {
            passphrase_terminal_output(
                &h,
                &["capture-pane", "-p", "-J", "-S", "-", "-t", "passphrase"],
            )
        };
        let read = |name: &str| {
            wait_until(Duration::from_secs(30), Duration::from_millis(20), || {
                std::fs::read_to_string(h.home_path().join(name))
                    .ok()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("{case}: no {name}: {}", capture()))
            })
        };
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            capture()
                .contains("Passphrase:")
                .then_some(())
                .ok_or("prompt not visible".into())
        });
        let (mut gate, _) = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            listener.accept().map_err(|error| error.to_string())
        });
        gate.set_nonblocking(false).unwrap();
        gate.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let signal = |signal| {
            // SAFETY: the fixture records the foreground CLI pid before exec.
            assert_eq!(unsafe { libc::kill(terminal.pid, signal) }, 0, "{case}");
        };
        if let Some(line) = line {
            let typed = format!("{line}\r{QUEUED}");
            passphrase_terminal_output(&h, &["send-keys", "-t", "passphrase", "-l", &typed]);
        }
        if let Some(waiting) = waiting {
            signal(waiting);
        }
        let mut ready = [0];
        gate.read_exact(&mut ready).expect("reader gate");
        if line.is_some() {
            // The terminator and everything after it are in the input queue.
            wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
                let queued = passphrase_terminal_queued(&terminal.terminal);
                (queued == 1 + QUEUED.len())
                    .then_some(())
                    .ok_or_else(|| format!("{case}: {queued} bytes queued"))
            });
        }
        if let Some(at_gate) = at_gate {
            signal(at_gate);
        }
        gate.write_all(b"C").unwrap();
        read("prompt-stty-before");
        let before = passphrase_stty(&h, "prompt-stty-before");
        if at_gate.is_some() && waiting.is_none() {
            // Continue before asserting, leaving no stopped child behind.
            read("prompt-stty-stopped");
            let stopped = passphrase_stty(&h, "prompt-stty-stopped");
            let mut resume = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo)
                    .map_err(|error| error.to_string())
            });
            resume.write_all(b"continue\n").unwrap();
            assert_eq!(before, stopped, "{case}: settings during stop");
        }
        let status: i32 = read("prompt-exit").parse().unwrap();
        assert_eq!(status, expected, "{case}: exit status: {}", capture());
        read("prompt-stty-after");
        assert_eq!(before, passphrase_stty(&h, "prompt-stty-after"), "{case}");
        read("prompt-readback");
        passphrase_terminal_output(
            &h,
            &["send-keys", "-t", "passphrase", "-l", "input-drained"],
        );
        h.send_session_keys("passphrase", "Enter");
        let expected_readback = format!("readback:{left}input-drained");
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            capture()
                .lines()
                .any(|line| line == expected_readback)
                .then_some(())
                .ok_or_else(|| format!("{case}: {}", capture()))
        });
        assert!(!capture().contains("boundary-secret"), "{case}");
        if expected == 0 {
            assert!(wait_for_port(port, Duration::from_secs(10)), "{case}");
        } else {
            assert!(!capture().contains(QUEUED), "{case}: {}", capture());
            assert!(!app_dir_in(h.home_path()).join("serve.pid").exists());
            assert!(std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_err());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn cli_serve_passphrase_rejects_non_utf8_profile_before_reading_stdin() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Stdio;

    let h = TuiTestHarness::new("serve_passphrase_invalid_profile");
    let mut child = tokio::process::Command::from(h.cli_command(&["serve", "--passphrase-stdin"]))
        .env("AGENT_OF_EMPIRES_PROFILE", OsStr::from_bytes(b"\xff"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn aoe serve");
    // wait_with_output closes its stdin handle unless the writer is taken first.
    let stdin = child.stdin.take().expect("piped stdin");
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("aoe must reject the profile while stdin is still open")
        .expect("collect aoe serve output");
    drop(stdin);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("AGENT_OF_EMPIRES_PROFILE must be valid UTF-8"),
        "{stderr}"
    );
    assert!(!app_dir_in(h.home_path()).join("serve.pid").exists());
}

/// TCP requires login; native clients use kernel-authenticated Unix sockets.
#[test]
#[parallel]
fn cli_serve_passphrase_keeps_unix_owner_access_without_tcp_bypass() {
    let mut h = TuiTestHarness::new("serve_passphrase_native_owner");
    h.stop_daemon_on_drop();
    let port = pick_free_port();
    let port_s = port.to_string();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        for path in ["/api/about", "/api/sessions"] {
            let response = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .map_err(|error| format!("GET {path}: {error}"))?;
            if response.status() != reqwest::StatusCode::UNAUTHORIZED {
                return Err(format!(
                    "Unauthenticated TCP {path} returned {}",
                    response.status()
                ));
            }
        }
        let socket = crate::harness::app_dir_in(h.home_path()).join("daemon/api.sock");
        let native = agent_of_empires::daemon::local_unix_client(socket)
            .map_err(|error| error.to_string())?;
        let info = native
            .runtime_info()
            .await
            .map_err(|error| error.to_string())?;
        if !info.local_owner {
            return Err("Unix peer did not receive owner authority".into());
        }
        native
            .list_sessions(None)
            .await
            .map_err(|error| error.to_string())?;

        Ok(())
    });

    // Stopping neither prompts nor reads stdin, so an empty one is not a refusal.
    let stop = h.run_cli_with_stdin(&["serve", "--stop", "--passphrase-stdin"], "");
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );

    if let Err(e) = result {
        panic!("{e}");
    }
}

#[tokio::test]
#[parallel]
async fn cli_serve_host_bearer_authenticates_without_publishing_the_credential() {
    use std::process::Stdio;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let mut h = TuiTestHarness::new_in_tmp("host_bearer");
    h.stop_daemon_on_drop();
    let app = app_dir_in(h.home_path());
    let previous = "b".repeat(64);
    let token = "a".repeat(64);
    let host_token_file = h.home_path().join("host.token");
    std::fs::write(&host_token_file, format!("{token}\n")).unwrap();
    std::fs::write(app.join("serve.token"), &previous).unwrap();
    let port = pick_free_port();
    let daemon = tokio::process::Command::from(h.cli_command(&[
        "serve",
        "--foreground",
        "--no-open",
        "--port",
        &port.to_string(),
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
        "--token-file",
        host_token_file.to_str().unwrap(),
    ]))
    .env_remove("AOE_SERVE_PASSPHRASE")
    .env_remove("AOE_CITYHALL_MODE")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .unwrap();
    assert!(wait_for_port(port, Duration::from_secs(10)));

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}/api/about");
    for (bearer, want) in [(None, 401), (Some(&previous), 401), (Some(&token), 200)] {
        let request = client.get(&url);
        let request = match bearer {
            Some(bearer) => request.bearer_auth(bearer),
            None => request,
        };
        assert_eq!(request.send().await.unwrap().status().as_u16(), want);
    }
    let mut ws = format!("ws://127.0.0.1:{port}/api/runtime/ws")
        .into_client_request()
        .unwrap();
    _ = ws
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (ws, _) =
        tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(ws))
            .await
            .unwrap()
            .unwrap();
    drop(ws);

    assert_eq!(
        std::fs::read_to_string(app.join("serve.token")).unwrap(),
        previous
    );
    assert!(!std::fs::read_to_string(app.join("serve.url"))
        .unwrap()
        .contains(&token));
    assert!(!h.run_cli(&["url", "--token-only"]).status.success());
    h.run_cli_ok(&["serve", "--stop"]);
    let output = tokio::time::timeout(Duration::from_secs(10), daemon.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    for stream in [
        &output.stdout,
        &output.stderr,
        &std::fs::read(app.join("debug.log")).unwrap_or_default(),
    ] {
        assert!(!String::from_utf8_lossy(stream).contains(&token));
    }
}

/// Regression test for #3843. Passphrase-only auth must not trust the
/// loopback connection from an external reverse proxy.
///
/// Flow: start a `--behind-proxy` passphrase daemon, then send exactly
/// what such a proxy sends: loopback socket, the public `Host`, no
/// forwarding header, no credential. `/api/sessions` must 401. Before
/// the fix it returned 200 with the session list.
///
/// Then sign in over that same unforwarded shape and confirm a
/// step-up-gated route still demands elevation: the request used to
/// carry `LoopbackTrusted`, which would have handed a proxied visitor
/// who knew the passphrase the skill and plugin mutation routes with
/// no re-prompt.
#[test]
#[parallel]
fn cli_serve_auth_passphrase_behind_proxy_gates_unforwarded_requests() {
    let h = TuiTestHarness::new("serve_auth_passphrase_behind_proxy");
    let port = pick_free_port();
    let port_s = port.to_string();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase --behind-proxy failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        for path in ["/api/sessions", "/api/projects"] {
            let res = client
                .get(format!("{base}{path}"))
                .header("host", "aoe.example.test")
                .send()
                .await
                .map_err(|e| format!("GET {path}: {e}"))?;
            if res.status() != reqwest::StatusCode::UNAUTHORIZED {
                let s = res.status();
                let b = res.text().await.unwrap_or_default();
                return Err(format!(
                    "{path} must 401 for an unforwarded proxied request under \
                     --auth=passphrase --behind-proxy, got status={s} body={b}"
                ));
            }
        }

        // The login surfaces stay reachable, otherwise a real user
        // behind the proxy could never get past the wall.
        let login_page = client
            .get(format!("{base}/api/login/status"))
            .header("host", "aoe.example.test")
            .send()
            .await
            .map_err(|e| format!("GET /api/login/status: {e}"))?;
        if !login_page.status().is_success() {
            let s = login_page.status();
            return Err(format!("/api/login/status must stay reachable, got {s}"));
        }

        // Signing in must not restore through elevation what the wall
        // denied. The same unforwarded request used to be stamped
        // `LoopbackTrusted`, which `handler_elevated` reads as an
        // elevated session, so a proxied visitor who knew the
        // passphrase reached the step-up-gated routes (plugin and
        // skill mutation: arbitrary code on the host) with no
        // re-prompt. `SkillMutationGuard` runs before the handler, so
        // the directory below is never touched.
        let binding_raw: [u8; 32] = [0x5Au8; 32];
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let binding_b64 = URL_SAFE_NO_PAD.encode(binding_raw);

        let login = client
            .post(format!("{base}/api/login"))
            .header("host", "aoe.example.test")
            .json(&serde_json::json!({
                "passphrase": "e2e-pass",
                "device_binding_secret": binding_b64,
            }))
            .send()
            .await
            .map_err(|e| format!("POST /api/login: {e}"))?;
        if !login.status().is_success() {
            let s = login.status();
            let b = login.text().await.unwrap_or_default();
            return Err(format!("login failed: status={s} body={b}"));
        }
        let session_cookie = login
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                let first = s.split(';').next()?.trim();
                if first.starts_with("aoe_session=") {
                    Some(first.to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| "login response missing aoe_session Set-Cookie".to_string())?;

        let mutation = client
            .delete(format!("{base}/api/skills/e2e-nonexistent"))
            .header("host", "aoe.example.test")
            .header("cookie", &session_cookie)
            .header("x-aoe-device-binding", &binding_b64)
            .send()
            .await
            .map_err(|e| format!("DELETE /api/skills: {e}"))?;
        if mutation.status() != reqwest::StatusCode::FORBIDDEN {
            let s = mutation.status();
            let b = mutation.text().await.unwrap_or_default();
            return Err(format!(
                "a signed-in proxied caller must still step up for a skill \
                 mutation, got status={s} body={b}"
            ));
        }
        let body: serde_json::Value = mutation
            .json()
            .await
            .map_err(|e| format!("decode mutation body: {e}"))?;
        if body.get("error").and_then(|v| v.as_str()) != Some("elevation_required") {
            return Err(format!("expected elevation_required, got {body}"));
        }

        Ok(())
    });

    _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

fn parse_session_id(add_stdout: &str) -> String {
    add_stdout
        .lines()
        .find_map(|l| {
            let id = l.trim().strip_prefix("ID:")?.trim();
            (!id.is_empty()).then(|| id.to_string())
        })
        .unwrap_or_else(|| panic!("could not find session ID in `aoe add` output:\n{add_stdout}"))
}

/// `aoe acp prompt` 404s until the worker is live and handshaked, so a
/// successful call is the readiness oracle.
fn prompt_until_accepted(h: &TuiTestHarness, session_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let out = h.run_cli(&["acp", "prompt", session_id, "hello"]);
        if out.status.success() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "worker never accepted a prompt within {timeout:?}.\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// #4083 follow-up to #3999: a plugin mutation (`aoe plugin enable/disable`,
/// built on `HttpClient::set_plugin_enabled`) requires an *elevated* session
/// on top of a merely logged-in one (`src/server/api/plugins.rs::mutation_gate`),
/// which `--behind-proxy` withdraws the loopback bypass for just like login
/// itself (`cli_serve_auth_passphrase_behind_proxy_gates_unforwarded_requests`).
/// The CLI must step up the passphrase again on its own rather than surfacing
/// the daemon's `elevation_required` 403 verbatim.
#[test]
#[parallel]
#[cfg(feature = "web")]
fn cli_plugin_enable_disable_steps_up_an_unelevated_passphrase_session() {
    let mut h = TuiTestHarness::new("plugin_toggle_passphrase_behind_proxy");
    h.stop_daemon_on_drop();
    let port = h.start_daemon_with(&[
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    h.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    h.set_env("AOE_DAEMON_PASSPHRASE", "e2e-pass");
    let disable = h.run_cli(&["plugin", "disable", "aoe.web"]);
    let disable_stdout = String::from_utf8_lossy(&disable.stdout);
    assert!(
        disable.status.success(),
        "aoe plugin disable must step up elevation transparently, not surface a 403.\nstdout: {}\nstderr: {}",
        disable_stdout,
        String::from_utf8_lossy(&disable.stderr),
    );
    assert!(
        !String::from_utf8_lossy(&disable.stderr).contains("elevation_required"),
        "the elevation_required 403 must never reach the user: {}",
        String::from_utf8_lossy(&disable.stderr)
    );
    assert!(
        disable_stdout.contains("Disabled aoe.web."),
        "aoe plugin disable must reach the daemon after stepping up: {disable_stdout}"
    );

    let enable = h.run_cli(&["plugin", "enable", "aoe.web"]);
    let enable_stdout = String::from_utf8_lossy(&enable.stdout);
    assert!(
        enable.status.success(),
        "aoe plugin enable must step up elevation transparently.\nstdout: {}\nstderr: {}",
        enable_stdout,
        String::from_utf8_lossy(&enable.stderr),
    );
    assert!(
        enable_stdout.contains("Enabled aoe.web."),
        "aoe plugin enable must reach the daemon after stepping up: {enable_stdout}"
    );
}

/// Profile and project writes read the runtime epoch before mutating; both
/// requests must carry the passphrase session, not just the endpoint's bearer
/// token or socket.
#[test]
#[parallel]
#[cfg(feature = "web")]
fn cli_profile_and_project_writes_authenticate_with_a_passphrase_daemon() {
    let mut h = TuiTestHarness::new("config_writes_passphrase");
    h.stop_daemon_on_drop();
    let port = h.start_daemon_with(&["--auth", "passphrase", "--passphrase", "e2e-pass"]);
    h.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    h.set_env("AOE_DAEMON_PASSPHRASE", "e2e-pass");

    h.run_cli_ok(&["profile", "create", "authed"]);
    h.run_cli_ok(&["profile", "default", "authed"]);
    let repo = h.home_path().join("authed-repo");
    crate::harness::init_git_repo(&repo);
    let repo = repo.to_str().unwrap();
    h.run_cli_ok(&["project", "add", repo]);
    h.run_cli_ok(&["project", "remove", repo]);
}

/// The WS half of the passphrase-login fallback: `aoe acp tail` (and the
/// TUI's live structured-view stream, same `src/acp/client/ws.rs`) must
/// offer the literal `aoe-auth` subprotocol alongside
/// `aoe-device.<secret>`. The daemon (`src/server/acp_ws.rs`) only echoes a
/// `Sec-WebSocket-Protocol` response header when the client offered that
/// literal, and tungstenite hard-fails the handshake
/// (`SubProtocolError::NoSubProtocol`) when the response omits it while the
/// request carried one (RFC 6455).
#[test]
#[parallel]
fn cli_acp_tail_connects_to_behind_proxy_passphrase_daemon() {
    require_tmux!();
    require_node!();

    let mut h = TuiTestHarness::new_in_tmp("acp_tail_passphrase_behind_proxy");
    let script_path = h.home_path().join("passphrase-tail-script.json");
    std::fs::write(&script_path, "{}").expect("write fake-acp script");
    h.install_acp_shim(&script_path);
    h.stop_daemon_on_drop();

    let project = h.project_path();
    for args in [
        vec!["init", "-q"],
        vec!["commit", "--allow-empty", "-q", "-m", "init"],
    ] {
        let out = std::process::Command::new("git")
            .args(&args)
            .current_dir(&project)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed");
    }

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase --behind-proxy failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "passphrase-tail",
        "-c",
        "fake-agent",
        "--structured-view",
    ]);
    assert!(
        add.status.success(),
        "aoe add --structured-view failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr),
    );
    let session_id = parse_session_id(&String::from_utf8_lossy(&add.stdout));

    prompt_until_accepted(&h, &session_id, Duration::from_secs(30));

    // `tail` replays history from seq 0 by default, so a completed handshake
    // is observable as a printed frame line; a failed one closes stdout
    // (EOF) without ever printing one.
    let mut child = h.spawn_cli(&["acp", "tail", &session_id]);
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        _ = tx.send(std::io::BufReader::new(stdout).lines().next());
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(Ok(line))) => {
            assert!(
                !line.trim().is_empty(),
                "`aoe acp tail` printed an empty line instead of a frame"
            );
            _ = child.kill();
            _ = child.wait();
        }
        other => {
            use std::io::Read;
            _ = child.kill();
            let status = child.wait().expect("wait for tail process");
            let mut stderr = String::new();
            if let Some(mut s) = child.stderr.take() {
                _ = s.read_to_string(&mut stderr);
            }
            panic!(
                "`aoe acp tail` never streamed a frame ({other:?}); exited {status}; stderr:\n{stderr}"
            );
        }
    }
}

/// The daemon's `--profile` must reach the served layer. `aoe --profile work`
/// serve ran its own machinery (status rules, push, plugin host) on `work`
/// while `/api/about` and every unaddressed read answered for the machine-wide
/// `default_profile`: two profiles at once, chosen by nobody's intent.
///
/// Asserted in one pass:
///   1. `default_profile = "default"` in machine config, both profiles on
///      disk, so `default` is what the machine default resolves to.
///   2. `GET /api/about` reports `work`.
///   3. `GET /api/settings` with no query resolves over `work`'s overrides:
///      `work` pins `session.default_tool = "codex"` and the machine pins
///      `"fake-agent"`, so the served-profile read must report `codex` while
///      `?layer=machine` reports `fake-agent`. The pair proves the read is
///      addressed to `work` specifically, not merely that `about` names it.
#[test]
#[parallel]
fn cli_serve_daemon_profile_reaches_the_served_layer() {
    let mut h = TuiTestHarness::new_in_tmp("serve_served_profile");
    h.stop_daemon_on_drop();
    let app = crate::harness::app_dir_in(h.home_path());
    let version = env!("CARGO_PKG_VERSION");

    // Pin the machine default to `default` so the daemon's `--profile work`
    // is unambiguously the operator's choice and not the machine's.
    let machine_config = format!(
        "default_profile = \"default\"\n\n[updates]\nupdate_check_mode = \"off\"\n\n[session]\ndefault_tool = \"fake-agent\"\n\n[app_state]\nhas_seen_welcome = true\nhas_responded_to_telemetry = true\nhas_acknowledged_agent_hooks = true\nlast_seen_version = \"{version}\"\n"
    );
    std::fs::write(app.join("config.toml"), machine_config).expect("write machine config.toml");
    std::fs::create_dir_all(app.join("profiles").join("default")).expect("default profile dir");
    let work = app.join("profiles").join("work");
    std::fs::create_dir_all(&work).expect("work profile dir");
    std::fs::write(
        work.join("config.toml"),
        "[session]\ndefault_tool = \"codex\"\n",
    )
    .expect("write work profile config");

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "--profile",
        "work",
        "serve",
        "--port",
        &port_s,
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(
        start.status.success(),
        "`aoe --profile work serve` failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "daemon never bound port {port}"
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        let about: serde_json::Value = client
            .get(format!("{base}/api/about"))
            .send()
            .await
            .map_err(|e| format!("GET /api/about: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode /api/about: {e}"))?;
        if about.get("profile").and_then(|v| v.as_str()) != Some("work") {
            return Err(format!(
                "/api/about must advertise the launch --profile `work`, got {about}"
            ));
        }

        // The user-visible half: a settings read the operator did not address
        // must come back resolved over `work`, not over `default`.
        let served: serde_json::Value = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .map_err(|e| format!("GET /api/settings: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode /api/settings: {e}"))?;
        if served["session"]["default_tool"] != "codex" {
            return Err(format!(
                "GET /api/settings must resolve over the served profile `work` (default_tool=codex), got {}",
                served["session"]["default_tool"]
            ));
        }

        // And the machine layer still reports the machine's own value, so the
        // assertion above is a real profile switch, not a coincidence.
        let machine: serde_json::Value = client
            .get(format!("{base}/api/settings?layer=machine"))
            .send()
            .await
            .map_err(|e| format!("GET /api/settings?layer=machine: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode machine settings: {e}"))?;
        if machine["session"]["default_tool"] != "fake-agent" {
            return Err(format!(
                "the machine layer must keep its own default_tool=fake-agent, got {}",
                machine["session"]["default_tool"]
            ));
        }

        Ok(())
    });

    _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

/// Replace the live Daemon's worker directory with a file. The Daemon may
/// recreate the directory between the delete and the write, so retry until
/// the file holds; a file cannot be recreated as a directory.
fn block_workers_dir(workers: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        _ = std::fs::remove_dir_all(workers);
        if std::fs::write(workers, "not a directory").is_ok() && workers.is_file() {
            return;
        }
        assert!(Instant::now() < deadline, "could not block {workers:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A running Daemon stays administrable when pending migrations would fail.
#[test]
#[parallel]
fn cli_serve_controls_skip_migrations_and_lock() {
    let mut h = TuiTestHarness::new("serve_controls_skip_migrations");
    h.remove_env("AOE_DAEMON_URL");
    h.stop_daemon_on_drop();
    h.start_daemon();
    let app = app_dir_in(h.home_path());
    let version = app.join(".schema_version");
    std::fs::write(&version, "39").unwrap();
    let workers = app.join("acp-workers");
    block_workers_dir(&workers);

    for flag in ["--status", "--stop"] {
        h.run_cli(&["serve", flag]);
        assert_eq!(std::fs::read_to_string(&version).unwrap(), "39", "{flag}");
        assert_eq!(
            std::fs::read_to_string(&workers).unwrap(),
            "not a directory",
            "{flag}"
        );
    }
}

#[test]
#[parallel]
fn daemon_start_deletes_the_worker_log_of_a_dead_session() {
    let mut h = TuiTestHarness::new("serve_reclaims_dead_worker_log");
    h.remove_env("AOE_DAEMON_URL");
    h.stop_daemon_on_drop();
    let app = app_dir_in(h.home_path());
    std::fs::write(app.join("profiles/default/sessions.json"), "[]").unwrap();
    let workers = app.join("acp-workers");
    std::fs::create_dir_all(&workers).unwrap();
    let log = workers.join("deadbeefdeadbeef.log");
    std::fs::write(&log, "left by a deleted session\n").unwrap();
    h.start_daemon();

    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        (!log.exists())
            .then_some(())
            .ok_or_else(|| format!("{} still exists", log.display()))
    });
}

#[test]
#[parallel]
fn tui_new_passphrase_is_saved_only_for_the_running_successor() {
    use std::os::unix::fs::PermissionsExt;

    require_tmux!();
    for (replacement_succeeds, reconnect_fails) in [(true, false), (false, false), (true, true)] {
        let mut h = TuiTestHarness::new_in_tmp("serve_new_passphrase_outcome");
        h.remove_env("AOE_DAEMON_URL");
        h.stop_daemon_on_drop();
        let bin = h.home_path().join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::harness::write_executable(
            &bin.join("tailscale"),
            r#"#!/bin/sh
case "$*" in
  "--version")
    if test -f "$AOE_TEST_RECONNECT_FLAG" && test "$AOE_SERVE_PASSPHRASE" != "$AOE_TEST_ORIGINAL_PASSPHRASE"; then
      mv "$AOE_TEST_CLIENT_PROFILE" "$AOE_TEST_HIDDEN_PROFILE" || exit 1
      rm "$AOE_TEST_RECONNECT_FLAG"
    fi
    ;;
  "status --json")
    printf '%s\n' '{"Self":{"DNSName":"fixture.tailnet.ts.net.","CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}'
    ;;
  "funnel status --json")
    if test -f "$AOE_TEST_FUNNEL_STATE"; then
      cat "$AOE_TEST_FUNNEL_STATE"
    else
      printf '{}\n'
    fi
    ;;
  "funnel --bg --yes "*)
    printf '%s\n' '{"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:'"$5"'"}}}},"AllowFunnel":{"fixture.tailnet.ts.net:443":true}}' > "$AOE_TEST_FUNNEL_STATE"
    ;;
  "funnel "*off)
    printf '{}\n' > "$AOE_TEST_FUNNEL_STATE"
    ;;
esac
exit 0
"#,
        );
        crate::harness::write_executable(&bin.join("cloudflared"), "#!/bin/sh\nexit 1\n");
        h.add_path_dir(&bin);
        h.set_env("AOE_TEST_FUNNEL_STATE", h.home_path().join("funnel.json"));
        let original = "original e2e remote credential";
        let app = app_dir_in(h.home_path());
        let reconnect_flag = h.home_path().join("fail-reconnect");
        if reconnect_fails {
            h.run_cli_ok(&["profile", "create", "client-only"]);
            h.set_env("AOE_SERVE_PASSPHRASE", original);
            h.set_env("AOE_TEST_ORIGINAL_PASSPHRASE", original);
            h.set_env("AOE_TEST_RECONNECT_FLAG", &reconnect_flag);
            h.set_env("AOE_TEST_CLIENT_PROFILE", app.join("profiles/client-only"));
            h.set_env(
                "AOE_TEST_HIDDEN_PROFILE",
                h.home_path().join("hidden-profile"),
            );
        }
        let started = h.run_cli(&[
            "--profile",
            "default",
            "serve",
            "--auth",
            "token",
            "--remote",
            "--port",
            &pick_free_port().to_string(),
            "--passphrase",
            original,
        ]);
        assert!(
            started.status.success(),
            "{}",
            String::from_utf8_lossy(&started.stderr)
        );
        let saved = app.join("serve.saved_passphrase");
        std::fs::write(&saved, original).unwrap();
        std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Unset, the TUI restart binds a random port nothing checked was free (#6362).
        let successor_port_hold = bind_saved_port(Ipv4Addr::LOCALHOST);
        let successor_port = successor_port_hold.local_addr().unwrap().port();
        std::fs::write(app.join("serve.last_port"), successor_port.to_string()).unwrap();
        let predecessor = daemon_pid(&h).unwrap();
        if reconnect_fails {
            h.spawn(&["--profile", "client-only"]);
        } else {
            h.spawn_tui_sized(120, 40);
        }
        h.wait_for_ready();
        h.send_keys("R");
        h.wait_for("Connections");
        h.send_keys("Enter");
        h.wait_for("R: restart");
        if !replacement_succeeds {
            std::fs::write(app.join(".schema_version"), "39").unwrap();
            block_workers_dir(&app.join("acp-workers"));
        }
        if reconnect_fails {
            // Replay uses default; remove only the Client's profile before successor loading.
            std::fs::write(&reconnect_flag, "").unwrap();
        }
        h.send_keys_unfenced("G");
        h.wait_for("Press Enter for a new passphrase.");
        drop(successor_port_hold);
        h.send_keys_unfenced("Enter");
        if replacement_succeeds {
            let (successor, running) =
                wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
                    let successor = daemon_pid(&h).ok_or("replacement PID not published")?;
                    let running = std::fs::read_to_string(app.join("serve.passphrase"))
                        .map_err(|error| error.to_string())?;
                    if successor != predecessor
                        && pid_alive(successor as i32)
                        && !running.trim().is_empty()
                        && running != original
                    {
                        let (port, token) = loopback_serve_endpoint(&h)?;
                        if port != successor_port {
                            return Err(format!("serve.url on port {port}, want {successor_port}"));
                        }
                        if !login_status_required(port, &token)? {
                            return Err("successor passphrase gate is not ready".to_owned());
                        }
                        Ok((successor, running))
                    } else {
                        Err("replacement has not published its credential".to_owned())
                    }
                });
            if reconnect_fails {
                h.wait_for("Serve failed");
                assert!(!app.join("profiles/client-only").exists());
                assert!(h.home_path().join("hidden-profile").is_dir());
                assert_eq!(
                    daemon_pid(&h),
                    Some(successor),
                    "ready successor disappeared after reconnect failure; screen:\n{}\nlog:\n{}",
                    h.capture_screen(),
                    std::fs::read_to_string(app.join("debug.log")).unwrap_or_default(),
                );
                assert!(pid_alive(successor as i32));
            } else {
                h.wait_for(&running);
                h.wait_for("R: restart");
            }
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), running);
            assert_original_passphrase_login(&h, &running);
        } else {
            h.wait_for("Serve failed");
            h.run_cli_err(&["serve", "--status"]);
            assert!(!pid_alive(predecessor as i32));
            assert!(daemon_pid(&h).is_none_or(|pid| !pid_alive(pid as i32)));
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), original);
        }
    }
}

#[test]
#[parallel]
fn tui_restart_preserves_an_unavailable_runtime_credential_without_using_the_saved_default() {
    use std::os::unix::fs::PermissionsExt;

    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("serve_preserved_credential");
    h.remove_env("AOE_DAEMON_URL");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.stop_daemon_on_drop();
    let bin = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::harness::write_executable(
        &bin.join("tailscale"),
        r#"#!/bin/sh
case "$*" in
  "status --json")
    printf '%s\n' '{"Self":{"DNSName":"fixture.tailnet.ts.net.","CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}'
    ;;
  "funnel status --json")
    if test -f "$AOE_TEST_FUNNEL_STATE"; then
      cat "$AOE_TEST_FUNNEL_STATE"
    else
      printf '{}\n'
    fi
    ;;
  "funnel --bg --yes "*)
    printf '%s\n' '{"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:'"$5"'"}}}},"AllowFunnel":{"fixture.tailnet.ts.net:443":true}}' > "$AOE_TEST_FUNNEL_STATE"
    ;;
  "funnel "*off)
    printf '{}\n' > "$AOE_TEST_FUNNEL_STATE"
    ;;
esac
exit 0
"#,
    );
    crate::harness::write_executable(&bin.join("cloudflared"), "#!/bin/sh\nexit 1\n");
    h.add_path_dir(&bin);
    h.set_env("AOE_TEST_FUNNEL_STATE", h.home_path().join("funnel.json"));
    let original = "original runtime credential";
    let future = "unrelated saved future default";
    h.run_cli_ok(&[
        "serve",
        "--remote",
        "--auth",
        "token",
        "--host",
        "127.0.0.1",
        "--port",
        &pick_free_port().to_string(),
        "--passphrase",
        original,
    ]);
    let predecessor = daemon_pid(&h).unwrap();
    let app = app_dir_in(h.home_path());
    let saved = app.join("serve.saved_passphrase");
    std::fs::write(&saved, future).unwrap();
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
    let running = app.join("serve.passphrase");
    let hidden = h.home_path().join("hidden-running-passphrase");
    std::fs::rename(&running, &hidden).unwrap();
    h.spawn_tui_sized(120, 40);
    h.wait_for_ready();
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("R: restart");
    let transaction = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("daemon/transaction.lock"))
        .unwrap();
    wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
        fs2::FileExt::try_lock_exclusive(&transaction).map_err(|error| error.to_string())
    });
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    h.wait_for("Elapsed:");
    assert!(!running.exists());
    std::fs::rename(&hidden, &running).unwrap();
    drop(transaction);
    wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
        let successor = daemon_pid(&h).ok_or("successor not published")?;
        if successor != predecessor && pid_alive(successor as i32) {
            Ok(())
        } else {
            Err("successor not ready".to_owned())
        }
    });
    h.wait_for("R: restart");
    assert_original_passphrase_login(&h, original);
    assert_eq!(std::fs::read_to_string(running).unwrap().trim(), original);
    assert_eq!(std::fs::read_to_string(saved).unwrap(), future);
}

/// A home whose serve state names a Daemon from another home, so the test can hold this home's
/// `lock` across that Daemon's exit.
struct HeldLock {
    target: TuiTestHarness,
    _source: TuiTestHarness,
    daemon: u32,
    lock: std::fs::File,
}

fn hold_lock_across_daemon_exit(lock: &str) -> HeldLock {
    use fs2::FileExt as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let target = TuiTestHarness::new_in_tmp("held_lock");
    let source = TuiTestHarness::new_in_tmp("held_lock_source");
    source.run_cli_ok(&["serve", "--core-only"]);
    let daemon = daemon_pid(&source).expect("the source Daemon publishes its PID");
    for path in [daemon_pid_path, daemon_launch_path] {
        std::fs::copy(path(&source), path(&target)).expect("record the source Daemon");
    }

    let app = app_dir_in(target.home_path());
    std::fs::create_dir_all(app.join("daemon")).expect("create the target daemon directory");
    std::fs::set_permissions(app.join("daemon"), std::fs::Permissions::from_mode(0o700))
        .expect("restrict the target daemon directory");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(app.join(lock))
        .expect("open the target lock");
    lock.try_lock_exclusive().expect("hold the target lock");
    HeldLock {
        target,
        _source: source,
        daemon,
        lock,
    }
}

/// A held lease refuses both commands. A held `serve.lock` refuses only the restart, whose new
/// Daemon needs it; a stop has nothing left to protect and clears the state.
#[test]
#[parallel]
fn stop_and_restart_judge_a_lock_held_past_the_deadline() {
    let lease = "another process holds the serve lifetime lease";
    for (lock, action, refusal) in [
        ("daemon/lifetime.lock", "--stop", Some(lease)),
        ("daemon/lifetime.lock", "--restart", Some(lease)),
        (
            "serve.lock",
            "--restart",
            Some("another process holds serve.lock"),
        ),
        ("serve.lock", "--stop", None),
    ] {
        let held = hold_lock_across_daemon_exit(lock);
        let state = || {
            [daemon_pid_path, daemon_launch_path].map(|path| std::fs::read(path(&held.target)).ok())
        };
        let before = state();
        assert!(before.iter().all(Option::is_some), "{lock} {action}");
        let Some(refusal) = refusal else {
            held.target.run_cli_ok(&["serve", action]);
            assert!(!pid_alive(held.daemon as i32), "{lock} {action}");
            assert_eq!(state(), [None, None], "{lock} {action}");
            continue;
        };
        let stderr = held.target.run_cli_err(&["serve", action]);
        assert!(stderr.contains(refusal), "{lock} {action}: {stderr}");
        assert_eq!(state(), before, "{lock} {action} must keep the state");
        assert!(
            !pid_alive(held.daemon as i32),
            "{lock} {action}: the authorized Daemon must still have been stopped"
        );
        if action == "--restart" {
            assert!(
                stderr.contains("AoE is stopped") && stderr.contains("`aoe serve --rollback`"),
                "{lock}: {stderr}"
            );
            drop(held.lock);
            held.target.run_cli_ok(&["serve", "--rollback"]);
            let successor = daemon_pid(&held.target).expect("rolled back Daemon PID");
            assert!(
                successor != held.daemon && pid_alive(successor as i32),
                "{lock}"
            );
        }
    }
}

/// macOS reports a Daemon as gone before it has closed the files that carry its locks.
#[test]
#[parallel]
fn restart_waits_for_locks_released_shortly_after_the_exit() {
    for lock in ["daemon/lifetime.lock", "serve.lock"] {
        let held = hold_lock_across_daemon_exit(lock);
        let debug_log = app_dir_in(held.target.home_path()).join("debug.log");
        let refused = format!("{lock} is still held after the Daemon exited; waiting");
        let mut restart = held.target.spawn_cli(&["serve", "--restart"]);
        let waited = wait_until(Duration::from_secs(20), Duration::from_millis(10), || {
            let ended = restart.try_wait().expect("restart status").is_some();
            let log = std::fs::read_to_string(&debug_log).unwrap_or_default();
            if log.contains(&refused) {
                Ok(true)
            } else if ended {
                Ok(false)
            } else {
                Err(format!("the restart has not tried {lock} yet: {log}"))
            }
        });
        drop(held.lock);
        let output = restart.wait_with_output().expect("restart output");
        assert!(
            waited && output.status.success(),
            "{lock}: waited: {waited}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let successor = daemon_pid(&held.target).expect("successor PID");
        assert_ne!(successor, held.daemon, "{lock}");
        assert!(pid_alive(successor as i32), "{lock}");
    }
}

/// Nothing may be signalled for a stop or restart that could not finish afterwards, and the
/// launch that a rollback restores must stay the one retained before it.
#[test]
#[parallel]
fn an_invalid_lock_file_leaves_the_daemon_running() {
    use std::os::unix::fs::PermissionsExt as _;

    let h = TuiTestHarness::new_in_tmp("stop_invalid_lock");
    h.run_cli_ok(&["serve", "--core-only"]);
    let app = app_dir_in(h.home_path());
    let daemon = daemon_pid(&h).expect("the Daemon publishes its PID");
    let mut retained: serde_json::Value = serde_json::from_slice(
        &std::fs::read(daemon_launch_path(&h)).expect("read the launch record"),
    )
    .expect("parse the launch record");
    retained["pid"] = 1.into();
    let credential = serde_json::json!({
        "pid": 1,
        "instance_id": retained["instance_id"],
        "passphrase": null,
    });
    let pair = [
        (app.join("serve.rollback.launch"), retained.to_string()),
        (
            app.join("serve.rollback.passphrase"),
            credential.to_string(),
        ),
    ];
    for (path, content) in &pair {
        std::fs::write(path, content).expect("retain an earlier launch");
    }
    for (lock, action) in [
        ("serve.lock", "--restart"),
        ("daemon/lifetime.lock", "--restart"),
        ("daemon/lifetime.lock", "--stop"),
        ("serve.lock", "--rollback"),
        ("daemon/lifetime.lock", "--rollback"),
    ] {
        let path = app.join(lock);
        let valid = std::fs::metadata(&path).expect("lock file").permissions();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))
            .expect("invalidate the lock file");
        let stderr = h.run_cli_err(&["serve", action]);
        std::fs::set_permissions(&path, valid).expect("restore the lock file");
        assert!(
            stderr.contains(&format!("the Daemon (PID {daemon}) was left running")),
            "{lock} {action}: {stderr}"
        );
        assert!(
            pid_alive(daemon as i32),
            "{lock} {action} stopped the Daemon"
        );
        assert_eq!(daemon_pid(&h), Some(daemon), "{lock} {action}");
        for (path, content) in &pair {
            assert_eq!(
                &std::fs::read_to_string(path).expect("read the retained pair"),
                content,
                "{lock} {action} replaced {}",
                path.display()
            );
        }
    }
    h.run_cli_ok(&["serve", "--stop"]);
}

/// Stale `serve.pid` matching the starting `aoe daemon start` process's own PID
/// (e.g. PID reuse after an unclean container restart) must succeed both for a
/// schema-current detached handoff and for a pending pre-v044 migration with a
/// malformed launch record.
#[cfg(unix)]
#[test]
#[parallel]
fn daemon_start_recovers_from_stale_self_pid_across_handoff_and_v044_recovery() {
    for pending_v044 in [false, true] {
        let mut h = TuiTestHarness::new(if pending_v044 {
            "daemon_start_stale_self_v044"
        } else {
            "daemon_start_stale_self_handoff"
        });
        h.stop_daemon_on_drop();
        let app = app_dir_in(h.home_path());
        std::fs::create_dir_all(&app).expect("create app dir");
        if pending_v044 {
            std::fs::write(app.join(".schema_version"), "43").expect("write pre-v044 schema");
            std::fs::write(app.join("serve.launch"), b"{").expect("write malformed launch");
        } else {
            std::fs::write(
                app.join(".schema_version"),
                agent_of_empires::migrations::current_schema_version().to_string(),
            )
            .expect("write current schema");
        }

        let port = pick_free_port();
        let pid_path = daemon_pid_path(&h);
        let launcher_pid_path = h.home_path().join("launcher.pid");
        let base = h.cli_command(&[]);
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(r#"printf '%s' "$$" > "$1"; printf '%s' "$$" > "$2"; shift 2; exec "$@""#)
            .arg("_")
            .arg(&pid_path)
            .arg(&launcher_pid_path)
            .arg(base.get_program())
            .args(["daemon", "start"]);
        for (key, value) in base.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        cmd.env("AOE_SERVE_PORT", port.to_string());

        let out = cmd.output().expect("run sh exec aoe daemon start");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "pending_v044={pending_v044}: aoe daemon start failed.\nstdout: {stdout}\nstderr: {stderr}"
        );

        let launcher_pid: u32 = std::fs::read_to_string(&launcher_pid_path)
            .expect("read launcher pid")
            .trim()
            .parse()
            .expect("parse launcher pid");
        let child_pid = daemon_pid(&h).expect("detached child published serve.pid");
        assert_ne!(child_pid, launcher_pid, "child must publish its own PID");
        assert!(pid_alive(child_pid as i32), "detached child must be alive");

        if pending_v044 {
            assert_eq!(
                std::fs::read_to_string(app.join(".schema_version"))
                    .expect("read migrated schema")
                    .trim(),
                agent_of_empires::migrations::current_schema_version().to_string()
            );
            let quarantined = std::fs::read_dir(&app)
                .expect("read app dir")
                .filter_map(Result::ok)
                .any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("serve.launch.quarantine-")
                        && std::fs::read(entry.path()).ok().as_deref() == Some(b"{".as_slice())
                });
            assert!(quarantined, "malformed serve.launch must be quarantined");
        }

        h.run_cli_ok(&["serve", "--stop"]);
    }
}
