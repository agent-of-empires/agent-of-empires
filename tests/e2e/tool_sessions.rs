//! E2E coverage for the [tools.*] feature (background tools, attach and cleanup
//! against a real agent session), the terminals the Daemon opens for a Client,
//! and native attach.

use serial_test::parallel;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

/// Append a `[tools.*]` block to the harness's pre-seeded config.toml.
fn append_tools_config(h: &TuiTestHarness, body: &str) {
    let path = app_dir_in(h.home_path()).join("config.toml");
    let existing = fs::read_to_string(&path).expect("read pre-seeded config.toml");
    fs::write(&path, format!("{existing}\n{body}\n")).expect("write tools config");
}

/// List tmux session names on a specific socket. Tool sessions spawned by
/// `aoe` while running inside the harness's tmux land on the harness's
/// per-test socket (because `TMUX` env points there), so callers pass
/// the harness's socket here to verify creation and sweep.
fn list_tmux_sessions_on(socket: &std::path::Path) -> Vec<String> {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

/// Defensive teardown for any tool tmux session that survived a test
/// (e.g., when the test panics before the cleanup assertion).
fn kill_lingering_tool_sessions_on(socket: &std::path::Path, prefix_marker: &str) {
    for name in list_tmux_sessions_on(socket) {
        if name.starts_with("aoe_dev_tool_") && name.contains(prefix_marker) {
            let _ = Command::new("tmux")
                .arg("-S")
                .arg(socket)
                .args(["kill-session", "-t", &name])
                .output();
        }
    }
}

fn shell_quote_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn wait_for_file_contents(path: &Path, timeout: Duration) -> String {
    let start = Instant::now();
    loop {
        if let Ok(contents) = fs::read_to_string(path) {
            if !contents.trim().is_empty() {
                return contents;
            }
        }
        if start.elapsed() >= timeout {
            panic!("timed out waiting for {}", path.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait until the daemon has published `generation` with no live lifecycle
/// reservation for `id`.
///
/// This test process writes `sessions.json` directly, so the row only reaches
/// the daemon's canonical in-memory state through its debounced disk watch.
/// A mutation issued before that convergence is rejected as superseded, so
/// callers that write the file out of process must wait for it first.
async fn wait_for_lifecycle_published(
    http: &reqwest::Client,
    id: &str,
    generation: u64,
    timeout: Duration,
) {
    let start = Instant::now();
    loop {
        let snapshot: agent_of_empires::daemon::RuntimeSnapshot = http
            .get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let published = snapshot
            .contents
            .sessions
            .iter()
            .find(|value| value.id == id)
            .expect("session missing from the published snapshot");
        if published.lifecycle_generation == generation && published.lifecycle_reservation.is_none()
        {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "generation {generation} without a reservation was not published"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
#[parallel]
fn test_background_tool_runs_without_tmux_session_or_preview_switch() {
    require_tmux!();

    let mut h = TuiTestHarness::new("tool_background_run");
    let output_path = h.home_path().join("background-tool-pwd.txt");
    append_tools_config(
        &h,
        &format!(
            r#"
[tools.bgpwd]
command = "pwd > {}"
hotkey = "Alt+b"
background = true
"#,
            shell_quote_path(&output_path),
        ),
    );

    let project = h.project_path();
    let expected_project = fs::canonicalize(&project).expect("canonicalize project path");
    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "BackgroundToolSession",
    ]);
    assert!(
        add.status.success(),
        "aoe add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let sessions_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    let sessions_str = fs::read_to_string(&sessions_path).expect("read sessions.json");
    let sessions: serde_json::Value =
        serde_json::from_str(&sessions_str).expect("parse sessions.json");
    let session_id = sessions[0]["id"]
        .as_str()
        .expect("session id present in sessions.json")
        .to_string();
    let id_suffix = &session_id[..session_id.len().min(8)];
    let harness_sock = h.home_path().join("tmux.sock");
    kill_lingering_tool_sessions_on(&harness_sock, id_suffix);

    h.spawn_tui();
    h.wait_for("BackgroundToolSession");

    h.send_keys("C-k");
    h.wait_for("Commands");
    h.type_text("bgpwd");
    h.wait_for("Run: bgpwd");
    h.send_keys("Enter");
    let contents = wait_for_file_contents(&output_path, Duration::from_secs(5));
    assert_eq!(contents.trim(), expected_project.to_string_lossy());
    h.assert_screen_not_contains("Tool: bgpwd");

    fs::remove_file(&output_path).expect("remove palette output");
    h.send_keys("M-b");
    let contents = wait_for_file_contents(&output_path, Duration::from_secs(5));
    assert_eq!(contents.trim(), expected_project.to_string_lossy());
    h.assert_screen_not_contains("Tool: bgpwd");

    fs::remove_file(&output_path).expect("remove hotkey output");
    h.send_keys("\\;");
    h.wait_for("Tool Sessions");
    h.assert_screen_contains("[bg]");
    h.send_keys("Enter");
    let contents = wait_for_file_contents(&output_path, Duration::from_secs(5));
    assert_eq!(contents.trim(), expected_project.to_string_lossy());
    h.assert_screen_not_contains("Tool: bgpwd");

    let sessions = list_tmux_sessions_on(&harness_sock);
    assert!(
        !sessions
            .iter()
            .any(|s| s.starts_with("aoe_dev_tool_") && s.contains(id_suffix)),
        "background tool should not create a tmux tool session. sessions seen: {:?}",
        sessions
    );
}

#[test]
#[parallel]
fn test_tool_session_full_attach_and_cleanup_roundtrip() {
    require_tmux!();

    const MARKER: &str = "TOOL_OUTPUT_ROUNDTRIP_MARKER";

    let mut h = TuiTestHarness::new("tool_roundtrip");
    append_tools_config(
        &h,
        &format!(
            r#"
[tools.echotool]
command = "while true; do echo {MARKER}; sleep 0.5; done"
hotkey = "Alt+t"
"#
        ),
    );

    let project = h.project_path();
    let add = h.run_cli(&["add", project.to_str().unwrap(), "-t", "RoundtripSession"]);
    assert!(
        add.status.success(),
        "aoe add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    // Find the session ID for the later remove + cleanup-sweep assertion.
    let sessions_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    let sessions_str = fs::read_to_string(&sessions_path).expect("read sessions.json");
    let sessions: serde_json::Value =
        serde_json::from_str(&sessions_str).expect("parse sessions.json");
    let session_id = sessions[0]["id"]
        .as_str()
        .expect("session id present in sessions.json")
        .to_string();
    let id_suffix = &session_id[..session_id.len().min(8)];

    // The harness's tmux server uses a per-test socket. Tool tmux sessions
    // spawned by aoe (running inside the harness's tmux) inherit `TMUX` and
    // land on the *same* socket, not the system default. We inspect and
    // clean up on that socket.
    let harness_sock = h.home_path().join("tmux.sock");

    // Defensive: kill any stale tool sessions from a previous aborted run.
    kill_lingering_tool_sessions_on(&harness_sock, id_suffix);

    h.spawn_tui();
    h.wait_for("RoundtripSession");
    h.wait_for_runtime_ready();

    // Press the configured hotkey (Alt+t). tmux's send-keys grammar
    // names Alt-modified keys as `M-<key>`.
    h.send_keys("M-t");

    h.wait_for("Tool: echotool");
    // Tool activation itself prepares the daemon-owned preview pane. A header
    // alone says nothing about canonical readiness or whether a pane exists.
    h.wait_for(MARKER);
    let owned = h
        .tmux()
        .args([
            "list-sessions",
            "-F",
            "#{session_name}|#{@aoe_kind}|#{@aoe_tool_owner}",
        ])
        .output()
        .expect("inspect prepared tool ownership");
    assert!(
        owned.status.success(),
        "tool ownership scan failed: {}",
        String::from_utf8_lossy(&owned.stderr)
    );
    let owner = serde_json::to_string(&(&session_id, "echotool")).unwrap();
    let owned = String::from_utf8(owned.stdout).unwrap();
    let targets: Vec<_> = owned
        .lines()
        .filter_map(|line| {
            let (name, metadata) = line.split_once('|')?;
            let (kind, observed_owner) = metadata.split_once('|')?;
            (kind == "tool" && observed_owner == owner).then_some(name)
        })
        .collect();
    assert_eq!(targets.len(), 1, "expected one exact owned tool: {owned}");
    let tool_target = targets[0];

    let resume = h.terminal_resume_sequence();
    h.send_keys("Tab");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let output = h
            .tmux()
            .args(["list-clients", "-F", "#{client_session}"])
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        let clients = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
        if clients.lines().any(|name| name == tool_target) {
            Ok(())
        } else {
            Err(format!(
                "Tool client is not attached to {tool_target}: {clients}\n{}",
                h.capture_screen()
            ))
        }
    });
    h.wait_for(MARKER);
    // Detach the native tmux client before fencing the outer TUI's resumed input.
    h.send_keys_unfenced("C-b");
    h.send_keys_unfenced("d");
    h.wait_for_terminal_resume(resume);

    h.wait_for(MARKER);

    // Esc returns to the structured view.
    h.send_keys("Escape");
    h.wait_for_absent("Tool: echotool", Duration::from_secs(5));

    // The tool tmux session should still exist on the harness socket
    // until we remove the parent agent session.
    let pre_remove = list_tmux_sessions_on(&harness_sock);
    assert!(
        pre_remove
            .iter()
            .any(|s| s.starts_with("aoe_dev_tool_") && s.contains(id_suffix)),
        "expected a live aoe_dev_tool_* session matching id suffix {} before removal. \
         sessions seen: {:?}",
        id_suffix,
        pre_remove
    );

    // The shared Core remains available to CLI removal after the TUI exits.
    h.send_keys("q");
    h.wait_for("Quit Agent of Empires");
    h.send_keys("y");
    h.wait_for_exit(Duration::from_secs(5));

    // Run removal against the harness socket containing the tool panes.
    let aoe_binary = env!("CARGO_BIN_EXE_aoe");
    let remove = Command::new(aoe_binary)
        .args(["remove", &session_id, "--force"])
        .env("HOME", h.home_path())
        .env("XDG_CONFIG_HOME", h.home_path().join(".config"))
        .env("AOE_TMUX_SOCKET", &harness_sock)
        .env("AOE_E2E_FAKE_AGENT", "1")
        .env_remove("AGENT_OF_EMPIRES_DEBUG")
        .env_remove("AOE_LOG_LEVEL")
        .output()
        .expect("run aoe remove");
    assert!(
        remove.status.success(),
        "aoe remove failed: {}",
        String::from_utf8_lossy(&remove.stderr)
    );

    // Verify the sweep landed.
    let post_remove = list_tmux_sessions_on(&harness_sock);
    let leaked: Vec<_> = post_remove
        .iter()
        .filter(|s| s.starts_with("aoe_dev_tool_") && s.contains(id_suffix))
        .collect();
    assert!(
        leaked.is_empty(),
        "tool sessions leaked after `aoe remove`: {:?}",
        leaked
    );

    // Belt-and-suspenders: clean up anything else we created, in case
    // the assertion above passes but other state hangs around.
    kill_lingering_tool_sessions_on(&harness_sock, id_suffix);
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_auxiliary_ensure_uses_fresh_context_and_refuses_purge() {
    use agent_of_empires::session::{Instance, LifecycleOperation, Status};
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("native_tool_ensure");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let app = app_dir_in(h.home_path());
    let first_output = h.home_path().join("first-tool-cwd");
    let second_output = h.home_path().join("second-tool-cwd");
    let command = |output: &Path| format!("pwd > {}; exec sleep 120", shell_quote_path(output));
    let first_command = serde_json::to_string(&command(&first_output)).unwrap();
    append_tools_config(&h, &format!("[tools.\"..\"]\ncommand = {first_command}"));
    let mut row = Instance::new("native tool", h.project_path().to_str().unwrap());
    row.status = Status::Stopped;
    row.terminal_info = Some(agent_of_empires::session::TerminalInfo { created: true });
    let rows_path = app.join("profiles/default/sessions.json");
    let session_id = row.id.clone();
    let load_committed = || {
        let rows: Vec<Instance> = serde_json::from_slice(&fs::read(&rows_path).unwrap()).unwrap();
        rows.into_iter()
            .find(|value| value.id == session_id)
            .unwrap()
    };
    let persist = |row: &Instance| {
        let mut pending = tempfile::NamedTempFile::new_in(rows_path.parent().unwrap()).unwrap();
        std::io::Write::write_all(&mut pending, &serde_json::to_vec(&[row]).unwrap()).unwrap();
        pending.persist(&rows_path).unwrap();
    };
    persist(&row);
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let epoch = sdk.runtime_info().await.unwrap().epoch;
    let http = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let inspect_pane = |name: &str| {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args([
                "display-message",
                "-p",
                "-t",
                &format!("={name}:^.0"),
                "#{pane_pid}\t#{pane_width}\t#{pane_height}\t#{pane_current_path}",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let host_url = format!("http://localhost/api/sessions/{}/terminal", row.id);
    let ensure_host = || {
        http.post(&host_url)
            .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({"size": {"cols": 71, "rows": 29}}))
            .send()
    };
    let host = ensure_host().await.unwrap();
    assert_eq!(
        host.status(),
        reqwest::StatusCode::CREATED,
        "a persisted cache flag is not a live terminal"
    );
    assert!(host
        .headers()
        .contains_key(agent_of_empires::daemon::RUNTIME_REVISION_HEADER));
    let host: serde_json::Value = host.json().await.unwrap();
    let host_name = host["tmux_session"].as_str().unwrap();
    let original_host = inspect_pane(host_name);
    assert_eq!(original_host.split('\t').nth(1), Some("71"));
    assert_eq!(original_host.split('\t').nth(2), Some("29"));
    // Inject only the stale cache flag, never roll back an authoritative generation.
    row = load_committed();
    row.terminal_info = None;
    persist(&row);
    let ensured_host = sdk
        .ensure_terminal(
            &row.id,
            0,
            &agent_of_empires::daemon::StartSessionBody::default(),
            &epoch,
        )
        .await
        .unwrap();
    assert!(matches!(
        ensured_host.outcome.status,
        agent_of_empires::daemon::TerminalTargetStatus::Exists
    ));
    assert_eq!(ensured_host.outcome.tmux_session, host_name);
    assert_eq!(inspect_pane(host_name), original_host);
    let durable: Vec<Instance> = serde_json::from_slice(&fs::read(&rows_path).unwrap()).unwrap();
    assert!(
        durable[0].has_terminal(),
        "terminal creation was not committed"
    );
    row = durable
        .into_iter()
        .find(|value| value.id == session_id)
        .unwrap();
    let url = format!("http://localhost/api/sessions/{}/tools/ensure", row.id);
    let ensure = || {
        http.post(&url)
            .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({"tool_name": "..", "size": {"cols": 91, "rows": 27}}))
            .send()
    };
    let injected = http
        .post(&url)
        .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
        .json(&serde_json::json!({"tool_name": "..", "command": "exit 0", "cwd": "/"}))
        .send()
        .await
        .unwrap();
    assert_eq!(injected.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let response = ensure().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers()[agent_of_empires::daemon::RUNTIME_EPOCH_HEADER],
        epoch
    );
    assert!(response
        .headers()
        .contains_key(agent_of_empires::daemon::RUNTIME_REVISION_HEADER));
    let target: serde_json::Value = response.json().await.unwrap();
    let name = target["tmux_session"].as_str().unwrap();
    let pane = || inspect_pane(name);
    assert_eq!(
        wait_for_file_contents(&first_output, Duration::from_secs(5)).trim(),
        row.project_path
    );
    let original_pane = pane();
    assert_eq!(
        original_pane.split('\t').nth(1),
        Some("91"),
        "target {name}: {original_pane:?}"
    );
    assert_eq!(original_pane.split('\t').nth(2), Some("27"));
    row = load_committed();
    let generation = row
        .try_acquire_lifecycle_reservation(
            LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            agent_of_empires::time::Timestamp::now(),
        )
        .unwrap();
    persist(&row);
    assert_eq!(
        ensure().await.unwrap().status(),
        reqwest::StatusCode::CONFLICT
    );
    assert_eq!(
        ensure_host().await.unwrap().status(),
        reqwest::StatusCode::CONFLICT
    );
    let refused_stop = http
        .post(format!(
            "http://localhost/api/sessions/{}/auxiliary/stop",
            row.id
        ))
        .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
        .json(&serde_json::json!({"kind": "host", "index": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused_stop.status(), reqwest::StatusCode::CONFLICT);
    let refused_pair = http
        .delete(format!(
            "http://localhost/api/sessions/{}/terminal?index=1",
            row.id
        ))
        .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
        .send()
        .await
        .unwrap();
    assert_eq!(refused_pair.status(), reqwest::StatusCode::CONFLICT);
    let stream = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let websocket = tokio_tungstenite::client_async(
        format!("ws://localhost/sessions/{}/terminal/live-ws", row.id),
        stream,
    )
    .await;
    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = websocket else {
        panic!("a reserved purge admitted a host-terminal WebSocket");
    };
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(inspect_pane(host_name), original_host);
    assert_eq!(pane(), original_pane);
    row = load_committed();
    row.release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, generation);
    persist(&row);
    wait_for_lifecycle_published(&http, &row.id, generation, Duration::from_secs(10)).await;
    let config_path = app.join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace(
            &first_command,
            &serde_json::to_string(&command(&second_output)).unwrap(),
        ),
    )
    .unwrap();
    let ensured = sdk
        .ensure_tool(
            &row.id,
            &agent_of_empires::daemon::EnsureToolBody {
                tool_name: "..".into(),
                size: None,
                adoption: None,
                only_if_running: false,
            },
            &epoch,
        )
        .await
        .unwrap();
    assert_eq!(ensured.outcome.tmux_session, name);
    assert_eq!(pane(), original_pane);
    assert!(
        !second_output.exists(),
        "ensure restarted a live tool after configuration changed"
    );
    let renamed = agent_of_empires::tmux::ToolSession::generate_name(&row.id, "Renamed", "..");
    let rename = |from: &str, to: &str| {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args(["rename-session", "-t", &format!("={from}:"), to])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    rename(name, &renamed);
    let renamed_receipt = sdk
        .ensure_tool(
            &row.id,
            &agent_of_empires::daemon::EnsureToolBody {
                tool_name: "..".into(),
                size: None,
                adoption: None,
                only_if_running: false,
            },
            &epoch,
        )
        .await
        .unwrap();
    assert_eq!(renamed_receipt.outcome.tmux_session, renamed);
    let snapshot: agent_of_empires::daemon::RuntimeSnapshot = http
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot.cursor.epoch, epoch);
    assert!(snapshot.cursor.revision >= renamed_receipt.cursor.revision);
    let published = snapshot
        .contents
        .sessions
        .iter()
        .find(|item| item.id == row.id)
        .unwrap();
    for (target, expected_name) in [
        (
            agent_of_empires::session::AuxiliaryTarget::Host { index: 0 },
            host_name,
        ),
        (
            agent_of_empires::session::AuxiliaryTarget::Tool {
                tool_name: "..".into(),
            },
            renamed.as_str(),
        ),
    ] {
        let observed = published
            .auxiliary
            .iter()
            .find(|item| item.target == target)
            .unwrap();
        assert_eq!(
            observed.pane.state,
            agent_of_empires::session::PanePresence::Alive
        );
        assert_eq!(observed.pane.tmux_session.as_deref(), Some(expected_name));
    }
    rename(&renamed, name);
    assert_eq!(pane(), original_pane);
    let killed = Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args(["kill-session", "-t", &format!("={name}")])
        .output()
        .unwrap();
    assert!(killed.status.success());
    let fresh = h.project_path().join("fresh-tool-cwd");
    fs::create_dir(&fresh).unwrap();
    row = load_committed();
    row.project_path = fresh.to_string_lossy().into_owned();
    persist(&row);
    let recreated = sdk
        .ensure_tool(
            &row.id,
            &agent_of_empires::daemon::EnsureToolBody {
                tool_name: "..".into(),
                size: None,
                adoption: None,
                only_if_running: false,
            },
            &epoch,
        )
        .await
        .unwrap();
    assert_eq!(recreated.outcome.tmux_session, name);
    assert_eq!(
        wait_for_file_contents(&second_output, Duration::from_secs(5)).trim(),
        row.project_path
    );
    assert_eq!(
        pane().trim().rsplit('\t').next(),
        Some(row.project_path.as_str())
    );
    let sent = Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args([
            "send-keys",
            "-t",
            &format!("={host_name}:^.0"),
            "exit",
            "Enter",
        ])
        .output()
        .unwrap();
    assert!(sent.status.success());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let dead = Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args([
                "display-message",
                "-p",
                "-t",
                &format!("={host_name}:^.0"),
                "#{pane_dead}",
            ])
            .output()
            .unwrap();
        assert!(dead.status.success());
        if dead.stdout == b"1\n" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "host shell did not exit"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    row = load_committed();
    row.terminal_info = None;
    persist(&row);
    let snapshot = || async {
        http.get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<agent_of_empires::daemon::RuntimeSnapshot>()
            .await
            .unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while snapshot()
        .await
        .contents
        .sessions
        .iter()
        .find(|value| value.id == row.id)
        .unwrap()
        .has_terminal
    {
        assert!(
            std::time::Instant::now() < deadline,
            "cleared terminal flag was not reflected"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stream = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let (mut websocket, response) = tokio_tungstenite::client_async(
        format!("ws://localhost/sessions/{}/terminal/live-ws", row.id),
        stream,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SWITCHING_PROTOCOLS);
    assert!(
        snapshot()
            .await
            .contents
            .sessions
            .iter()
            .find(|value| value.id == row.id)
            .unwrap()
            .has_terminal,
        "WebSocket recovery granted access before publishing the terminal commit"
    );
    let revived_host = inspect_pane(host_name);
    assert_ne!(
        revived_host.split('\t').next(),
        original_host.split('\t').next()
    );
    assert_eq!(
        revived_host.trim().rsplit('\t').next(),
        Some(row.project_path.as_str())
    );
    websocket.close(None).await.unwrap();
    let mut stored: Vec<Instance> = serde_json::from_slice(&fs::read(&rows_path).unwrap()).unwrap();
    let container_row = &mut stored[0];
    container_row.sandbox_info = Some(agent_of_empires::session::SandboxInfo {
        enabled: true,
        container_id: None,
        image: "unused-existing-pane".into(),
        container_name: agent_of_empires::containers::DockerContainer::generate_name(
            &container_row.id,
        ),
        extra_env: None,
        custom_instruction: None,
        provider: None,
        container_workdir: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        workspace_root_identity: None,
    });
    persist(container_row);
    let container_name = container_row
        .container_terminal_tmux_session_indexed(0)
        .unwrap()
        .name()
        .to_owned();
    // Existing-pane admission must not require a container backend.
    let created = Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args(["new-session", "-d", "-s", &container_name, "exec sleep 120"])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let original_container = inspect_pane(&container_name);
    let target = sdk
        .ensure_container_terminal(
            &container_row.id,
            0,
            &agent_of_empires::daemon::StartSessionBody::default(),
            &epoch,
        )
        .await
        .unwrap();
    assert_eq!(target.outcome.tmux_session, container_name);
    assert!(matches!(
        target.outcome.status,
        agent_of_empires::daemon::TerminalTargetStatus::Exists
    ));
    let generation = container_row
        .try_acquire_lifecycle_reservation(
            LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            agent_of_empires::time::Timestamp::now(),
        )
        .unwrap();
    persist(container_row);
    let refused = http
        .post(format!(
            "http://localhost/api/sessions/{}/container-terminal",
            container_row.id
        ))
        .header(agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, &epoch)
        .json(&agent_of_empires::daemon::StartSessionBody::default())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let stream = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let websocket = tokio_tungstenite::client_async(
        format!(
            "ws://localhost/sessions/{}/container-terminal/live-ws",
            container_row.id
        ),
        stream,
    )
    .await;
    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = websocket else {
        panic!("a reserved purge admitted a container-terminal WebSocket");
    };
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(inspect_pane(&container_name), original_container);
    container_row.release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, generation);
    container_row.sandbox_info = None;
    persist(container_row);
}

#[test]
#[parallel]
fn native_attach_has_one_input_reader_and_survives_peer_delete_on_detach() {
    use crate::harness::wait_until;
    use agent_of_empires::tmux::{Session, TerminalSession, ToolSession};
    for kind in ["agent", "terminal", "tool"] {
        require_tmux!();
        let mut h = TuiTestHarness::new(&format!("attach_reader_{kind}"));
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        h.set_env("SHELL", "/bin/sh");
        h.set_env("DISPLAY", "daemon-display");
        h.stop_daemon_on_drop();
        let receipt = h.home_path().join("child-input.receipt");
        let bin = h.install_path_command("fake-agent");
        let script = format!("#!/bin/sh\nprintf 'HANDOFF_CHILD_READY\\n'\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> {}; done\n", shell_quote_path(&receipt));
        fs::write(bin.join("fake-agent"), &script).unwrap();
        let tools = h.install_path_command("handoffprobe");
        fs::write(tools.join("handoffprobe"), &script).unwrap();
        append_tools_config(
            &h,
            "[tools.handoffprobe]\ncommand = \"handoffprobe\"\nhotkey = \"Alt+t\"",
        );
        let project = h.project_path();
        let peer = h.add_session(&[project.to_str().unwrap(), "-t", "DeleteWhileAttached"]);
        let id = h.add_session(&[project.to_str().unwrap(), "-t", "ExactAttachTarget"]);
        h.run_cli_ok(&["session", "start", &id]);
        let agent = format!("={}", Session::generate_name(&id, "ExactAttachTarget"));
        tmux_output(
            &h,
            &[
                "set-option",
                "-g",
                "update-environment",
                "DISPLAY",
                ";",
                "set-environment",
                "-t",
                &agent,
                "DISPLAY",
                "daemon-display",
            ],
        );
        h.set_env("DISPLAY", "client-display");
        h.spawn_tui();
        h.wait_for_runtime_ready();
        h.send_keys("/");
        h.type_text("ExactAttachTarget");
        h.send_keys("Enter");
        let resume = h.terminal_resume_sequence();
        let target = match kind {
            "agent" => {
                h.send_keys_unfenced("Tab");
                Session::generate_name(&id, "ExactAttachTarget")
            }
            "terminal" => {
                h.send_keys_unfenced("T");
                TerminalSession::generate_name(&id, "ExactAttachTarget")
            }
            "tool" => {
                h.send_keys("M-t");
                h.send_keys_unfenced("Tab");
                ToolSession::generate_name(&id, "ExactAttachTarget", "handoffprobe")
            }
            _ => unreachable!(),
        };
        wait_until(Duration::from_secs(15), Duration::from_millis(20), || {
            let output = h
                .tmux()
                .args(["list-clients", "-F", "#{client_session}"])
                .output()
                .map_err(|error| error.to_string())?;
            let clients = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
            clients
                .lines()
                .any(|name| name == target)
                .then_some(())
                .ok_or_else(|| format!("no native client attached to {target}: {clients}"))
        });
        assert_eq!(
            tmux_output(
                &h,
                &["show-environment", "-t", &format!("={target}"), "DISPLAY"]
            ),
            "DISPLAY=daemon-display",
            "{kind} attach replaced the Daemon's session environment"
        );
        if kind != "terminal" {
            h.wait_for("HANDOFF_CHILD_READY");
        }
        let pane_rows = || -> Result<(u16, u16), String> {
            let output = h
                .tmux()
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    &format!("={target}:^"),
                    "#{window_height} #{pane_height}",
                ])
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            let text = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
            let values = text
                .split_whitespace()
                .map(|value| value.parse::<u16>().map_err(|error| error.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            match values.as_slice() {
                [window, pane] => Ok((*window, *pane)),
                _ => Err(format!("invalid native geometry: {text}")),
            }
        };
        if kind == "agent" {
            let border = h
                .tmux()
                .args([
                    "set-option",
                    "-w",
                    "-t",
                    &format!("={target}:^"),
                    "pane-border-status",
                    "top",
                ])
                .output()
                .unwrap();
            assert!(border.status.success(), "{border:?}");
            wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
                let (window, pane) = pane_rows()?;
                (window == pane + 1)
                    .then_some(())
                    .ok_or_else(|| format!("expected real border chrome: {window} {pane}"))
            });
        }
        if kind == "terminal" {
            h.send_keys_unfenced(&format!(
                "printf 'child-input-once\\n' > {}",
                shell_quote_path(&receipt)
            ));
        } else {
            h.send_keys_unfenced("child-input-once");
        }
        h.send_keys_unfenced("Enter");
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            let bytes = fs::read_to_string(&receipt).map_err(|error| error.to_string())?;
            (bytes == "child-input-once\n").then_some(()).ok_or(bytes)
        });
        h.run_cli_ok(&["remove", &peer, "--purge", "--force"]);
        let sessions = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
        let committed: Vec<agent_of_empires::session::Instance> =
            serde_json::from_slice(&fs::read(&sessions).unwrap()).unwrap();
        assert!(!committed.iter().any(|row| row.id == peer));
        h.send_keys_unfenced("C-b");
        h.send_keys_unfenced("d");
        h.wait_for_terminal_resume(resume);
        h.wait_for_runtime_ready();
        if kind == "agent" {
            // The harness uses a 100x30 compact viewport: two preview borders
            // and one footer leave 27 content rows. Pane-border-status consumes
            // one additional tmux window row, not one preview content row.
            let content_rows = h.capture_screen().lines().count() as u16 - 3;
            wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
                let observed = pane_rows()?;
                (observed == (content_rows + 1, content_rows))
                    .then_some(())
                    .ok_or_else(|| format!("preview content {content_rows}, geometry {observed:?}"))
            });
        }
        h.send_keys("Escape");
        h.send_paste("post-attach-draft-is-owned-by-tui");
        h.wait_for("post-attach-draft-is-owned-by-tui");
        assert_eq!(
            fs::read_to_string(&receipt).unwrap(),
            "child-input-once\n",
            "resumed paste must not leak into former native child"
        );
        h.send_keys("Escape");
        h.assert_screen_contains("ExactAttachTarget");
        h.assert_screen_not_contains("DeleteWhileAttached");
    }
}

fn tmux_output(h: &TuiTestHarness, args: &[&str]) -> String {
    let output = h.tmux().args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
#[parallel]
fn native_attach_switches_an_existing_client_without_updating_environment() {
    use crate::harness::wait_until;
    use agent_of_empires::tmux::Session;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("switch_attach_environment");
    h.set_env("SHELL", "/bin/sh");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("fake-agent");
    fs::write(
        bin.join("fake-agent"),
        "#!/bin/sh\nwhile IFS= read -r line; do printf 'received:%s\\n' \"$line\"; done\n",
    )
    .unwrap();
    let title = "Switch Attach";
    let id = h.add_session(&[h.project_path().to_str().unwrap(), "-t", title]);
    h.run_cli_ok(&["session", "start", &id]);
    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for(title);

    let target = Session::generate_name(&id, title);
    let agent = format!("={target}:");
    tmux_output(
        &h,
        &[
            "set-option",
            "-t",
            &agent,
            "update-environment",
            "DISPLAY",
            ";",
            "set-environment",
            "-t",
            &agent,
            "DISPLAY",
            "daemon-display",
        ],
    );
    let sessions = tmux_output(&h, &["list-sessions", "-F", "#{session_name}"]);
    let tui = sessions.lines().find(|name| *name != target).unwrap();
    let socket = shell_quote_path(&h.home_path().join("tmux.sock"));
    let origin = shell_quote_path(Path::new(tui));
    h.tmux_new_detached(
        "switch-input",
        &format!("exec env -u TMUX -u TMUX_PANE DISPLAY=client-display tmux -S {socket} attach-session -t {origin}"),
    );
    let attached = |session: &str| {
        wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            let clients = tmux_output(
                &h,
                &["list-clients", "-F", "#{client_session} #{client_pid}"],
            );
            clients
                .strip_prefix(&format!("{session} "))
                .and_then(|pid| pid.parse::<u32>().ok())
                .ok_or(clients)
        })
    };
    let pid = attached(tui);
    h.send_session_keys("switch-input", "Tab");
    assert_eq!(
        attached(&target),
        pid,
        "expected the existing tmux client to switch"
    );
    assert_eq!(
        tmux_output(&h, &["show-environment", "-t", &agent, "DISPLAY"]),
        "DISPLAY=daemon-display"
    );

    h.send_session_keys("switch-input", "switched-input");
    h.send_session_keys("switch-input", "Enter");
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let screen = h.capture_session_screen(&target);
        screen
            .contains("received:switched-input")
            .then_some(())
            .ok_or(screen)
    });
}

#[test]
#[parallel]
fn native_agent_attach_survives_daemon_stop() {
    use crate::harness::wait_until;
    use agent_of_empires::tmux::Session;
    use fs2::FileExt;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("native_attach_daemon_stop");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.set_env("SHELL", "/bin/sh");
    h.stop_daemon_on_drop();
    let receipt = h.home_path().join("child-input.receipt");
    let bin = h.install_path_command("fake-agent");
    let script = format!(
        r#"#!/bin/sh
printf 'HANDOFF_CHILD_READY\n'
while IFS= read -r line; do
    case "$line" in
        handoff-drain) printf 'HANDOFF_INPUT_DRAINED\n' ;;
        *) printf '%s\n' "$line" >> {} ;;
    esac
done
"#,
        shell_quote_path(&receipt)
    );
    fs::write(bin.join("fake-agent"), script).unwrap();
    let title = "NativeDaemonStop";
    let project = h.project_path();
    let id = h.add_session(&[project.to_str().unwrap(), "-t", title]);
    h.run_cli_ok(&["session", "start", &id]);
    h.spawn_tui();
    h.wait_for(title);
    h.wait_for_runtime_ready();

    let target = format!("={}", Session::generate_name(&id, title));
    let native_client = || {
        let output = h
            .tmux()
            .args([
                "list-clients",
                "-t",
                &target,
                "-F",
                "#{client_pid} #{client_name}",
            ])
            .output()
            .expect("list clients on the harness socket");
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        let clients = String::from_utf8_lossy(&output.stdout);
        let (pid, name) = clients
            .trim()
            .split_once(' ')
            .filter(|(_, name)| !name.is_empty() && !name.contains('\n'))
            .ok_or_else(|| format!("expected one native client on {target}, got {clients:?}"))?;
        let pid = pid.parse::<u32>().map_err(|error| error.to_string())?;
        Ok((pid, name.to_owned()))
    };
    let resume = h.terminal_resume_sequence();
    // Tab attaches tmux; Enter opens live mode.
    h.send_keys_unfenced("Tab");
    let attached = wait_until(
        Duration::from_secs(10),
        Duration::from_millis(20),
        native_client,
    );
    h.wait_for("HANDOFF_CHILD_READY");

    let app = app_dir_in(h.home_path());
    let daemon_pid: u32 = fs::read_to_string(app.join("serve.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let lifetime = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("daemon/lifetime.lock"))
        .unwrap();
    assert_eq!(
        lifetime.try_lock_exclusive().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(
        stopped.contains(&format!("Stopped aoe serve daemon (PID {daemon_pid})")),
        "{stopped}"
    );
    lifetime
        .try_lock_exclusive()
        .expect("stopped Daemon still owns the harness namespace");
    drop(lifetime);
    assert_eq!(
        native_client().as_ref(),
        Ok(&attached),
        "native client changed after stop"
    );
    let input = "native-input-after-daemon-stop";
    h.send_keys_unfenced(input);
    h.send_keys_unfenced("Enter");
    wait_for_file_contents(&receipt, Duration::from_secs(10));

    assert_eq!(
        native_client().as_ref(),
        Ok(&attached),
        "native client changed before detach"
    );
    let detached = h
        .tmux()
        .args(["detach-client", "-t", &attached.1])
        .output()
        .expect("detach native client");
    assert!(
        detached.status.success(),
        "detach native client {attached:?}: {}",
        String::from_utf8_lossy(&detached.stderr)
    );
    h.wait_for_terminal_resume(resume);
    h.wait_for("[ r Reconnect ]");
    assert_eq!(
        h.terminal_resume_sequence(),
        resume + 1,
        "unexpected terminal handoff before returning to Home"
    );
    let screen = h.capture_screen();
    assert!(
        screen.contains("[ r Reconnect ]") && !screen.contains(title),
        "{screen}"
    );

    // Fence the agent's read loop after detach closes the native input path.
    let pane = format!("{target}:^");
    h.send_session_keys(&pane, "handoff-drain");
    h.send_session_keys(&pane, "Enter");
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let screen = h.capture_session_screen(&pane);
        screen
            .contains("HANDOFF_INPUT_DRAINED")
            .then_some(())
            .ok_or(screen)
    });
    assert_eq!(fs::read_to_string(&receipt).unwrap(), format!("{input}\n"));
}
