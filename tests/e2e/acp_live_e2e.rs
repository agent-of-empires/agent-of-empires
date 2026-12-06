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

#[test]
#[parallel]
fn tui_acp_renders_compact_edit_summary_with_live_daemon() {
    require_tmux!();
    require_node!();
    const EDIT_SCRIPT: &str = r#"{
  "turns": [
    {
      "updates": [
        {
          "sessionUpdate": "tool_call",
          "toolCallId": "tc-edit-1",
          "title": "edit greeting.txt",
          "kind": "edit",
          "status": "pending",
          "rawInput": {
            "file_path": "greeting.txt",
            "old_string": "hello from before",
            "new_string": "hello from after"
          }
        },
        {
          "sessionUpdate": "tool_call_update",
          "toolCallId": "tc-edit-1",
          "status": "completed",
          "rawOutput": { "content": "updated greeting.txt" }
        }
      ],
      "stopReason": "end_turn"
    }
  ]
}"#;
    let (mut h, session_id) = live_session("acp_tool_cards", EDIT_SCRIPT, "please edit a file");
    h.spawn(&["acp", "attach", &session_id]);

    h.wait_for("greeting.txt");
    h.assert_screen_contains("+1 -1");
    assert!(
        !h.capture_screen().contains("hello from before"),
        "diff should be collapsed"
    );
}

// A snapshot can revoke admission between rendering a shortcut and handling it.
// Retry only a key the TUI explicitly refused before sending a request.
fn send_approval_key(h: &TuiTestHarness, key: &str, ready: impl Fn(&str) -> bool) {
    const REFUSED: &str = "native input readiness is unconfirmed";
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

/// A pending approval grabs focus on its own, ignores non-decision keys, and
/// `a` resolves it without leaking either key into the composer.
#[test]
#[parallel]
fn tui_acp_modal_approval_with_live_daemon() {
    require_tmux!();
    require_node!();
    let (mut h, session_id) =
        live_session("acp_focus_isolation", APPROVAL_SCRIPT, "please edit a file");
    h.spawn(&["acp", "attach", &session_id]);

    h.wait_for("Approval 1/1 · Edit a file");
    h.wait_for("a allow once");

    h.send_keys("z");
    h.assert_screen_not_contains("Allowed once · Edit a file");
    h.assert_screen_contains("Approval 1/1 · Edit a file");

    send_approval_key(&h, "a", |screen| screen.contains("a allow once"));
    let after_input = h.capture_screen();
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let screen = h.capture_screen();
        if screen.contains("Approval 1/1 · Edit a file") {
            Err(format!(
                "Approval still pending.\nAfter input fence:\n{after_input}\nLatest:\n{screen}"
            ))
        } else {
            Ok(())
        }
    });
    h.assert_screen_contains("Message the agent");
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

    send_approval_key(&h, "a", |screen| screen.contains("a answer"));
    h.wait_for("Option Alpha");
    h.assert_screen_contains("Option Delta");

    // Charlie, not the first option, which the old behavior sent.
    h.send_keys("j");
    h.send_keys("j");
    send_approval_key(&h, "Enter", |screen| {
        screen.contains("Enter=pick") && !screen.contains("Native input not ready")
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

/// A failed first handshake must not authorize prompt delivery or a fresh retry
/// while the original establishment remains unresolved.
#[test]
#[parallel]
fn acp_refuses_input_after_unresolved_first_handshake() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_acp(
        "acp_orphan_recovery",
        r#"{ "turns": [ { "updates": [], "stopReason": "end_turn" } ] }"#,
    );
    h.set_env("AOE_ACP_TEST_FAIL_FIRST_HANDSHAKES", "1");
    let (port, session_id) = h.start_structured_session("orphan-recovery");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/api/sessions/{session_id}/acp/prompt");
    let prompt = "please proceed";

    let log = app_dir_in(h.home_path()).join("fake-acp.log");
    let blocked = wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
        let (status, body) = runtime.block_on(async {
            let response = client
                .post(&url)
                .json(&serde_json::json!({ "text": prompt }))
                .send()
                .await
                .unwrap();
            (response.status(), response.text().await.unwrap())
        });
        assert!(
            !status.is_success(),
            "unresolved establishment accepted input: {status}: {body}\nsession log:\n{}",
            String::from_utf8_lossy(&h.run_cli(&["acp", "logs", "--session", &session_id]).stdout)
        );
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            && body.contains("Conversation establishment is unresolved")
        {
            Ok(body)
        } else {
            Err(format!(
                "establishment refusal not yet visible: {status}: {body}"
            ))
        }
    });
    assert!(blocked.contains("Retry same or Start fresh explicitly"));
    match std::fs::read_to_string(log) {
        Ok(contents) => {
            assert!(!contents.contains("session/prompt prompt="), "{contents}");
            assert!(
                contents.matches("fake-acp starting pid=").count() <= 1,
                "{contents}"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("read adapter log: {error}"),
    }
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
    let selected = h.home_path().join("selected-claude");
    let configured = h.home_path().join("configured-claude");
    let project = h.project_path().canonicalize().unwrap();
    let script = h.home_path().join("agent.json");
    std::fs::write(&script, r#"{"turns":[]}"#).unwrap();
    let capture_dir = h.home_path().join("adapter-env");
    h.install_acp_shim_capturing_env(&script, &capture_dir);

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
        "--daemon",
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
                    .contains("Conversation establishment is unresolved"),
                "a stopped Load without a result must require explicit recovery",
            );

            // Use the same comparison token as the web client; never recover by editing storage.
            let revision = tokio::time::timeout(Duration::from_secs(15), async {
                let (mut ws, _) = tokio_tungstenite::connect_async(format!(
                    "ws://127.0.0.1:{port}/sessions/{id}/acp/ws?frames=0"
                ))
                .await
                .unwrap();
                loop {
                    let message = ws.next().await.expect("ACP stream closed").unwrap();
                    if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                        let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let revision = &payload["state"]["establishment_revision"];
                        if let Some(bytes) = revision.as_array() {
                            assert_eq!(bytes.len(), 32);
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

/// `host_hooks.before_session` output reaches a structured adapter and beats
/// both the daemon's ambient value and a same-keyed static `environment` entry,
/// the opposite precedence from `before_start`. `AOE_TOKEN` is still refused.
#[test]
#[parallel]
fn before_session_mints_environment_for_structured_worker() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_in_tmp("before_session_env");
    h.stop_daemon_on_drop();

    let home = h.home_path().to_path_buf();
    let minted_codex_home = home.join("minted-codex-home");
    let minted_git_config = home.join("minted-gitconfig");
    let static_codex_home = home.join("static-codex-home");
    h.set_env(
        "CODEX_HOME",
        home.join("wrong-ambient-codex-home").to_str().unwrap(),
    );

    let config_path = app_dir_in(&home).join("config.toml");
    let seeded = std::fs::read_to_string(&config_path).expect("read seeded config");
    std::fs::write(
        &config_path,
        format!(
            "environment = [\n  \"CODEX_HOME={static_codex}\",\n]\n\n\
             {seeded}\n\n\
             [host_hooks]\n\
             before_session = [\n  \
               \"echo CODEX_HOME={minted_codex}\",\n  \
               \"echo GIT_CONFIG_GLOBAL={minted_git}\",\n  \
               \"echo AOE_TOKEN=must-not-reach-agent\",\n\
             ]\n",
            static_codex = static_codex_home.display(),
            minted_codex = minted_codex_home.display(),
            minted_git = minted_git_config.display(),
        ),
    )
    .expect("write before_session config");

    let fake_script = home.join("before-session-script.json");
    std::fs::write(&fake_script, r#"{"turns":[]}"#).expect("write fake-acp script");
    let capture_dir = home.join("adapter-env");
    h.install_acp_shim_capturing_env(&fake_script, &capture_dir);
    h.start_structured_session("BeforeSession");

    // Only a minting invocation carries GIT_CONFIG_GLOBAL, so waiting on it
    // keeps the CODEX_HOME comparison a real assertion.
    let capture = wait_for_capture(
        &capture_dir,
        "GIT_CONFIG_GLOBAL",
        minted_git_config.to_str().unwrap(),
    );
    assert_eq!(
        env_value(&capture, "CODEX_HOME").as_deref(),
        Some(minted_codex_home.to_str().unwrap()),
        "minted CODEX_HOME must win over static {} and ambient values",
        static_codex_home.display(),
    );
    for capture in captures(&capture_dir) {
        assert_eq!(env_value(&capture, "AOE_TOKEN"), None);
    }
}

/// Seeded config with the structured view offered.
fn structured_tui_harness(name: &str) -> TuiTestHarness {
    let script = r#"{
  "turns": [
    {
      "updates": [
        {
          "sessionUpdate": "agent_message_chunk",
          "content": { "type": "text", "text": "hello from the fake agent" }
        }
      ],
      "stopReason": "end_turn"
    }
  ]
}"#;
    let h = TuiTestHarness::new_acp(name, script);
    let config_path = app_dir_in(h.home_path()).join("config.toml");
    let seeded = std::fs::read_to_string(&config_path).expect("read seeded config");
    std::fs::write(
        &config_path,
        seeded.replace(
            "structured_view = \"off\"",
            "structured_view = \"structured\"",
        ),
    )
    .expect("write config");
    init_git_repo(&h.project_path());
    h
}

/// A wizard-created structured session opens the embedded structured view
/// with no further input (#2926).
#[test]
#[parallel]
fn wizard_created_structured_session_opens_structured_view() {
    require_tmux!();
    require_node!();
    let mut h = structured_tui_harness("structured_wizard");
    h.start_daemon();
    let project = h.project_path();

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.send_keys("n");
    h.wait_for(" New Session ");
    h.send_keys("C-u");
    h.type_text(project.to_str().unwrap());
    h.send_keys("Tab");
    h.type_text("wizstruct");
    // Arrows mark the focused Tool row when several tools are installed.
    h.send_keys("Tab");
    if h.capture_screen()
        .lines()
        .any(|line| line.contains("Tool:") && line.contains('←'))
    {
        h.send_keys("Tab");
    }
    h.assert_screen_contains("[x] Structured view");
    h.send_keys("Enter");

    h.wait_for_timeout("Message the agent", Duration::from_secs(15));
    h.assert_screen_not_contains(" New Session ");
    h.assert_screen_contains("wizstruct");
    h.assert_screen_contains(" aoe ");
}

/// Confirming "Switch to structured" with `y` switches without waiting for
/// another keypress (#2925).
#[test]
#[parallel]
fn keyboard_confirmed_view_switch_fires_immediately() {
    require_tmux!();
    require_node!();
    let mut h = structured_tui_harness("structured_switch");
    let project = h.project_path();
    // The fixture defaults new Sessions to structured view, so the switch needs a
    // terminal Session to start from.
    h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "switchme",
        "-c",
        "claude",
        "--terminal-view",
    ]);
    let project = project.canonicalize().unwrap();
    pin_claude_session(&h, &project, "switchme", &h.home_path().join(".claude"));
    h.start_daemon();

    h.spawn_tui();
    h.wait_for("switchme");
    // Sidebar rows start with `│`; the preview title also names the session.
    let screen = h.capture_screen();
    let row_idx = screen
        .lines()
        .position(|l| l.starts_with('│') && l.contains("switchme"))
        .expect("session row on screen") as u16
        + 1;
    h.send_mouse_click(2, 5, row_idx);
    h.wait_for("Switch to structured");
    h.send_keys("Up");
    h.send_keys("Enter");
    h.wait_for("Switch to structured view");

    h.send_keys("y");
    h.wait_for_timeout("switched to the structured view", Duration::from_secs(15));
    h.wait_for("[structured]");
}
