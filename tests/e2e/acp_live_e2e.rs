//! Structured sessions against a live daemon and the Node fake ACP agent
//! (`web/tests/helpers/fakeAcpAgent.mjs`), whose `permission_request` entries
//! gate the turn until the client decides.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use serial_test::parallel;

use crate::harness::{
    app_dir_in, init_git_repo, pick_free_port, require_node, require_tmux, wait_for_port,
    wait_until, TuiTestHarness,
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
    let name = "acp_option_list_approval";
    let mut h = TuiTestHarness::new_acp(name, QUESTION_SCRIPT);
    let (port, session_id) = h.start_structured_session(name);
    let protocol = agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION;
    // CLI success includes queuing before the worker is ready.
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!(
                "ws://127.0.0.1:{port}/sessions/{session_id}/acp/ws?frames=0&protocol={protocol}"
            ))
            .await
            .expect("connect to the live ACP projection");
            loop {
                let message = ws
                    .next()
                    .await
                    .expect("ACP stream closed before readiness")
                    .unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["kind"] == "reduced_state"
                        && frame["state"]["connection_ready"] == true
                        && frame["state"]["connection_unavailable"].is_null()
                    {
                        break;
                    }
                }
            }
        })
        .await
        .expect("the worker must be ready before submitting the approval prompt");
    });
    h.run_cli_ok(&["acp", "prompt", &session_id, "ask me something"]);
    h.spawn(&["acp", "attach", &session_id]);

    h.wait_for("Approval 1/1 · Pick an option");
    h.wait_for("a answer");
    h.assert_screen_not_contains("A always");

    send_approval_key(&h, "a", |screen| screen.contains("a answer"));
    h.wait_for("Option Alpha");
    h.assert_screen_contains("Option Delta");

    // Charlie, not the first option, which the old behavior sent.
    h.send_keys("j");
    h.send_keys("j");
    send_approval_key(&h, "Enter", |screen| {
        screen.contains("Enter=pick") && !screen.contains("The agent is not ready for an answer")
    });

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

fn session_held_at(
    name: &str,
    script: &str,
    marker: &str,
) -> (TuiTestHarness, String, String, PathBuf) {
    let h = TuiTestHarness::new_acp(name, script);
    let (port, id) = h.start_structured_session(name);
    let url = format!("http://127.0.0.1:{port}/api/sessions/{id}");
    let log = app_dir_in(h.home_path()).join("fake-acp.log");
    wait_until(Duration::from_secs(15), Duration::from_millis(50), || {
        let contents = std::fs::read_to_string(&log).unwrap_or_default();
        contents.contains(marker).then_some(()).ok_or(contents)
    });
    (h, id, url, log)
}

fn acp_session_row(h: &TuiTestHarness, id: &str) -> serde_json::Value {
    h.read_sessions()
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

#[test]
#[parallel]
fn acp_prompt_after_stop_before_native_new_reuses_the_original_creation() {
    require_tmux!();
    require_node!();
    let (h, id, url, log) = session_held_at(
        "stop-before-native-new",
        r#"{"holdInitialize":true,"turns":[{"updates":[],"stopReason":"end_turn"}]}"#,
        "initialize held",
    );
    let original = acp_session_row(&h, &id)["acp_establishment"].clone();
    assert_eq!(original["dispatch"], "unissued");
    let attempt = &original["attempt"]["id"];
    assert!(!attempt.is_null());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();

    runtime.block_on(async {
        let response = client
            .post(format!("{url}/stop"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    });
    let stopped = acp_session_row(&h, &id);
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["acp_establishment"]["attempt"]["id"], *attempt);
    assert_eq!(stopped["acp_establishment"]["dispatch"], "unissued");
    assert!(stopped["acp_establishment"]["attempt"]["producer"].is_null());
    assert!(!std::fs::read_to_string(&log)
        .unwrap()
        .contains("handleRequest method=session/new"));

    runtime.block_on(async {
        let response = client
            .post(format!("{url}/acp/prompt"))
            .json(&serde_json::json!({ "text": "send without wake authority" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    });
    let refused = acp_session_row(&h, &id);
    assert_eq!(refused["acp_establishment"], stopped["acp_establishment"]);

    std::fs::write(
        h.home_path()
            .join("fake-acp-script.json.initialize-release"),
        "",
    )
    .unwrap();
    runtime.block_on(async {
        let response = client
            .post(format!("{url}/acp/prompt"))
            .header("x-aoe-prompt-origin", "dashboard")
            .json(&serde_json::json!({ "text": "send after Stop" }))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    });
    let requests = wait_until(Duration::from_secs(15), Duration::from_millis(50), || {
        let row = acp_session_row(&h, &id);
        let requests = std::fs::read_to_string(&log).unwrap();
        (row["acp_establishment"]["state"] == "applied"
            && requests.contains("session/prompt prompt="))
        .then_some(requests)
        .ok_or_else(|| format!("waiting for the original establishment and prompt: {row}"))
    });
    assert_eq!(
        acp_session_row(&h, &id)["acp_establishment"]["attempt_id"],
        *attempt
    );
    assert_eq!(
        requests.matches("handleRequest method=session/new").count(),
        1
    );
    assert_eq!(requests.matches("session/prompt prompt=").count(), 1);
    assert!(requests.lines().any(|line| {
        line.contains("session/prompt prompt=") && line.contains("send after Stop")
    }));
}

#[test]
#[parallel]
fn acp_restart_during_live_first_start_says_to_wait() {
    require_tmux!();
    require_node!();
    let (h, id, url, log) = session_held_at(
        "restart-during-first-start",
        r#"{"holdNew":true,"turns":[]}"#,
        "session/new held",
    );
    let original = acp_session_row(&h, &id)["acp_establishment"].clone();
    assert_eq!(original["dispatch"], "may_have_issued");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();
    runtime.block_on(async {
        for route in ["acp/restart", "restart"] {
            let response = client
                .post(format!("{url}/{route}"))
                .json(&serde_json::json!({}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body = response.text().await.unwrap();
            assert_eq!(status, reqwest::StatusCode::CONFLICT, "{route}: {body}");
            assert!(
                body.contains(
                    "The agent is still starting. Your messages are saved. Try again in a moment."
                ),
                "{route}: {body}"
            );
        }
    });
    assert_eq!(acp_session_row(&h, &id)["acp_establishment"], original);
    std::fs::write(h.home_path().join("fake-acp-script.json.new-release"), "").unwrap();
    wait_until(Duration::from_secs(15), Duration::from_millis(50), || {
        let row = acp_session_row(&h, &id);
        (row["acp_establishment"]["attempt_id"] == original["attempt"]["id"])
            .then_some(())
            .ok_or_else(|| format!("waiting for the original startup to finish: {row}"))
    });
    let requests = std::fs::read_to_string(log).unwrap();
    assert_eq!(requests.matches("fake-acp starting pid=").count(), 1);
    assert_eq!(
        requests.matches("handleRequest method=session/new").count(),
        1
    );
}

/// A failed first handshake must not authorize prompt delivery or a fresh retry
/// while the original establishment remains unresolved.
#[test]
#[parallel]
fn acp_refuses_input_after_unresolved_first_handshake() {
    require_tmux!();
    require_node!();
    let h = TuiTestHarness::new_acp(
        "acp_orphan_recovery",
        r#"{"turns":[],"exitBeforeNewReply":true}"#,
    );
    let (port, session_id) = h.start_structured_session("orphan-recovery");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/api/sessions/{session_id}/acp/prompt");
    let prompt = "please proceed";

    let log = app_dir_in(h.home_path()).join("fake-acp.log");
    let attempt = wait_until(Duration::from_secs(15), Duration::from_millis(50), || {
        let row = acp_session_row(&h, &session_id);
        let evidence = &row["acp_establishment"];
        (evidence["reason"] == "outcome_unknown"
            || (evidence["dispatch"] == "may_have_issued" && row["status"] == "error"))
            .then(|| evidence["attempt"]["id"].clone())
            .ok_or_else(|| format!("waiting for the issued handshake to settle: {row}"))
    });
    assert!(!attempt.is_null());
    let (status, body) = runtime.block_on(async {
        let response = client
            .post(&url)
            .json(&serde_json::json!({ "text": prompt }))
            .send()
            .await
            .unwrap();
        (response.status(), response.text().await.unwrap())
    });
    assert_eq!(status, reqwest::StatusCode::CONFLICT, "{body}");
    let refusal = serde_json::from_str::<serde_json::Value>(&body).ok();
    // The live actor can report EOF. Once it is gone, runner teardown can
    // leave ownership temporarily unconfirmed before the establishment refusal.
    if let Some(refusal) = refusal {
        assert_eq!(refusal["error"], "acp_connection_unavailable", "{body}");
        assert_eq!(refusal["disposition"], "unavailable", "{body}");
        let expected = [
            ("native", "stdout_eof"),
            ("runner_record", "ownership_unconfirmed"),
        ];
        assert!(
            expected.into_iter().any(|(source, cause)| {
                refusal["unavailability"]
                    == serde_json::json!({
                        "source": source, "cause": cause, "phase": "establishing"
                    })
            }),
            "{body}"
        );
    } else {
        assert!(
            body.contains("We could not confirm which conversation can receive messages")
                && body.contains("Start fresh"),
            "{body}"
        );
    }
    let rows: Vec<agent_of_empires::session::Instance> =
        serde_json::from_slice(&std::fs::read(h.sessions_path()).unwrap()).unwrap();
    let row = rows.iter().find(|row| row.id == session_id).unwrap();
    assert!(row.queued_prompts.is_empty());
    assert!(row.acp_session_id.is_none());
    let establishment = serde_json::to_value(&row.acp_establishment).unwrap();
    assert_eq!(establishment["attempt"]["id"], attempt);
    let contents = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        contents.matches("handleRequest method=session/new").count(),
        1,
        "{contents}"
    );
    assert!(!contents.contains("session/prompt prompt="), "{contents}");
    assert_eq!(
        contents.matches("fake-acp starting pid=").count(),
        1,
        "{contents}"
    );
}

#[test]
#[parallel]
fn acp_explicit_retry_after_daemon_exit_reuses_only_the_unissued_attempt() {
    assert_prepared_retry_after_daemon_exit(PreparedRetryRoute::AcpRestart);
}

#[test]
#[parallel]
fn cli_session_restart_after_daemon_exit_reuses_only_the_unissued_attempt() {
    assert_prepared_retry_after_daemon_exit(PreparedRetryRoute::CliRestart);
}

#[test]
#[parallel]
fn sidebar_session_start_after_daemon_exit_reuses_only_the_unissued_attempt() {
    assert_prepared_retry_after_daemon_exit(PreparedRetryRoute::SessionStart);
}

enum PreparedRetryRoute {
    AcpRestart,
    CliRestart,
    SessionStart,
}

fn assert_prepared_retry_after_daemon_exit(route: PreparedRetryRoute) {
    require_tmux!();
    require_node!();
    let name = match route {
        PreparedRetryRoute::AcpRestart => "unissued_acp_restart",
        PreparedRetryRoute::CliRestart => "unissued_cli_restart",
        PreparedRetryRoute::SessionStart => "unissued_sidebar_start",
    };
    let (h, _, _, session_id) = asserted_claude_store_harness(name);
    std::fs::write(
        h.home_path().join("agent.json"),
        r#"{"turns":[],"holdInitialize":true}"#,
    )
    .unwrap();
    let port = start_daemon(&h);
    let app = app_dir_in(h.home_path());
    let log = app.join("fake-acp.log");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();
    runtime.block_on(async {
        let response = client
            .post(format!(
                "http://127.0.0.1:{port}/api/sessions/{session_id}/acp/enable"
            ))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    });
    wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
        let messages = std::fs::read_to_string(&log).unwrap_or_default();
        messages
            .contains("initialize held")
            .then_some(())
            .ok_or(messages)
    });

    let rows = h.read_sessions();
    let pending = &rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session_id)
        .unwrap()["acp_establishment"];
    assert_eq!(pending["dispatch"], "unissued");
    let attempt = pending["attempt"]["id"].clone();
    assert!(attempt.is_string());
    assert!(pending["attempt"]["producer"].is_string());

    let daemon_pid: i32 = std::fs::read_to_string(app.join("serve.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(daemon_pid > 1);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(daemon_pid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .is_err()
            .then_some(())
            .ok_or_else(|| "the original Daemon still accepts connections".to_owned())
    });
    std::fs::write(h.home_path().join("agent.json.initialize-release"), "").unwrap();
    let port = start_daemon(&h);
    runtime.block_on(async {
        let daemon_url = format!("http://127.0.0.1:{port}");
        let session = format!("{daemon_url}/api/sessions/{session_id}");
        let base = format!("{session}/acp");
        let protocol = agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://127.0.0.1:{port}/sessions/{session_id}/acp/ws?frames=0&protocol={protocol}"
        ))
        .await
        .expect("connect to the prepared retry projection");
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let message = ws.next().await.expect("ACP stream closed").unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["kind"] == "reduced_state" && frame["state"]["prepared_retry"] == true
                    {
                        assert_eq!(frame["state"]["connection_ready"], false);
                        break;
                    }
                }
            }
        })
        .await
        .expect("the daemon must expose Retry without admitting input");
        match route {
            PreparedRetryRoute::CliRestart => {
                let output = h
                    .cli_command(&["session", "restart", &session_id])
                    .env("AOE_DAEMON_URL", daemon_url)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            PreparedRetryRoute::AcpRestart | PreparedRetryRoute::SessionStart => {
                let endpoint = match route {
                    PreparedRetryRoute::AcpRestart => format!("{base}/restart"),
                    _ => format!("{session}/start"),
                };
                let response = client
                    .post(endpoint)
                    .json(&serde_json::json!({}))
                    .send()
                    .await
                    .unwrap();
                assert!(
                    response.status().is_success(),
                    "{}",
                    response.text().await.unwrap()
                );
            }
        }
        // Only a committed Native projection admits input.
        let ready = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let message = ws.next().await.expect("ACP stream closed").unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["kind"] == "reduced_state"
                        && frame["state"]["connection_ready"] == true
                        && frame["state"]
                            .get("connection_unavailable")
                            .is_some_and(serde_json::Value::is_null)
                    {
                        break;
                    }
                }
            }
        })
        .await;
        assert!(
            ready.is_ok(),
            "replacement did not publish Native readiness: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        let sent = client
            .post(format!("{base}/prompt"))
            .json(&serde_json::json!({"text": "after explicit retry"}))
            .send()
            .await
            .unwrap();
        assert!(sent.status().is_success(), "{}", sent.text().await.unwrap());
    });
    let requests = wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let contents = std::fs::read_to_string(&log).unwrap_or_default();
        contents
            .contains("session/prompt prompt=")
            .then_some(contents)
            .ok_or_else(|| "retry never reached Native".to_owned())
    });
    assert_eq!(
        requests
            .matches("handleRequest method=session/load")
            .count(),
        1
    );
    assert!(
        !requests.contains("handleRequest method=session/new"),
        "{requests}"
    );
    assert_eq!(requests.matches("session/prompt prompt=").count(), 1);
    let rows = h.read_sessions();
    let applied = &rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session_id)
        .unwrap()["acp_establishment"];
    assert_eq!(applied["attempt_id"], attempt);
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

fn asserted_claude_store_harness(name: &str) -> (TuiTestHarness, PathBuf, PathBuf, String) {
    let mut h = TuiTestHarness::new_in_tmp(name);
    h.stop_daemon_on_drop();
    h.install_path_command("claude");
    let selected = h.home_path().join("selected-claude");
    let configured = h.home_path().join("configured-claude");
    let project = h.project_path().canonicalize().unwrap();
    let script = h.home_path().join("agent.json");
    std::fs::write(&script, r#"{"turns":[]}"#).unwrap();
    let capture_dir = h.home_path().join("adapter-env");
    h.install_acp_shim_capturing_env(&script, "claude-agent-acp", &capture_dir);

    let config_path = app_dir_in(h.home_path()).join("config.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        format!(
            "environment = [\"CLAUDE_CONFIG_DIR={}\"]\n{config}",
            configured.display()
        ),
    )
    .unwrap();
    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "handoff",
        "-c",
        "claude",
    ]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );

    pin_claude_session(&h, &project, "handoff", &selected);
    // Stores are recorded canonically; macOS `/tmp` resolves to `/private/tmp`.
    let selected = selected.canonicalize().unwrap();

    let sessions_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    let rows: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sessions_path).unwrap()).unwrap();
    let id = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["title"] == "handoff")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    (h, selected, capture_dir, id)
}

const SELECTED_CLAUDE_SID: &str = "11111111-1111-4111-8111-111111111111";

fn pin_claude_session(h: &TuiTestHarness, project: &Path, title: &str, store: &Path) {
    let encoded: String = project
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let transcripts = store.join("projects").join(encoded);
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(
        transcripts.join(format!("{SELECTED_CLAUDE_SID}.jsonl")),
        "{}\n",
    )
    .unwrap();
    h.run_cli_ok(&[
        "session",
        "set-session-id",
        title,
        SELECTED_CLAUDE_SID,
        "--store",
        store.to_str().unwrap(),
    ]);
}

fn start_daemon(h: &TuiTestHarness) -> u16 {
    let port = pick_free_port();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port.to_string(),
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(wait_for_port(port, Duration::from_secs(10)));
    port
}

fn wait_for_session_loads(log: &Path, minimum: usize) -> usize {
    wait_until(Duration::from_secs(75), Duration::from_millis(50), || {
        let contents = std::fs::read_to_string(log).unwrap_or_default();
        let loads = contents
            .matches("handleRequest method=session/load")
            .count();
        (loads >= minimum)
            .then_some(loads)
            .ok_or_else(|| format!("worker did not load the session: {contents}"))
    })
}

#[test]
#[parallel]
fn selected_claude_store_survives_stop_and_respawn() {
    assert_selected_claude_store_survives_stop_and_respawn(false);
}

#[test]
#[parallel]
fn selected_claude_store_survives_stop_during_load() {
    assert_selected_claude_store_survives_stop_and_respawn(true);
}

fn assert_selected_claude_store_survives_stop_and_respawn(hold_load: bool) {
    require_tmux!();
    require_node!();
    let name = if hold_load {
        "handoff_interrupted_load"
    } else {
        "handoff_respawn"
    };
    let (h, selected, capture_dir, id) = asserted_claude_store_harness(name);
    if hold_load {
        std::fs::write(
            h.home_path().join("agent.json"),
            r#"{"turns":[],"holdLoad":true}"#,
        )
        .unwrap();
    }
    let port = start_daemon(&h);
    let base = format!("http://127.0.0.1:{port}/api/sessions/{id}");
    let log = app_dir_in(h.home_path()).join("fake-acp.log");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let response = reqwest::Client::new()
            .post(format!("{base}/acp/enable"))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    });
    assert_eq!(wait_for_session_loads(&log, 1), 1);
    let held_marker = format!("session/load held sessionId={SELECTED_CLAUDE_SID} pid=");
    if hold_load {
        wait_until(Duration::from_secs(75), Duration::from_millis(50), || {
            let contents = std::fs::read_to_string(&log).unwrap_or_default();
            contents
                .contains(&held_marker)
                .then_some(())
                .ok_or_else(|| {
                    format!("original native Load did not enter its response gate: {contents}")
                })
        });
    } else {
        wait_until(Duration::from_secs(75), Duration::from_millis(50), || {
            let rows = h.read_sessions();
            let state = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .map(|row| &row["acp_establishment"]["state"]);
            if state.and_then(serde_json::Value::as_str) == Some("applied") {
                Ok(())
            } else {
                Err(format!("original native Load was not applied: {state:?}"))
            }
        });
    }
    let enabled_row = h
        .read_sessions()
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone();
    let enabled_generation = enabled_row["lifecycle_generation"]
        .as_u64()
        .expect("the enable transaction persists its native generation");
    let enabled_resume_binding = enabled_row["resume_binding"].clone();
    if hold_load {
        let establishment = &enabled_row["acp_establishment"];
        assert_eq!(establishment["state"], "pending");
        assert_eq!(
            establishment["attempt"]["target"],
            serde_json::json!({
                "operation": "load", "session_id": SELECTED_CLAUDE_SID, "import": false,
            }),
            "an asserted resume is a selected native Load, not a transcript import",
        );
    }
    let enabled: agent_of_empires::session::Instance = serde_json::from_value(enabled_row).unwrap();
    if hold_load {
        assert_eq!(enabled.acp_session_id.as_deref(), Some(SELECTED_CLAUDE_SID));
        assert_eq!(
            enabled.agent_session_binding.as_ref().unwrap().provenance,
            agent_of_empires::session::ConversationProvenance::Asserted,
            "a selected target is not evidence that native Load succeeded",
        );
        assert!(!std::fs::read_to_string(&log)
            .unwrap()
            .contains("session/load released"));
    }
    let original: agent_of_empires::process::worker_registry::WorkerRecord =
        serde_json::from_slice(
            &std::fs::read(
                app_dir_in(h.home_path())
                    .join("acp-workers")
                    .join(format!("{id}.json")),
            )
            .unwrap(),
        )
        .unwrap();
    let original_identity =
        agent_of_empires::acp::runner_lifecycle::RunnerIdentity::from_record(&original);
    assert!(original_identity.birth_fingerprint.is_some());
    let captures_before: Vec<_> = capture_files(&capture_dir)
        .into_iter()
        .map(|(path, _)| path.file_name().unwrap().to_owned())
        .collect();

    runtime.block_on(async {
        let client = reqwest::Client::new();
        let stopping = client.delete(format!("{base}/acp")).send();
        tokio::pin!(stopping);
        let mut completed_stop = None;
        if hold_load {
            tokio::time::timeout(Duration::from_secs(75), async {
                loop {
                    tokio::select! {
                        response = &mut stopping, if completed_stop.is_none() => {
                            completed_stop = Some(response.unwrap());
                        },
                        _ = tokio::task::yield_now() => {
                            let committed_rows = h.read_sessions();
                            let committed = committed_rows.as_array().unwrap().iter()
                                .find(|row| row["id"] == id).unwrap();
                            if committed["status"] == "stopped"
                                && committed["lifecycle_generation"].as_u64()
                                    .expect("the Stop transaction persists its native generation")
                                    > enabled_generation
                            {
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .expect("Stop commits while the original native Load response is held");
        }
        let response = match completed_stop {
            Some(response) => response,
            None => stopping.await.unwrap(),
        };
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        let stopped_row = h
            .read_sessions()
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()
            .clone();
        let stopped_resume_binding = stopped_row["resume_binding"].clone();
        let stopped: agent_of_empires::session::Instance =
            serde_json::from_value(stopped_row).unwrap();
        assert_eq!(stopped.status, agent_of_empires::session::Status::Stopped);
        assert!(stopped.is_idle_dormant());
        assert_eq!(stopped.acp_session_id.as_deref(), Some(SELECTED_CLAUDE_SID));
        if hold_load {
            assert_eq!(stopped.agent_session_binding, enabled.agent_session_binding);
            assert_eq!(stopped_resume_binding, enabled_resume_binding);
        }
        use agent_of_empires::acp::runner_lifecycle::ProcessControl as _;
        assert!(
            !agent_of_empires::acp::runner_lifecycle::SystemProcessControl::default()
                .is_alive(original_identity)
        );
        if hold_load {
            // Let only the replacement answer Load; the original must retire without a result.
            std::fs::write(h.home_path().join("agent.json.load-release"), "").unwrap();
        }
        let spawn = client
            .post(format!("{base}/acp/spawn"))
            .json(&serde_json::json!({}));
        let response = if hold_load {
            let refused = spawn.send().await.unwrap();
            assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
            assert!(
                refused
                    .text()
                    .await
                    .unwrap()
                    .contains("We could not confirm which conversation can receive messages"),
                "a stopped Load without a result must require explicit recovery",
            );

            let start = client.post(format!("{base}/start")).send().await.unwrap();
            assert_eq!(start.status(), reqwest::StatusCode::CONFLICT);
            let output = h
                .cli_command(&["session", "restart", &id])
                .env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"))
                .output()
                .unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("We could not confirm which conversation can receive messages"),
                "{stderr}"
            );
            assert_eq!(wait_for_session_loads(&log, 1), 1);

            // Use the same comparison token as the web client; never recover by editing storage.
            let revision = tokio::time::timeout(Duration::from_secs(15), async {
                let protocol = agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION;
                let (mut ws, _) = tokio_tungstenite::connect_async(format!(
                    "ws://127.0.0.1:{port}/sessions/{id}/acp/ws?frames=0&protocol={protocol}"
                ))
                .await
                .expect("connect to the ACP recovery projection");
                loop {
                    let message = ws.next().await.expect("ACP stream closed").unwrap();
                    if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                        let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let revision = &payload["state"]["establishment_revision"];
                        if let Some(bytes) = revision.as_array() {
                            assert_eq!(bytes.len(), 32);
                            assert_eq!(payload["state"]["prepared_retry"], false);
                            break revision.clone();
                        }
                    }
                }
            })
            .await
            .expect("the stopped session exposes a recovery revision");
            client
                .post(format!("{base}/acp/restart"))
                .json(
                    &serde_json::json!({ "recovery": { "revision": revision, "action": "same" } }),
                )
                .send()
                .await
                .unwrap()
        } else {
            spawn.send().await.unwrap()
        };
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    });
    let native_log = if hold_load {
        wait_until(Duration::from_secs(75), Duration::from_millis(50), || {
            let contents = std::fs::read_to_string(&log).unwrap_or_default();
            if contents.matches(&held_marker).count() >= 2 {
                Ok(contents)
            } else {
                Err(format!(
                    "both selected Load handlers have not entered their gates: {contents}"
                ))
            }
        })
    } else {
        assert_eq!(wait_for_session_loads(&log, 2), 2);
        std::fs::read_to_string(&log).unwrap()
    };
    assert_eq!(
        native_log
            .matches("handleRequest method=session/load")
            .count(),
        2,
        "{native_log}",
    );
    assert_eq!(
        native_log
            .matches("handleRequest method=session/new")
            .count(),
        0,
        "{native_log}"
    );
    if hold_load {
        assert_eq!(
            native_log.matches(&held_marker).count(),
            2,
            "both actors must load the original selected SID: {native_log}",
        );
        for line in native_log
            .lines()
            .filter(|line| line.contains(&held_marker))
        {
            let native_pid = line.rsplit_once(" pid=").unwrap().1;
            let capture = std::fs::read_to_string(capture_dir.join(native_pid)).unwrap();
            assert_eq!(
                env_value(&capture, "CLAUDE_CONFIG_DIR").as_deref(),
                Some(selected.to_str().unwrap()),
                "the actual Load producer must use the selected native store: {line}",
            );
        }
    }
    let respawned = capture_files(&capture_dir)
        .into_iter()
        .any(|(path, capture)| {
            !captures_before.contains(&path.file_name().unwrap().to_owned())
                && env_value(&capture, "CLAUDE_CONFIG_DIR").as_deref()
                    == Some(selected.to_str().unwrap())
        });
    assert!(
        respawned,
        "respawned adapter must use {}",
        selected.display()
    );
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
    h.install_acp_shim_capturing_env(&fake_script, "fake-agent-acp", &capture_dir);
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

// A snapshot can revoke admission between rendering a shortcut and handling it.
// Retry only a key the TUI explicitly refused before sending a request.
fn send_approval_key(h: &TuiTestHarness, key: &str, ready: impl Fn(&str) -> bool) {
    const REFUSED: &str = "Cannot send to the agent right now.";
    let wait_ready = || {
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            let screen = h.capture_screen();
            (ready(&screen) && !screen.contains(REFUSED))
                .then_some(())
                .ok_or(screen)
        });
    };
    wait_ready();
    h.send_keys(key);
    if h.capture_screen().contains(REFUSED) {
        wait_ready();
        h.send_keys(key);
    }
}
