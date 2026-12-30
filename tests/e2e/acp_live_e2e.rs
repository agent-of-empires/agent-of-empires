//! Structured sessions against a live daemon and the Node fake ACP agent
//! (`web/tests/helpers/fakeAcpAgent.mjs`), whose `permission_request` entries
//! gate the turn until the client decides.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{
    app_dir_in, init_git_repo, require_node, require_tmux, wait_until, TuiTestHarness,
};

const APPROVAL_SCRIPT: &str = r#"{
  "turns": [
    {
      "updates": [
        {
          "sessionUpdate": "permission_request",
          "toolCall": { "toolCallId": "approval-tool", "title": "Edit a file", "kind": "edit" }
        }
      ],
      "stopReason": "end_turn"
    }
  ]
}"#;

/// Start the fake agent with `script`, a daemon, and a structured session whose
/// worker has accepted `prompt`.
fn live_session(name: &str, script: &str, prompt: &str) -> (TuiTestHarness, String) {
    let h = TuiTestHarness::new_acp(name, script);
    let (_, session_id) = h.start_structured_session(name);
    h.prompt_until_accepted(&session_id, prompt, Duration::from_secs(30));
    (h, session_id)
}

/// Options that all share `allow_once` (pi's `ask_user_question`) make `a` open
/// a picker, and the agent receives the option the user lands on (#3741).
#[test]
#[parallel]
fn tui_acp_answers_an_option_list_approval_with_live_daemon() {
    require_tmux!();
    require_node!();
    // `echoDecision` echoes the received option id into the transcript.
    const QUESTION_SCRIPT: &str = r#"{
  "turns": [
    {
      "updates": [
        {
          "sessionUpdate": "permission_request",
          "toolCall": {
            "toolCallId": "pi-ui-1",
            "title": "Pick an option",
            "kind": "other"
          },
          "options": [
            { "optionId": "choice-0", "name": "Option Alpha", "kind": "allow_once" },
            { "optionId": "choice-1", "name": "Option Bravo", "kind": "allow_once" },
            { "optionId": "choice-2", "name": "Option Charlie", "kind": "allow_once" },
            { "optionId": "choice-3", "name": "Option Delta", "kind": "allow_once" }
          ],
          "echoDecision": true
        }
      ],
      "stopReason": "end_turn"
    }
  ]
}"#;
    let (mut h, session_id) = live_session(
        "acp_option_list_approval",
        QUESTION_SCRIPT,
        "ask me something",
    );
    h.spawn(&["acp", "attach", &session_id]);

    h.wait_for("Approval 1/1 · Pick an option");
    h.wait_for("a answer");
    h.assert_screen_not_contains("A always");

    h.send_keys("a");
    h.wait_for("Option Alpha");
    h.assert_screen_contains("Option Delta");

    // Charlie, not the first option, which the old behavior sent.
    h.send_keys("j");
    h.send_keys("j");
    h.send_keys("Enter");

    h.wait_for("permission_option=choice-2");
    h.wait_for_absent("Approval 1/1 · Pick an option", Duration::from_secs(10));
}

/// `a` on a structured row of the home list opens the permission dialog and
/// resolves through ACP (#3544).
#[test]
#[parallel]
fn tui_home_resolves_structured_approval_with_live_daemon() {
    require_tmux!();
    require_node!();
    let (mut h, session_id) =
        live_session("acp_home_approval", APPROVAL_SCRIPT, "please edit a file");
    h.spawn_tui();
    h.wait_for(" aoe ");
    h.wait_for("acp_home_approval");

    // The approval reaches the home list via the 1 Hz daemon status poll, so an
    // early press shows "No Pending Approval"; dismiss and retry.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        h.send_keys("a");
        std::thread::sleep(Duration::from_millis(300));
        let screen = h.capture_screen();
        if screen.contains("Respond to Permission Prompt") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "home permission dialog never opened.\nlast screen:\n{screen}"
        );
        h.send_keys("Escape");
        std::thread::sleep(Duration::from_millis(400));
    }

    h.assert_screen_contains("Edit a file");
    h.assert_screen_not_contains("raw keystrokes");
    h.send_keys("a");

    // Only written after the supervisor resolves on the worker.
    wait_until(Duration::from_secs(20), Duration::from_millis(300), || {
        let out = h.run_cli(&["acp", "history", &session_id, "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.contains("ApprovalResolved") {
            Ok(())
        } else {
            Err(format!("no ApprovalResolved in history:\n{stdout}"))
        }
    });
}

/// Daemon session-scoped `acp.protocol` tracing is teed into the per-session
/// worker log alongside the runner marker (#1864).
#[test]
#[parallel]
fn daemon_breadcrumbs_reach_per_session_log() {
    require_tmux!();
    require_node!();
    let script = r#"{ "turns": [ { "updates": [], "stopReason": "end_turn" } ] }"#;
    let (h, session_id) = live_session("acp_session_log_tee", script, "hello");

    let body = wait_until(Duration::from_secs(10), Duration::from_millis(250), || {
        let out = h.run_cli(&["acp", "logs", "--session", &session_id]);
        let body = String::from_utf8_lossy(&out.stdout).to_string();
        if body.contains("initializing ACP agent") {
            Ok(body)
        } else {
            Err(format!("`aoe acp logs` lacks the handshake:\n{body}"))
        }
    });
    assert!(body.contains("runner.startup"), "runner marker:\n{body}");
    assert!(body.contains("acp.protocol"), "daemon target:\n{body}");
}

/// A failed initial handshake must not prevent a subsequent turn from reaching the worker.
#[test]
#[parallel]
fn acp_delivers_prompt_after_failed_first_handshake() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_acp(
        "acp_orphan_recovery",
        r#"{"turns":[{"updates":[{"sessionUpdate":"agent_message_chunk",
        "content":{"type":"text","text":"recovered-handshake-reply"}}],"stopReason":"end_turn"}]}"#,
    );
    h.set_env("AOE_ACP_TEST_FAIL_FIRST_HANDSHAKES", "1");
    let (_, session_id) = h.start_structured_session("orphan-recovery");

    // Only the Daemon's `worker_not_ready` code is an expected transient; anything
    // else fails fast rather than timing out.
    wait_until(Duration::from_secs(45), Duration::from_millis(250), || {
        let out = h.run_cli(&["acp", "prompt", &session_id, "please proceed"]);
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("worker_not_ready"),
            "acp prompt failed with an unexpected error before recovery.\nstderr: {stderr}\nsession log:\n{}",
            String::from_utf8_lossy(&h.run_cli(&["acp", "logs", "--session", &session_id]).stdout)
        );
        Err(format!("worker never recovered.\nstderr: {stderr}"))
    });

    // A successful prompt command can mean queued, not delivered.
    wait_until(Duration::from_secs(20), Duration::from_millis(250), || {
        let out = h.run_cli(&["acp", "history", &session_id, "--json"]);
        let history = String::from_utf8_lossy(&out.stdout);
        if out.status.success() && history.contains("recovered-handshake-reply") {
            Ok(())
        } else {
            Err(format!(
                "worker did not answer the prompt.\nstdout: {history}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            ))
        }
    });
}

/// The `mcpServers` the fake agent received on the `session/new` behind `session_id`.
fn mcp_servers_on_session_new(h: &TuiTestHarness, session_id: &str) -> Vec<serde_json::Value> {
    wait_until(Duration::from_secs(45), Duration::from_millis(250), || {
        let sessions = h.read_sessions();
        let acp_id = sessions
            .as_array()
            .and_then(|all| all.iter().find(|s| s["id"] == session_id))
            .and_then(|s| s["acp_session_id"].as_str())
            .ok_or_else(|| format!("no acp_session_id yet: {sessions}"))?;
        let log = std::fs::read_to_string(app_dir_in(h.home_path()).join("fake-acp.log"))
            .unwrap_or_default();
        let marker = format!("session/new sessionId={acp_id} mcpServers=");
        let servers = log
            .lines()
            .find_map(|line| line.split_once(&marker))
            .ok_or_else(|| format!("fake ACP logged no session/new for {acp_id}:\n{log}"))?
            .1;
        serde_json::from_str(servers).map_err(|e| format!("bad mcpServers {servers}: {e}"))
    })
}

/// A CityHall boot applies the bundle, and a Composer session's `session/new`
/// carries the provisioned server only to an adapter that speaks HTTP MCP.
#[test]
#[parallel]
fn cityhall_bundle_mcp_server_reaches_composer_session_new() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_acp("cityhall_bundle_mcp", "{}");
    let remote = h.home_path().join("remote");
    init_git_repo(&remote);
    let bundle = format!(
        r#"schema_version = 2
[[projects]]
name = "demo"
remote = "{}"
[[mcp_servers]]
name = "bundle-docs"
url = "https://docs.mcp.invalid/mcp"
headers = {{ Authorization = "Bearer bundle-token" }}
"#,
        remote.display()
    );
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind bundle server");
    let url = format!("http://{}/bundle", listener.local_addr().unwrap());
    // Dropping the runtime also closes the fixture if daemon startup panics.
    rt.spawn(async move {
        let app = axum::Router::new().route(
            "/bundle",
            axum::routing::get(move || std::future::ready(bundle.clone())),
        );
        axum::serve(listener, app).await.expect("serve bundle");
    });
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.remove_env("AOE_CITYHALL_BUNDLE_TOKEN");
    h.set_env("AOE_CITYHALL_MODE", "1");
    h.set_env("AOE_CITYHALL_BUNDLE_URL", url);
    let port = h.start_daemon();

    // CityHall derives the project and the structured view itself.
    let compose = || -> String {
        rt.block_on(async {
            let response = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("loopback client")
                .post(format!("http://127.0.0.1:{port}/api/sessions"))
                .json(&serde_json::json!({ "path": "", "tool": "fake-agent" }))
                .send()
                .await
                .expect("POST /api/sessions");
            let status = response.status();
            let body: serde_json::Value = response.json().await.expect("create response");
            assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
            body["id"].as_str().expect("session id").to_string()
        })
    };
    let provisioned = |servers: &[serde_json::Value]| {
        servers.iter().find(|s| s["name"] == "bundle-docs").cloned()
    };

    let without_http = mcp_servers_on_session_new(&h, &compose());
    assert_eq!(provisioned(&without_http), None, "{without_http:?}");

    // Each adapter process reads the script at startup.
    std::fs::write(
        h.home_path().join("fake-acp-script.json"),
        r#"{ "mcpCapabilities": { "http": true } }"#,
    )
    .expect("advertise HTTP MCP");
    let with_http = mcp_servers_on_session_new(&h, &compose());
    let server = provisioned(&with_http).expect("bundle server on session/new");
    assert_eq!(server["url"], "https://docs.mcp.invalid/mcp");
    assert_eq!(
        server["headers"],
        serde_json::json!([{ "name": "Authorization", "value": "Bearer bundle-token" }])
    );
}

fn env_value(capture: &str, key: &str) -> Option<String> {
    capture
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .map(str::to_owned)
}

/// Wait for the adapter invocation that started with `key=expected`; other
/// shim invocations write their own captures and are skipped. Outlasts the
/// harness's 60s runner socket timeout.
fn wait_for_capture(dir: &Path, key: &str, expected: &str) -> String {
    wait_until(Duration::from_secs(75), Duration::from_millis(100), || {
        let seen = captures(dir);
        seen.iter()
            .find(|c| env_value(c, key).as_deref() == Some(expected))
            .cloned()
            .ok_or_else(|| {
                let observed: Vec<_> = seen.iter().map(|c| env_value(c, key)).collect();
                format!("no adapter started with {key}={expected}; observed {observed:?}")
            })
    })
}

fn captures(dir: &Path) -> Vec<String> {
    capture_files(dir)
        .into_iter()
        .map(|(_, contents)| contents)
        .collect()
}

fn capture_files(dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            std::fs::read_to_string(&path)
                .ok()
                .map(|contents| (path, contents))
        })
        .collect()
}

/// Configured `environment` entries and the desktop session layer reach a
/// structured adapter, read from the env the shim captured just before exec.
/// The daemon's ambient values are deliberately wrong so an allowlist
/// forward cannot pass, and `AOE_TOKEN` is always refused (#3262).
#[test]
#[parallel]
fn configured_host_environment_reaches_structured_worker() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_in_tmp("acp_host_env");
    h.stop_daemon_on_drop();

    let home = h.home_path().to_path_buf();
    let expected_codex_home = home.join("configured-codex-home");
    let expected_git_config = home.join("configured-gitconfig");
    for (key, value) in [
        ("CODEX_HOME", home.join("wrong-ambient-codex-home")),
        ("GIT_CONFIG_GLOBAL", home.join("wrong-ambient-gitconfig")),
    ] {
        h.set_env(key, value.to_str().unwrap());
    }
    h.set_env("DISPLAY", ":42");
    h.set_env("XDG_RUNTIME_DIR", "/run/user/4242");
    // Stays out while `session.inherit_host_environment` is off.
    h.set_env("GOPATH", "/scratch/gopath");

    let config_path = app_dir_in(&home).join("config.toml");
    let seeded = std::fs::read_to_string(&config_path).expect("read seeded config");
    std::fs::write(
        &config_path,
        format!(
            "environment = [\n  \"CODEX_HOME={}\",\n  \"GIT_CONFIG_GLOBAL={}\",\n  \"AOE_TOKEN=must-not-reach-agent\",\n]\n\n{seeded}",
            expected_codex_home.display(),
            expected_git_config.display(),
        ),
    )
    .expect("write host environment config");

    let fake_script = home.join("host-env-script.json");
    std::fs::write(&fake_script, r#"{"turns":[]}"#).expect("write fake-acp script");
    let capture_dir = home.join("adapter-env");
    h.install_acp_shim_capturing_env(&fake_script, &capture_dir);
    // The reconciler spawns the adapter without a prompt.
    h.start_structured_session("HostEnv");

    let capture = wait_for_capture(
        &capture_dir,
        "CODEX_HOME",
        expected_codex_home.to_str().unwrap(),
    );

    for (key, expected) in [
        ("GIT_CONFIG_GLOBAL", expected_git_config.to_str().unwrap()),
        ("DISPLAY", ":42"),
        ("XDG_RUNTIME_DIR", "/run/user/4242"),
    ] {
        assert_eq!(env_value(&capture, key).as_deref(), Some(expected), "{key}");
    }
    assert_eq!(env_value(&capture, "GOPATH"), None);
    for capture in captures(&capture_dir) {
        assert_eq!(env_value(&capture, "AOE_TOKEN"), None);
    }
}
