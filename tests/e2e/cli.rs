//! `aoe` CLI subcommands as plain subprocesses against an isolated home.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use serial_test::parallel;

use crate::harness::{
    app_dir_in, init_git_repo, require_tmux, wait_until, write_executable, TuiTestHarness,
};

fn json_out(h: &TuiTestHarness, args: &[&str]) -> Value {
    let stdout = h.run_cli_ok(args);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("aoe {args:?} must emit JSON: {e}"))
}

/// The tmux session name aoe derives for a session.
fn tmux_name(session_id: &str, title: &str) -> String {
    agent_of_empires::tmux::Session::generate_name(session_id, title)
}

fn add_restartable_session(h: &TuiTestHarness, project: &Path, title: &str) -> String {
    h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        title,
        "--cmd-override",
        "sleep 600",
    ])
}

fn set_cli_tmux_context(h: &mut TuiTestHarness, session_id: &str, title: &str) -> String {
    let name = tmux_name(session_id, title);
    let env_path = h.home_path().join("caller-tmux-env");
    let command = format!(
        "printf '%s\\n%s\\n' \"$TMUX\" \"$TMUX_PANE\" > {} && sleep 600",
        shell_words::quote(env_path.to_str().unwrap())
    );
    h.tmux_new_detached(&name, &command);
    let mark = h
        .tmux()
        .args(["set-option", "-t", &name, "@aoe_kind", "agent"])
        .output()
        .expect("mark caller as an agent session");
    assert!(
        mark.status.success(),
        "set caller kind marker failed: {}",
        String::from_utf8_lossy(&mark.stderr)
    );

    let (tmux, pane) = wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let content = std::fs::read_to_string(&env_path).map_err(|error| error.to_string())?;
        let mut lines = content.lines();
        match (lines.next(), lines.next()) {
            (Some(tmux), Some(pane)) if !tmux.is_empty() && !pane.is_empty() => {
                Ok((tmux.to_string(), pane.to_string()))
            }
            _ => Err("tmux pane has not written its environment".to_string()),
        }
    });
    h.set_env("TMUX", &tmux);
    h.set_env("TMUX_PANE", &pane);
    name
}

fn tmux_pane_pid(h: &TuiTestHarness, name: &str) -> String {
    let output = h
        .tmux()
        .args(["display-message", "-p", "-t", name, "#{pane_pid}"])
        .output()
        .expect("read tmux pane pid");
    assert!(
        output.status.success(),
        "tmux display-message failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn tmux_server_identity(h: &TuiTestHarness, name: &str) -> (String, u32) {
    let output = h
        .tmux()
        .args([
            "display-message",
            "-p",
            "-t",
            name,
            "-F",
            "#{socket_path}|#{pid}",
        ])
        .output()
        .expect("read tmux server identity");
    assert!(
        output.status.success(),
        "tmux display-message failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let identity = String::from_utf8_lossy(&output.stdout);
    let (socket, pid) = identity
        .trim()
        .split_once('|')
        .expect("tmux server identity has socket and PID");
    (
        socket.to_string(),
        pid.parse().expect("tmux server PID is an integer"),
    )
}

struct IsolatedTmuxServer {
    socket_path: std::path::PathBuf,
    home_path: std::path::PathBuf,
}

impl IsolatedTmuxServer {
    fn new(home_path: &Path) -> Self {
        Self {
            socket_path: home_path.join("outside-tmux.sock"),
            home_path: home_path.to_path_buf(),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("tmux");
        command
            .arg("-S")
            .arg(&self.socket_path)
            .env("HOME", &self.home_path)
            .env("XDG_CONFIG_HOME", self.home_path.join(".config"))
            .env("TERM", "xterm-256color");
        command
    }

    fn new_detached(&self, name: &str, shell_command: &str) {
        let output = self
            .command()
            .args(["new-session", "-d", "-s", name, "-x", "80", "-y", "24"])
            .arg(shell_command)
            .output()
            .expect("create session on external tmux server");
        assert!(
            output.status.success(),
            "external tmux new-session failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn display(&self, target: &str, format: &str) -> String {
        let output = self
            .command()
            .args(["display-message", "-p", "-t", target, format])
            .output()
            .expect("read external tmux pane");
        assert!(
            output.status.success(),
            "external tmux display-message failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn set_caller_context(&self, h: &mut TuiTestHarness, name: &str) -> (String, String) {
        let env_path = h.home_path().join(format!("{name}-tmux-env"));
        let shell_command = format!(
            "printf '%s\\n%s\\n' \"$TMUX\" \"$TMUX_PANE\" > {} && sleep 600",
            shell_words::quote(env_path.to_str().expect("external tmux env path"))
        );
        self.new_detached(name, &shell_command);
        let (tmux, pane) = wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
            let content = std::fs::read_to_string(&env_path).map_err(|error| error.to_string())?;
            let mut lines = content.lines();
            match (lines.next(), lines.next()) {
                (Some(tmux), Some(pane)) if !tmux.is_empty() && !pane.is_empty() => {
                    Ok((tmux.to_string(), pane.to_string()))
                }
                _ => Err("external tmux pane has not written its environment".to_string()),
            }
        });
        h.set_env("TMUX", &tmux);
        h.set_env("TMUX_PANE", &pane);
        (tmux, pane)
    }
}

impl Drop for IsolatedTmuxServer {
    fn drop(&mut self) {
        let _ = self.command().arg("kill-server").output();
    }
}

#[test]
#[parallel]
fn cli_restart_all_keeps_the_calling_session_and_restarts_others() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_from_caller");
    let project = h.project_path();
    let caller_id = add_restartable_session(&h, &project, "Caller");
    let other_id = add_restartable_session(&h, &project, "Other");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "Caller");
    let other_name = tmux_name(&other_id, "Other");
    h.tmux_new_detached(&other_name, "sleep 600");
    let caller_pid = tmux_pane_pid(&h, &caller_name);
    let other_pid = tmux_pane_pid(&h, &other_name);

    let output = h.run_cli_ok(&["session", "restart", "--all", "--parallel", "1"]);

    assert!(
        output.contains("Skipping current session 'Caller'"),
        "restart output should identify the skipped caller: {output}"
    );
    assert_eq!(
        tmux_pane_pid(&h, &caller_name),
        caller_pid,
        "the calling pane process was replaced"
    );
    assert!(
        h.tmux_has_session(&other_name),
        "the other restartable session was not started"
    );
    assert_ne!(
        tmux_pane_pid(&h, &other_name),
        other_pid,
        "the other restartable session was not restarted"
    );
}

#[test]
#[parallel]
fn cli_restart_all_with_only_the_caller_reports_no_other_sessions() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_only_caller");
    let project = h.project_path();
    let caller_id = add_restartable_session(&h, &project, "Caller");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "Caller");
    let caller_pid = tmux_pane_pid(&h, &caller_name);

    let output = h.run_cli_ok(&["session", "restart", "--all"]);

    assert!(output.contains("No other sessions to restart"), "{output}");
    assert_eq!(
        tmux_pane_pid(&h, &caller_name),
        caller_pid,
        "the calling pane process was replaced"
    );
}

#[test]
#[parallel]
fn cli_restart_all_keeps_an_agent_with_an_auxiliary_shaped_title() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_auxiliary_shaped_agent");
    let project = h.project_path();
    let caller_id = add_restartable_session(&h, &project, "term Caller");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "term Caller");
    let caller_pid = tmux_pane_pid(&h, &caller_name);

    let output = h.run_cli_ok(&["session", "restart", "--all"]);

    assert!(
        output.contains("Skipping current session 'term Caller'"),
        "restart output should identify the skipped caller: {output}"
    );
    assert_eq!(
        tmux_pane_pid(&h, &caller_name),
        caller_pid,
        "the calling pane process was replaced"
    );
}

#[test]
#[parallel]
fn cli_restart_all_allows_a_verified_caller_on_another_tmux_server() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_external_tmux_caller");
    let project = h.project_path();
    let managed_id = add_restartable_session(&h, &project, "Managed");
    let managed_name = tmux_name(&managed_id, "Managed");
    h.tmux_new_detached(&managed_name, "sleep 600");
    let managed_pid = tmux_pane_pid(&h, &managed_name);
    let managed_pane = h
        .tmux()
        .args(["display-message", "-p", "-t", &managed_name, "#{pane_id}"])
        .output()
        .expect("read managed pane id");
    assert!(managed_pane.status.success());
    let managed_pane = String::from_utf8_lossy(&managed_pane.stdout)
        .trim()
        .to_string();

    let external = IsolatedTmuxServer::new(h.home_path());
    let _ = external.set_caller_context(&mut h, "ordinary-shell");

    let external_pane = external.display("ordinary-shell", "#{pane_id}");
    let external_pid = external.display("ordinary-shell", "#{pane_pid}");
    assert_eq!(
        external_pane, managed_pane,
        "the regression requires colliding pane ids on the two servers"
    );

    let output = h.run_cli_ok(&["session", "restart", "--all"]);

    assert!(
        !output.contains("Skipping current session"),
        "an external shell must not be mistaken for an AoE session: {output}"
    );
    assert_eq!(
        external.display("ordinary-shell", "#{pane_pid}"),
        external_pid,
        "the caller on the separate server was replaced"
    );
    assert!(h.tmux_has_session(&managed_name));
    assert_ne!(
        tmux_pane_pid(&h, &managed_name),
        managed_pid,
        "the managed restart target was not restarted"
    );
}

#[test]
#[parallel]
fn cli_restart_all_allows_a_verified_external_caller_without_managed_sessions() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_external_caller_without_managed_sessions");
    let external = IsolatedTmuxServer::new(h.home_path());
    let (_, pane) = external.set_caller_context(&mut h, "ordinary-shell");
    let caller_pid = external.display("ordinary-shell", "#{pane_pid}");

    let output = h.run_cli_ok(&["session", "restart", "--all"]);
    assert!(
        output.contains("No sessions to restart"),
        "unexpected output: {output}"
    );
    assert_eq!(
        external.display("ordinary-shell", "#{pane_pid}"),
        caller_pid,
        "the external caller changed while the configured server was absent"
    );

    h.tmux_new_detached("temporary-managed-session", "sleep 600");
    let keep_empty = h
        .tmux()
        .args(["set-option", "-g", "exit-empty", "off"])
        .output()
        .expect("keep the configured tmux server alive without sessions");
    assert!(
        keep_empty.status.success(),
        "set exit-empty failed: {}",
        String::from_utf8_lossy(&keep_empty.stderr)
    );
    let kill_session = h
        .tmux()
        .args(["kill-session", "-t", "temporary-managed-session"])
        .output()
        .expect("leave the configured tmux server with no sessions");
    assert!(
        kill_session.status.success(),
        "kill temporary session failed: {}",
        String::from_utf8_lossy(&kill_session.stderr)
    );

    let output = h.run_cli_ok(&["session", "restart", "--all"]);
    assert!(
        output.contains("No sessions to restart"),
        "unexpected output: {output}"
    );
    assert_eq!(external.display("ordinary-shell", "#{pane_id}"), pane);
    assert_eq!(
        external.display("ordinary-shell", "#{pane_pid}"),
        caller_pid,
        "the external caller changed while the configured server was empty"
    );
}

#[test]
#[parallel]
fn cli_restart_all_refuses_to_run_when_the_calling_pane_cannot_be_resolved() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_unresolved_caller");
    let project = h.project_path();
    let restartable_id = add_restartable_session(&h, &project, "Would Restart");
    let restartable_name = tmux_name(&restartable_id, "Would Restart");
    h.tmux_new_detached(&restartable_name, "sleep 600");
    let caller_id = add_restartable_session(&h, &project, "Caller");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "Caller");
    let restartable_pid = tmux_pane_pid(&h, &restartable_name);
    h.set_env("TMUX_PANE", "%999999");

    let output = h.run_cli(&["session", "restart", "--all"]);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not determine the current tmux session"),
        "restart should fail closed with a useful error: {stderr}"
    );
    assert!(
        h.tmux_has_session(&restartable_name),
        "the unresolved caller must not restart other sessions"
    );
    assert_eq!(
        tmux_pane_pid(&h, &restartable_name),
        restartable_pid,
        "a session restarted before the invalid caller was rejected"
    );
    assert!(h.tmux_has_session(&caller_name));
}

#[test]
#[parallel]
fn cli_restart_all_refuses_partial_tmux_context_but_allows_no_context() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_missing_caller_pane");
    let project = h.project_path();
    let caller_id = add_restartable_session(&h, &project, "Caller");
    let other_id = add_restartable_session(&h, &project, "Other");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "Caller");
    let other_name = tmux_name(&other_id, "Other");
    h.tmux_new_detached(&other_name, "sleep 600");
    let caller_pid = tmux_pane_pid(&h, &caller_name);
    let other_pid = tmux_pane_pid(&h, &other_name);
    h.remove_env("TMUX_PANE");

    let output = h.run_cli(&["session", "restart", "--all"]);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not determine the current tmux session"),
        "restart should fail closed with a useful error: {stderr}"
    );
    assert_eq!(
        tmux_pane_pid(&h, &caller_name),
        caller_pid,
        "the caller was restarted despite its incomplete tmux context"
    );
    assert_eq!(
        tmux_pane_pid(&h, &other_name),
        other_pid,
        "another session restarted before the incomplete caller context was rejected"
    );

    h.remove_env("TMUX");
    let output = h.run_cli_ok(&["session", "restart", "--all"]);

    assert_ne!(
        tmux_pane_pid(&h, &caller_name),
        caller_pid,
        "restart --all should still restart sessions when both tmux variables are absent"
    );
    assert_ne!(
        tmux_pane_pid(&h, &other_name),
        other_pid,
        "restart --all should retain its ordinary bulk behavior outside tmux"
    );
    assert!(!output.contains("Could not determine the current tmux session"));
}

#[test]
#[parallel]
fn cli_restart_all_refuses_to_run_when_tmux_server_context_does_not_match() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_restart_all_mismatched_tmux_server");
    let project = h.project_path();
    let restartable_id = add_restartable_session(&h, &project, "Would Restart");
    let restartable_name = tmux_name(&restartable_id, "Would Restart");
    h.tmux_new_detached(&restartable_name, "sleep 600");
    let caller_id = add_restartable_session(&h, &project, "Caller");
    let caller_name = set_cli_tmux_context(&mut h, &caller_id, "Caller");
    let restartable_pid = tmux_pane_pid(&h, &restartable_name);
    let (socket, server_pid) = tmux_server_identity(&h, &caller_name);
    h.set_env("TMUX", format!("{socket},{},0", server_pid + 1));

    let output = h.run_cli(&["session", "restart", "--all"]);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not determine the current tmux session"),
        "restart should reject a mismatched server context: {stderr}"
    );
    assert_eq!(
        tmux_pane_pid(&h, &restartable_name),
        restartable_pid,
        "a session restarted before the mismatched context was rejected"
    );
    assert!(h.tmux_has_session(&caller_name));
}

#[test]
#[parallel]
fn cli_add_lists_the_new_session_and_provides_a_start_command() {
    let h = TuiTestHarness::new("cli_add_list");
    let project = h.project_path();

    let output = h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", "NextSteps"]);
    let sessions = h.read_sessions();
    let row = crate::harness::session_by_title(&sessions, "NextSteps");
    let hint = output
        .lines()
        .find_map(|line| line.strip_prefix("Start with: "))
        .expect("creation must provide a start command");
    let command = shell_words::split(hint).unwrap();
    assert_eq!(command[0], "aoe");
    assert_eq!(
        &command[command.len() - 3..],
        ["session", "start", row["id"].as_str().unwrap()]
    );

    assert!(h.run_cli_ok(&["list"]).contains("NextSteps"));
}

#[test]
#[parallel]
fn cli_add_remote_start_hint_targets_the_daemon_host() {
    let server = TuiTestHarness::new("cli_remote_start_server");
    let port = server.start_daemon();
    let project = server.project_path();
    let url = format!("http://127.0.0.1:{port}");
    for explicit in [true, false] {
        let mut client = TuiTestHarness::new("cli_remote_start_client");
        let title = if explicit { "flag" } else { "environment" };
        let mut args = vec!["add", project.to_str().unwrap(), "-t", title];
        if explicit {
            args.extend(["--daemon-url", &url]);
        } else {
            client.set_env("AOE_DAEMON_URL", &url);
        }
        let output = client.run_cli_ok(&args);
        let sessions = server.read_sessions();
        let row = crate::harness::session_by_title(&sessions, title);
        let hint = output
            .lines()
            .find_map(|line| line.strip_prefix("On the Daemon host, start with: "))
            .expect("remote creation must identify where the start command runs");
        let command = shell_words::split(hint).unwrap();
        assert_eq!(
            command,
            [
                "aoe",
                "-p",
                "default",
                "session",
                "start",
                row["id"].as_str().unwrap()
            ]
        );
        assert!(!output.lines().any(|line| line.starts_with("Start with: ")));
        assert!(!client.sessions_path().exists());
    }
}

/// #3224: a repeated `aoe add` for the same title and path is a conflict, and
/// must not silently retain the first session's command override.
#[test]
#[parallel]
fn cli_add_duplicate_errors_and_preserves_original_command() {
    let h = TuiTestHarness::new("cli_add_duplicate");
    let project = h.project_path();
    let project = project.to_str().unwrap();
    let args = |cmd| {
        vec![
            "add",
            project,
            "--title",
            "Duplicate Session",
            "--cmd-override",
            cmd,
        ]
    };

    h.run_cli_ok(&args("echo OLD"));
    let duplicate = h.run_cli(&args("echo NEW"));
    assert_eq!(
        duplicate.status.code(),
        Some(1),
        "duplicate aoe add should use the CLI's ordinary error exit status"
    );
    let stderr = String::from_utf8_lossy(&duplicate.stderr);
    assert!(
        stderr.contains("Session already exists with same title and path")
            && stderr.contains("different title"),
        "duplicate error should identify the collision and offer remediation.\nstderr: {stderr}"
    );

    let sessions = h.read_sessions();
    let sessions = sessions.as_array().expect("sessions array");
    assert_eq!(
        sessions.len(),
        1,
        "duplicate add must not create a second row"
    );
    assert_eq!(sessions[0]["command"], "echo OLD");
}

/// `aoe add` resolves the tool, command, and flags from config, with CLI flags
/// winning over config.
#[test]
#[parallel]
fn cli_add_resolves_tool_and_command_from_config() {
    struct Case {
        name: &'static str,
        config: &'static str,
        /// Installed on PATH before the add, for availability checks.
        path_command: Option<&'static str>,
        /// Drop the harness-seeded default so auto-selection is exercised.
        clear_default_tool: bool,
        args: &'static [&'static str],
        expect: Vec<(&'static str, Value)>,
    }
    let cases = vec![
        Case {
            name: "no config picks the only available tool",
            config: "",
            path_command: None,
            clear_default_tool: true,
            args: &[],
            expect: vec![("tool", json!("fake-agent"))],
        },
        Case {
            name: "default_tool sets tool and command",
            config: "[session]\ndefault_tool = \"opencode\"",
            path_command: None,
            clear_default_tool: false,
            args: &[],
            expect: vec![("tool", json!("opencode")), ("command", json!("opencode"))],
        },
        Case {
            name: "--cmd overrides default_tool",
            config: "[session]\ndefault_tool = \"opencode\"",
            path_command: None,
            clear_default_tool: false,
            args: &["--cmd", "fake-agent"],
            expect: vec![("tool", json!("fake-agent"))],
        },
        Case {
            name: "config extra args and command override",
            config: "[session]\ndefault_tool = \"fake-agent\"\n\
                     agent_extra_args = { fake-agent = \"--verbose --debug\" }\n\
                     agent_command_override = { fake-agent = \"my-custom-agent\" }",
            path_command: None,
            clear_default_tool: false,
            args: &[],
            expect: vec![
                ("extra_args", json!("--verbose --debug")),
                ("command", json!("my-custom-agent")),
            ],
        },
        Case {
            name: "CLI flags beat config",
            config: "[session]\ndefault_tool = \"fake-agent\"\n\
                     agent_extra_args = { fake-agent = \"--from-config\" }\n\
                     agent_command_override = { fake-agent = \"config-agent\" }",
            path_command: None,
            clear_default_tool: false,
            args: &[
                "--extra-args",
                "from-cli-extra",
                "--cmd-override",
                "cli-agent",
            ],
            expect: vec![
                ("extra_args", json!("from-cli-extra")),
                ("command", json!("cli-agent")),
            ],
        },
        Case {
            // #1910: availability checks the override binary, not the bare `qwen`.
            name: "--cmd availability uses the override binary",
            config: "[session]\nagent_command_override = { qwen = \"qwen-plannotator\" }",
            path_command: Some("qwen-plannotator"),
            clear_default_tool: false,
            args: &["--cmd", "qwen"],
            expect: vec![
                ("tool", json!("qwen")),
                ("command", json!("qwen-plannotator")),
            ],
        },
        Case {
            name: "yolo_mode_default",
            config: "[session]\nyolo_mode_default = true",
            path_command: None,
            clear_default_tool: false,
            args: &[],
            expect: vec![("yolo_mode", json!(true))],
        },
        Case {
            name: "--yolo flag",
            config: "",
            path_command: None,
            clear_default_tool: false,
            args: &["--yolo"],
            expect: vec![("yolo_mode", json!(true))],
        },
        Case {
            name: "custom agent keeps its command, extra args, and detect_as",
            config: "[session]\ncustom_agents = { custom = \"bash -lc true\" }\n\
                     agent_detect_as = { custom = \"fake-agent\" }",
            path_command: None,
            clear_default_tool: false,
            args: &["--tool", "custom", "--extra-args", "--flag value"],
            expect: vec![
                ("tool", json!("custom")),
                ("command", json!("bash -lc true")),
                ("extra_args", json!("--flag value")),
                ("detect_as", json!("fake-agent")),
            ],
        },
        Case {
            name: "custom agent without a detect_as mapping",
            config: "[session]\ncustom_agents = { custom = \"bash -lc true\" }",
            path_command: None,
            clear_default_tool: false,
            args: &["--tool", "custom"],
            expect: vec![("tool", json!("custom")), ("detect_as", json!(""))],
        },
        Case {
            name: "built-in --tool accepts --cmd-override",
            config: "",
            path_command: None,
            clear_default_tool: false,
            args: &["--tool", "fake-agent", "--cmd-override", "custom-agent"],
            expect: vec![
                ("tool", json!("fake-agent")),
                ("command", json!("custom-agent")),
            ],
        },
    ];

    for case in cases {
        let mut h = TuiTestHarness::new("cli_add_config");
        if let Some(command) = case.path_command {
            h.install_path_command(command);
        }
        if case.clear_default_tool {
            h.clear_default_tool();
            if !h.isolate_host_path() {
                eprintln!(
                    "skipping '{}': a required system tool is missing",
                    case.name
                );
                continue;
            }
        }
        if !case.config.is_empty() {
            h.append_config(case.config);
        }
        let project = h.project_path();
        let mut args = vec!["add", project.to_str().unwrap(), "-t", "ConfigCase"];
        args.extend_from_slice(case.args);
        h.run_cli_ok(&args);

        let sessions = h.read_sessions();
        let session = &sessions[0];
        for (field, expected) in case.expect {
            let actual = match expected {
                Value::Bool(_) => json!(session[field].as_bool()),
                _ => json!(session[field].as_str().unwrap_or("")),
            };
            let expected = match expected {
                Value::Bool(b) => json!(Some(b)),
                other => other,
            };
            assert_eq!(actual, expected, "{}: {field}", case.name);
        }
    }
}

#[test]
#[parallel]
fn cli_add_resolves_plugin_agents_on_daemon() {
    for (config, flags) in [
        ("", vec!["--tool", "plugin-helper"]),
        ("[session]\ndefault_tool = \"plugin-helper\"", vec![]),
        (
            "[session]\ncustom_agents = { plugin-helper = \"\" }",
            vec!["--tool", "plugin-helper"],
        ),
        (
            "[session]\ncustom_agents = { plugin-helper = \"   \" }",
            vec!["--tool", " plugin-helper "],
        ),
    ] {
        let h = TuiTestHarness::new("cli_add_plugin");
        if !config.is_empty() {
            h.append_config(config);
        }
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            r#"id = "acme.agent"
name = "Agent"
version = "1.0.0"
api_version = 19

[[agent_integrations]]
tool = "plugin-helper"
command = "bash -lc true"
"#,
        )
        .unwrap();
        h.run_cli_ok(&[
            "plugin",
            "install",
            source.path().to_str().unwrap(),
            "--yes",
        ]);
        let project = h.project_path();
        let mut args = vec!["add", project.to_str().unwrap(), "-t", "PluginCase"];
        args.extend(flags);
        h.run_cli_ok(&args);
        let sessions = h.read_sessions();
        assert_eq!(sessions.as_array().unwrap().len(), 1);
        assert_eq!(sessions[0]["tool"], "plugin-helper");
        assert_eq!(sessions[0]["command"], "bash -lc true");
        let rejected = h.run_cli(&[
            "add",
            project.to_str().unwrap(),
            "-t",
            "OverrideCase",
            "--tool",
            "plugin-helper",
            "--cmd-override",
            "false",
        ]);
        assert!(!rejected.status.success());
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("--cmd-override cannot be used"),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        assert_eq!(h.read_sessions().as_array().unwrap().len(), 1);
    }
}

/// An implicitly selected plugin tool owns its launch, so `--cmd-override`
/// cannot replace it.
#[test]
#[parallel]
fn cli_add_rejects_cmd_override_for_implicit_plugin_tool() {
    let h = TuiTestHarness::new("cli_add_plugin_implicit");
    h.append_config("[session]\ndefault_tool = \"plugin-helper\"");
    let source = tempfile::tempdir().unwrap();
    std::fs::write(
        source.path().join("aoe-plugin.toml"),
        r#"id = "acme.agent"
name = "Agent"
version = "1.0.0"
api_version = 19

[[agent_integrations]]
tool = "plugin-helper"
command = "bash -lc true"
"#,
    )
    .unwrap();
    h.run_cli_ok(&[
        "plugin",
        "install",
        source.path().to_str().unwrap(),
        "--yes",
    ]);
    let project = h.project_path();
    let rejected = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "ImplicitCase",
        "--cmd-override",
        "false",
    ]);
    assert!(
        !rejected.status.success(),
        "implicit plugin selection must reject --cmd-override"
    );
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("--cmd-override cannot be used"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let explicit = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "ExplicitCase",
        "--tool",
        "plugin-helper",
        "--cmd-override",
        "false",
    ]);
    assert!(
        !explicit.status.success(),
        "an explicitly selected plugin tool must reject --cmd-override"
    );
    assert!(
        String::from_utf8_lossy(&explicit.stderr).contains("--cmd-override cannot be used"),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
}

/// `aoe add` rejects bad requests before writing anything, without leaking
/// configured command strings.
#[test]
#[parallel]
fn cli_add_rejects_invalid_requests() {
    struct Case {
        name: &'static str,
        config: &'static str,
        /// `$PROJECT` is replaced with the harness project path.
        args: &'static [&'static str],
        forbid: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "nonexistent path",
            config: "",
            args: &["add", "/nonexistent/path/that/does/not/exist"],
            forbid: None,
        },
        Case {
            name: "unknown tool does not leak configured commands",
            config: "[session]\ncustom_agents = { custom = \"secret-command-for-leak-check\" }",
            args: &["add", "$PROJECT", "--tool", "missing"],
            forbid: Some("secret-command-for-leak-check"),
        },
        Case {
            name: "unknown command names safe alternatives only",
            config: "[session]\ncustom_agents = { custom = \"secret-command-for-leak-check\" }",
            args: &["add", "$PROJECT", "--cmd", "missing"],
            forbid: Some("secret-command-for-leak-check"),
        },
        Case {
            name: "custom tool rejects --cmd-override",
            config: "[session]\ncustom_agents = { custom = \"bash -lc true\" }",
            args: &[
                "add",
                "$PROJECT",
                "--tool",
                "custom",
                "--cmd-override",
                "other",
            ],
            forbid: None,
        },
        Case {
            name: "empty custom-agent command",
            config: "[session]\ncustom_agents = { custom = \"\" }",
            args: &["add", "$PROJECT", "--tool", "custom"],
            forbid: None,
        },
        Case {
            name: "invalid detect_as target",
            config: "[session]\ncustom_agents = { custom = \"bash -lc true\" }\n\
                     agent_detect_as = { custom = \"not-a-built-in\" }",
            args: &["add", "$PROJECT", "--tool", "custom"],
            forbid: None,
        },
        Case {
            name: "--tool conflicts with --cmd",
            config: "",
            args: &["add", "$PROJECT", "--tool", "custom", "--cmd", "fake-agent"],
            forbid: None,
        },
        Case {
            name: "--scratch rejects an explicit path",
            config: "",
            args: &["add", "$PROJECT", "--scratch"],
            forbid: None,
        },
        Case {
            name: "--scratch conflicts with --worktree",
            config: "",
            args: &["add", "--scratch", "-w", "feat/x"],
            forbid: None,
        },
        Case {
            // #1909: the guard must fail loudly rather than hang on the prompt.
            name: "--interactive without a TTY",
            config: "",
            args: &["add", "$PROJECT", "-i"],
            forbid: None,
        },
    ];

    for case in cases {
        let h = TuiTestHarness::new("cli_add_invalid");
        if !case.config.is_empty() {
            h.append_config(case.config);
        }
        let project = h.project_path();
        let args: Vec<&str> = case
            .args
            .iter()
            .map(|a| {
                if *a == "$PROJECT" {
                    project.to_str().unwrap()
                } else {
                    a
                }
            })
            .collect();

        let out = h.run_cli(&args);
        assert!(!out.status.success(), "{}: must exit non-zero", case.name);
        if case.forbid.is_some() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            for alternative in ["custom", "fake-agent"] {
                assert!(
                    stderr.contains(alternative),
                    "missing safe alternative {alternative}: {stderr}"
                );
            }
        }
        if let Some(secret) = case.forbid {
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains(secret)
                    && !String::from_utf8_lossy(&out.stderr).contains(secret),
                "{}: leaked {secret}",
                case.name
            );
        }
        if h.sessions_path().exists() {
            assert_eq!(
                h.read_sessions(),
                json!([]),
                "{}: added a session",
                case.name
            );
        }
    }
}

/// #1909: `aoe add --interactive` prompts for a name over a real terminal and
/// persists what was typed.
#[test]
#[parallel]
fn cli_add_interactive_prompts_for_name() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_add_interactive_prompt");
    let project = h.project_path();
    let project_arg = project.to_str().unwrap().to_string();

    h.spawn(&["add", &project_arg, "-i"]);
    h.wait_for("Session name [");
    h.type_text("InteractivePrompted");
    h.send_keys("Enter");

    // The pane dies with the command, so poll the store rather than the screen.
    wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        let sessions = h.try_read_sessions();
        sessions
            .as_array()
            .is_some_and(|rows| {
                rows.iter()
                    .any(|s| s["title"].as_str() == Some("InteractivePrompted"))
            })
            .then_some(())
            .ok_or_else(|| format!("no InteractivePrompted row yet: {sessions}"))
    });
}

/// #1996: `aoe mcp list --json` merges the native and global layers with
/// per-server provenance (global wins a collision) and reports secret env by
/// name only. A Codex entry with `enabled = false` stays out of the effective
/// set while remaining known to drift tracking.
#[test]
#[parallel]
fn cli_mcp_list_merges_layers_and_redacts_secrets() {
    let h = TuiTestHarness::new("cli_mcp_list");
    let home = h.home_path();
    std::fs::write(
        home.join(".claude.json"),
        r#"{ "mcpServers": {
            "shared": { "command": "from-native" },
            "native-only": { "command": "n", "env": { "TOKEN": "SUPER_SECRET_DO_NOT_LEAK" } }
        } }"#,
    )
    .expect("write .claude.json");
    std::fs::write(
        app_dir_in(home).join("mcp.json"),
        r#"{ "mcpServers": {
            "shared": { "command": "from-global" },
            "global-only": { "command": "g" }
        } }"#,
    )
    .expect("write mcp.json");

    let stdout = h.run_cli_ok(&["mcp", "list", "--agent", "claude", "--json"]);
    assert!(
        !stdout.contains("SUPER_SECRET_DO_NOT_LEAK"),
        "secret env value leaked to CLI output:\n{stdout}"
    );
    let val: Value = serde_json::from_str(&stdout).expect("output is JSON");
    let effective = val["effective"].as_array().expect("effective array");
    assert_eq!(effective.len(), 3, "native + global union, got {stdout}");
    let server = |name: &str| {
        effective
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("{name} present"))
            .clone()
    };
    assert_eq!(server("shared")["command"], "from-global");
    assert_eq!(server("shared")["provenance"], "global");
    assert_eq!(server("native-only")["provenance"], "agent-native:claude");
    assert_eq!(server("native-only")["envNames"], json!(["TOKEN"]));

    // The Codex phase asserts the native layer alone.
    std::fs::remove_file(app_dir_in(home).join("mcp.json")).expect("remove global mcp.json");
    let codex_dir = home.join(".codex");
    std::fs::create_dir_all(&codex_dir).expect("create .codex dir");
    std::fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.omitted]\ncommand = \"omitted\"\n\n\
         [mcp_servers.explicit_true]\ncommand = \"true\"\nenabled = true\n\n\
         [mcp_servers.explicit_false]\ncommand = \"false\"\nenabled = false\n",
    )
    .expect("write Codex config");

    let val = json_out(&h, &["mcp", "list", "--agent", "codex", "--json"]);
    let names: Vec<&str> = val["effective"]
        .as_array()
        .expect("effective array")
        .iter()
        .map(|server| server["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["explicit_true", "omitted"]);
    assert_eq!(val["keptOnRemoval"], json!([]));
    assert_eq!(val["conflicts"], json!([]));
    assert_eq!(val["driftPaused"], false);
}

/// #3045: add, edit and remove an AoE-owned MCP server; native servers are refused.
#[test]
#[parallel]
fn cli_mcp_add_edit_remove_flow() {
    let mut h = TuiTestHarness::new("cli_mcp_add_edit_remove");
    h.use_claude_agent();
    let home = h.home_path();
    std::fs::write(
        home.join(".claude.json"),
        r#"{ "mcpServers": { "native-only": { "command": "n" } } }"#,
    )
    .expect("write .claude.json");
    let mcp_json =
        || std::fs::read_to_string(app_dir_in(home).join("mcp.json")).unwrap_or_default();

    let out = h.run_cli_ok(&[
        "mcp",
        "add",
        "fs",
        "--command",
        "mcp-fs",
        "--arg",
        "--root",
        "--env",
        "TOKEN=SUPER_SECRET",
    ]);
    assert!(!out.contains("SUPER_SECRET"), "secret leaked:\n{out}");

    // Editing the command keeps the stored secret; --unset-env then removes it.
    h.run_cli_ok(&["mcp", "edit", "fs", "--command", "mcp-fs2"]);
    assert!(mcp_json().contains("SUPER_SECRET"));
    let listed = json_out(&h, &["mcp", "list", "--agent", "claude", "--json"]);
    let fs = listed["effective"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fs")
        .expect("fs listed")
        .clone();
    assert_eq!(fs["command"], "mcp-fs2");
    assert_eq!(fs["provenance"], "global");
    assert_eq!(fs["envNames"], json!(["TOKEN"]));
    h.run_cli_ok(&["mcp", "edit", "fs", "--unset-env", "TOKEN"]);
    assert!(!mcp_json().contains("SUPER_SECRET"));
    h.run_cli_ok(&["mcp", "edit", "fs", "--clear-args"]);
    assert!(!mcp_json().contains("--root"));

    let before = mcp_json();
    for args in [
        &["mcp", "edit", "native-only", "--command", "x"][..],
        &["mcp", "remove", "native-only"][..],
    ] {
        let out = h.run_cli(args);
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(String::from_utf8_lossy(&out.stderr).contains("not an AoE-owned server"));
    }
    assert_eq!(mcp_json(), before);

    h.run_cli_ok(&["mcp", "remove", "fs"]);
    assert!(!h.run_cli(&["mcp", "remove", "fs"]).status.success());
}

/// #3050: discover, adopt, edit, share, and remove a skill while the external
/// source stays untouched unless it is explicitly taken over.
#[test]
#[parallel]
fn cli_skill_management_flow() {
    let mut h = TuiTestHarness::new_in_tmp("cli_skill_management");
    h.stop_daemon_on_drop();
    let source = h.home_path().join(".claude/skills/review");
    std::fs::create_dir_all(&source).unwrap();
    let original = "---\nname: review\ndescription: Review code\n---\n\nOriginal body\n";
    std::fs::write(source.join("SKILL.md"), original).unwrap();
    let source_text = || std::fs::read_to_string(source.join("SKILL.md")).unwrap();

    let listed = json_out(&h, &["skill", "list", "--json"]);
    assert!(listed["skills"].as_array().unwrap().iter().any(|skill| {
        skill["directory"] == "review"
            && skill["provenance"]["root"] == "claude-user"
            && skill["provenance"]["kind"] == "external"
    }));

    h.run_cli_ok(&["skill", "adopt", "claude-user", "review"]);
    assert_eq!(source_text(), original, "adopt must not touch the source");

    let edited = "---\nname: review\ndescription: Updated\n---\n\nEdited body\n";
    let edit = h.run_cli_with_stdin(&["skill", "edit", "review", "--file", "-"], edited);
    assert!(
        edit.status.success(),
        "skill edit failed: {}",
        String::from_utf8_lossy(&edit.stderr)
    );
    assert_eq!(h.run_cli_ok(&["skill", "view", "review"]), edited);

    // Sync writes the managed skill into every agent's own skills dir.
    h.run_cli_ok(&["skill", "sync", "--json"]);
    for root in ["gemini/skills", "agents/skills", "config/opencode/skills"] {
        let landed = h.home_path().join(format!(".{root}/review/SKILL.md"));
        assert!(landed.is_file(), "{} missing after sync", landed.display());
    }
    let listed = json_out(&h, &["skill", "list", "--json"]);
    let sources: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["directory"] == "review")
        .map(|s| s["provenance"]["root"].as_str().unwrap_or("aoe-managed"))
        .collect();
    assert_eq!(
        sources,
        vec!["aoe-managed", "claude-user"],
        "the copies AoE wrote must not be listed as more external skills"
    );

    // The user's own package is a conflict until `--replace` names it.
    let outcomes = json_out(&h, &["skill", "sync", "--root", "claude-user", "--json"]);
    assert_eq!(outcomes[0]["status"], "conflict", "{outcomes}");
    assert_eq!(source_text(), original);

    let outcomes = json_out(
        &h,
        &[
            "skill",
            "sync",
            "--root",
            "claude-user",
            "--replace",
            "review",
            "--json",
        ],
    );
    assert_eq!(outcomes[0]["status"], "updated", "{outcomes}");
    assert_eq!(source_text(), edited);

    // Removing the managed source and re-syncing withdraws every copy it made,
    // including the taken-over one, which is now AoE-owned.
    h.run_cli_ok(&["skill", "remove", "review"]);
    assert!(!app_dir_in(h.home_path()).join("skills/review").exists());
    h.run_cli_ok(&["skill", "sync"]);
    assert!(!h.home_path().join(".gemini/skills/review").exists());
    assert!(!source.exists());
}

/// `aoe stop` is a hidden trap that redirects to the scoped verbs rather than
/// silently doing nothing or tearing sessions down, and `aoe session capture`
/// reports a stopped session as empty in both output modes.
#[test]
#[parallel]
fn cli_stop_trap_redirects_and_capture_reports_a_stopped_session() {
    let h = TuiTestHarness::new("cli_capture_stopped");
    for argv in [vec!["stop"], vec!["stop", "abc123"], vec!["stop", "--all"]] {
        let stderr = h.run_cli_err(&argv);
        assert!(
            stderr.contains("aoe killall") && stderr.contains("aoe session stop"),
            "aoe {argv:?} should redirect to killall and session stop, got:\n{stderr}"
        );
    }

    let project = h.project_path();
    let session_id = h.add_session(&[project.to_str().unwrap(), "-t", "CaptureTest"]);
    let json = json_out(&h, &["session", "capture", &session_id, "--json"]);
    assert_eq!(json["status"], "stopped");
    assert_eq!(json["content"], "");
    assert_eq!(json["title"], "CaptureTest");
    // Plain-text mode prints nothing for a stopped pane, and still exits 0.
    assert!(h
        .run_cli_ok(&["session", "capture", &session_id])
        .trim()
        .is_empty());
}

#[tokio::test]
#[parallel]
async fn cli_terminal_stop_requires_a_daemon_that_advertises_support() {
    use agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION;
    use axum::{
        extract::Request,
        http::{Method, StatusCode},
        middleware::{self, Next},
        routing::get,
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let posted = Arc::new(AtomicBool::new(false));
    let observed_post = posted.clone();
    let app = Router::new()
        .route("/api/sessions", get(|| async { StatusCode::OK }))
        .route(
            "/api/runtime",
            get(|| async {
                Json(json!({
                    "protocol_version": RUNTIME_PROTOCOL_VERSION,
                    "epoch": "epoch",
                    "namespace": "fixture",
                    "local_owner": false,
                    "profiles": ["default"],
                    "read_only": false,
                    "cityhall_mode": false,
                    "health": {"state": "healthy"},
                    "interaction_capabilities": {"mutations": true, "native_interaction": false},
                }))
            }),
        )
        .route(
            "/api/runtime/snapshot",
            get(|| async {
                Json(json!({
                    "cursor": {"epoch": "epoch", "revision": 1},
                    "health": {"state": "healthy"},
                    "capabilities": {"mutations": true, "native_interaction": false},
                    "default_profile": "default",
                    "sessions": [{
                        "id": "session-id", "title": "Running session", "profile": "default",
                        "view": "terminal", "status": "Running",
                    }],
                    "profiles": [{"name": "default", "groups": [], "projects": []}],
                    "workspace_ordering": [],
                    "global_projects": [],
                }))
            }),
        )
        .fallback(get(|| async { StatusCode::OK }))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let posted = observed_post.clone();
            async move {
                if request.method() == Method::POST {
                    posted.store(true, Ordering::Relaxed);
                }
                next.run(request).await
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let error = tokio::task::spawn_blocking(move || {
        TuiTestHarness::new_in_tmp("cli_terminal_stop_old_daemon").run_cli_err(&[
            "--daemon-url",
            &url,
            "session",
            "stop",
            "session-id",
        ])
    })
    .await
    .unwrap();
    server.abort();

    assert!(
        error.contains("Daemon does not support CLI Terminal stop; upgrade the Daemon"),
        "{error}"
    );
    assert!(!posted.load(Ordering::Relaxed), "CLI sent a POST: {error}");
}

#[test]
#[parallel]
fn cli_terminal_stop_never_falls_back_and_uses_the_selected_profile() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_terminal_stop");
    h.use_claude_agent();
    h.stop_daemon_on_drop();
    let agent = h.home_path().join("stop-agent");
    write_executable(&agent, "#!/bin/sh\nexec sleep 60\n");
    let profile = app_dir_in(h.home_path()).join("profiles/work");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(profile.join("config.toml"), "").unwrap();
    let project = h.project_path();
    let title = "Shared title";
    let add = [
        "add",
        project.to_str().unwrap(),
        "-t",
        title,
        "--tool",
        "claude",
        "--cmd-override",
        agent.to_str().unwrap(),
        "--terminal-view",
    ];
    let default_id = h.add_session(&add[1..]);
    h.run_cli_ok(&[&["--profile", "work"][..], &add].concat());
    h.run_cli_ok(&["session", "start", &default_id]);
    h.run_cli_ok(&["--profile", "work", "session", "start", title]);
    h.run_cli_ok(&["serve", "--stop"]);

    let path = profile.join("sessions.json");
    let before = std::fs::read(&path).unwrap();
    let rows: Value = serde_json::from_slice(&before).unwrap();
    let name = tmux_name(rows[0]["id"].as_str().unwrap(), title);
    let other = tmux_name(&default_id, title);
    assert!(h.tmux_has_session(&name));
    assert!(h.tmux_has_session(&other));

    let command = ["--profile", "work", "session", "stop", title];
    let refused = h.run_cli(&[&["--no-autostart"][..], &command].concat());
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("autostart is disabled"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(h.tmux_has_session(&name));
    assert!(h.tmux_has_session(&other));

    assert_eq!(
        h.run_cli_ok(&command).trim(),
        "✓ Stopped session: Shared title"
    );
    assert!(!h.tmux_has_session(&name));
    assert!(h.tmux_has_session(&other));
    assert_eq!(
        h.run_cli_ok(&command).trim(),
        "Session already marked stopped: Shared title"
    );

    let default_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    let before = std::fs::read(&default_path).unwrap();
    let mismatch = h
        .cli_command(&["session", "stop", &default_id])
        .env("AOE_TMUX_SOCKET", h.home_path().join("unrelated.sock"))
        .output()
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("different tmux sockets"));
    assert_eq!(std::fs::read(&default_path).unwrap(), before);
    assert!(h.tmux_has_session(&other));
}

/// #3625: `aoe session capture` must run the profile's own
/// `[[agents.<name>.status_rules]]`, which the manifest-backed branch skipped,
/// so the CLI and the dashboard agree on a pane's status.
#[test]
#[parallel]
fn cli_session_capture_honors_configured_status_rules() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_capture_rules");
    h.install_path_command("opencode");

    let dir = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&dir).expect("create fake-bin dir");
    let agent = dir.join("fake-rules-agent");
    // No opencode manifest rule reads this text as Waiting, so a Waiting
    // verdict can only come from the configured rule.
    write_executable(&agent, "#!/bin/sh\necho 'deploy to prod?'\nsleep 60\n");
    h.append_config(
        "[[agents.opencode.status_rules]]\nstatus = \"waiting\"\ncontains = \"deploy to prod?\"",
    );

    let project = h.project_path();
    let session_id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "CaptureRules",
        "--tool",
        "opencode",
        "--cmd-override",
        agent.to_str().unwrap(),
    ]);
    h.run_cli_ok(&["session", "start", &session_id]);

    // The rule can only match once the pane has painted.
    let json = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        let out = h.run_cli(&["session", "capture", &session_id, "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        if parsed["content"]
            .as_str()
            .is_some_and(|c| c.contains("deploy to prod?"))
        {
            Ok(parsed)
        } else {
            Err(format!("fake agent has not painted yet: {stdout}"))
        }
    });
    assert_eq!(
        json["status"], "waiting",
        "a configured status rule must decide what `aoe session capture` reports (#3625)"
    );
}

#[test]
#[parallel]
fn cli_session_capture_reports_standard_omp_confirmation() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_omp_confirmation");
    let bin = h.install_path_command("omp");
    let agent = bin.join("omp");
    write_executable(
        &agent,
        "#!/bin/sh\ncat <<'PANEL'\n\
╭─ Confirm workspace operation ───────────────────────────╮
│  ❯ Yes                                                  │
│    No                                                   │
│ ↑/↓ navigate  ⏎ select  ⎋ cancel                        │
╰─────────────────────────────────────────────────────────╯
  ⎋ Waiting
╭── ⠋ 16s > model status ─╮
╰─
PANEL
exec sleep 60\n",
    );
    let project = h.project_path();
    let session_id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "OmpConfirm",
        "--tool",
        "omp",
        "--cmd-override",
        agent.to_str().unwrap(),
    ]);
    h.run_cli_ok(&["session", "start", &session_id]);
    let json = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        let out = h.run_cli(&["session", "capture", &session_id, "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        if parsed["content"]
            .as_str()
            .is_some_and(|content| content.contains("Confirm workspace operation"))
            && parsed["status"] == "waiting"
        {
            Ok(parsed)
        } else {
            Err(format!("OMP confirmation not Waiting: {stdout}"))
        }
    });
    assert_eq!(json["status"], "waiting");
}

#[test]
#[parallel]
fn cli_session_capture_preserves_persisted_omp_history_status() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_omp_history_status");
    let bin = h.install_path_command("omp");
    let agent = bin.join("omp");
    write_executable(
        &agent,
        "#!/bin/sh\nprintf '\\033]0;history-probe\\007'\ncat <<'PANEL'\n\
╭─ History ──────────────────────╮
│                                │
│ >                              │
│                                │
│ ❯ previous prompt              │
│                                │
│ ↑/↓ navigate · ⏎ select · ⎋ cancel │
│                                │
╰────────────────────────────────╯
PANEL
exec sleep 60\n",
    );
    let project = h.project_path();
    let session_id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "OmpHistory",
        "--tool",
        "omp",
        "--cmd-override",
        agent.to_str().unwrap(),
    ]);
    h.run_cli_ok(&["serve", "--stop"]);
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.run_cli_ok(&["session", "start", &session_id]);
    wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        let json = json_out(&h, &["session", "capture", &session_id, "--json"]);
        let content = json["content"].as_str().unwrap_or_default();
        if content.contains("previous prompt")
            && content.contains("╰────────────────────────────────╯")
        {
            Ok(())
        } else {
            Err(format!("history panel not painted: {json}"))
        }
    });
    for status in ["waiting", "running", "error"] {
        let mut sessions = h.read_sessions();
        let row = sessions
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["id"] == session_id)
            .unwrap();
        row["status"] = Value::String(status.to_owned());
        std::fs::write(h.sessions_path(), serde_json::to_vec(&sessions).unwrap()).unwrap();
        let captured = json_out(&h, &["session", "capture", &session_id, "--json"]);
        assert_eq!(captured["status"], status, "{captured}");
    }
}

/// Renaming renames the agent's tmux session (#431) and removing kills it.
#[test]
#[parallel]
fn cli_rename_and_rm_move_the_agent_tmux_session() {
    require_tmux!();
    let h = TuiTestHarness::new("cli_rename_tmux");
    let project = h.project_path();
    let session_id = h.add_session(&[project.to_str().unwrap(), "-t", "OldName"]);

    let old_name = tmux_name(&session_id, "OldName");
    h.tmux_new_detached(&old_name, "sleep 60");

    h.run_cli_ok(&["session", "rename", &session_id, "-t", "NewName"]);
    let new_name = tmux_name(&session_id, "NewName");
    assert!(
        !h.tmux_has_session(&old_name),
        "{old_name} should be renamed away"
    );
    assert!(h.tmux_has_session(&new_name), "{new_name} should exist");

    h.run_cli_ok(&["rm", &session_id, "--force"]);
    assert!(
        !h.tmux_has_session(&new_name),
        "tmux session {new_name} should be gone after aoe rm"
    );
}

/// Workspace creation runs the effective repository or profile on_create hooks.
#[test]
#[parallel]
fn cli_add_workspace_runs_effective_on_create_hooks() {
    for repo_hooks in [true, false] {
        let mut h = TuiTestHarness::new("cli_workspace_hooks");
        h.use_claude_agent();
        let project_a = h.home_path().join("project-a");
        let project_b = h.home_path().join("project-b");
        init_git_repo(&project_a);
        init_git_repo(&project_b);

        let marker = h.home_path().join("hook-ran.marker");
        let release = h.home_path().join("hook-release");
        let command = format!(
            "touch {}; while [ ! -e {} ]; do sleep .02; done",
            shell_words::quote(marker.to_str().unwrap()),
            shell_words::quote(release.to_str().unwrap()),
        );
        let hooks = format!(
            "[hooks]\non_create = [{}]",
            serde_json::to_string(&command).unwrap()
        );
        if repo_hooks {
            let repo_config = project_a.join(".agent-of-empires");
            std::fs::create_dir_all(&repo_config).expect("create .agent-of-empires dir");
            std::fs::write(repo_config.join("config.toml"), &hooks).expect("write repo config");
        } else {
            h.append_config(&hooks);
        }

        let mut args = vec![
            "add",
            project_a.to_str().unwrap(),
            "--repo",
            project_b.to_str().unwrap(),
            "-w",
            "feat/hook-test",
            "-b",
            "-t",
            "HookTest",
        ];
        if repo_hooks {
            args.push("--trust-hooks");
        }
        let mut pending = GatedCli::spawn(h.cli_command(&args), release);
        wait_until(Duration::from_secs(20), Duration::from_millis(20), || {
            let stderr = std::fs::read_to_string(pending.stderr.path()).unwrap();
            stderr
                .contains(&command)
                .then_some(())
                .ok_or_else(|| format!("pending hook command was not shown: {stderr}"))
        });
        std::fs::write(&pending.release, "release").unwrap();
        let result = pending.wait_with_output(Duration::from_secs(20));
        assert!(result.status.success(), "{result:?}");
        assert!(
            marker.exists(),
            "repo_hooks={repo_hooks}: hooks did not run"
        );
    }
}

/// #4060: a failing on_create names `--skip-on-create`, which keeps the session without running it.
#[test]
#[parallel]
fn cli_add_skip_on_create_keeps_a_session_whose_setup_fails() {
    let h = TuiTestHarness::new("cli_skip_on_create");
    let project = h.home_path().join("skip-project");
    init_git_repo(&project);
    let marker = h.home_path().join("on-create-ran");
    let command = format!(
        "touch {}; exit 3",
        shell_words::quote(marker.to_str().unwrap())
    );
    h.append_config(&format!(
        "[hooks]\non_create = [{}]",
        serde_json::to_string(&command).unwrap()
    ));
    let project = project.to_str().unwrap();

    let stderr = h.run_cli_err(&["add", project, "-t", "Failed"]);
    assert!(
        stderr.contains("Rerun with --skip-on-create"),
        "the failure names the flag: {stderr}"
    );
    assert!(marker.exists(), "the control run's hook did not run");
    std::fs::remove_file(&marker).unwrap();
    let sessions = h.try_read_sessions();
    assert!(
        !sessions
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["title"] == "Failed")),
        "the failed create was rolled back: {sessions}"
    );

    let stdout = h.run_cli_ok(&["add", project, "-t", "Kept", "--skip-on-create"]);
    assert!(!marker.exists(), "--skip-on-create still ran on_create");
    assert!(stdout.contains("Setup:   skipped"), "{stdout}");
    let sessions = h.read_sessions();
    assert_eq!(
        crate::harness::session_by_title(&sessions, "Kept")["created_without_setup"],
        true
    );
}

#[test]
#[parallel]
fn cli_set_worktree_name_edits_the_selected_profiles_moved_checkout() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_worktree_rename");
    h.use_claude_agent();
    h.stop_daemon_on_drop();
    let app = app_dir_in(h.home_path());
    let profile = app.join("profiles/work");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(
        profile.join("config.toml"),
        "[session]\ntie_workdir_to_name = false\n",
    )
    .unwrap();
    let repo = h.project_path();
    init_git_repo(&repo);
    let repo = repo.to_str().unwrap();
    h.add_session(&[repo, "-t", "Same title"]);
    let default_rows = h.read_sessions();
    h.run_cli_ok(&[
        "--profile",
        "work",
        "add",
        repo,
        "-t",
        "Same title",
        "-w",
        "original",
        "-b",
    ]);
    let sessions = profile.join("sessions.json");
    let rows: Value = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
    let original = Path::new(rows[0]["project_path"].as_str().unwrap());
    let refused = h.run_cli_err(&[
        "session",
        "set-worktree-name",
        "Same title",
        "--name",
        "refused",
    ]);
    assert!(refused.contains("not managed by aoe"), "{refused}");
    let external_parent = h.home_path().join("external-parent");
    std::fs::create_dir(&external_parent).unwrap();
    let external_parent = external_parent.canonicalize().unwrap();
    let external = external_parent.join("external-leaf");
    for (action, destination) in [("unlock", None), ("move", Some(external.as_path()))] {
        let output = Command::new("git")
            .args(["-C", repo, "worktree", action])
            .arg(original)
            .args(destination)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let new_path = external_parent.join("feature-final");
    let output = h.run_cli_ok(&[
        "--profile",
        "work",
        "session",
        "set-worktree-name",
        "Same title",
        "--name",
        "feature/final",
        "--rename-branch",
    ]);
    assert_eq!(
        output.trim(),
        format!(
            "✓ Worktree moved to: {}\n  Branch renamed to: feature/final",
            new_path.display()
        ),
    );
    assert!(!external.exists());
    let checkout = git2::Repository::open(&new_path).unwrap();
    assert_eq!(
        checkout.head().unwrap().shorthand().unwrap(),
        "feature/final"
    );
    let rows: Value = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
    assert_eq!(rows[0]["title"], "Same title");
    assert_eq!(rows[0]["project_path"], new_path.to_str().unwrap());
    assert_eq!(rows[0]["worktree_info"]["branch"], "feature/final");
    assert_eq!(h.read_sessions(), default_rows);

    let refused = h.run_cli_err(&[
        "--profile",
        "work",
        "session",
        "set-worktree-name",
        "Same title",
        "--name",
        "main",
        "--rename-branch",
    ]);
    assert!(
        refused.contains("conflicts with the requested edit"),
        "{refused}"
    );
    assert_eq!(
        checkout.head().unwrap().shorthand().unwrap(),
        "feature/final"
    );
    assert!(!external_parent.join("main").exists());
    let stored: Value = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
    assert_eq!(stored, rows);

    let id = rows[0]["id"].as_str().unwrap();
    set_cli_tmux_context(&mut h, id, "Same title");
    let refused = h.run_cli_err(&["session", "set-worktree-name", "--name", "refused"]);
    assert!(refused.contains("not in the selected profile"), "{refused}");
    assert!(new_path.is_dir());
    assert!(!external_parent.join("refused").exists());
    let unrelated = h.home_path().join("different-tmux.sock");
    h.set_env("AOE_TMUX_SOCKET", unrelated.to_str().unwrap());
    let local_path = external_parent.join("local-leaf");
    let output = h.run_cli_ok(&[
        "--profile",
        "work",
        "session",
        "set-worktree-name",
        "--name",
        "local-leaf",
    ]);
    assert_eq!(
        output.trim(),
        format!("✓ Worktree moved to: {}", local_path.display())
    );
    assert!(!new_path.exists());
    let checkout = git2::Repository::open(local_path).unwrap();
    assert_eq!(
        checkout.head().unwrap().shorthand().unwrap(),
        "feature/final"
    );
}

/// A healthy stub Daemon's `/api/runtime` reply, advertising only `capability`.
fn stub_runtime_info(capability: &str) -> axum::response::Response {
    use agent_of_empires::daemon::{
        RUNTIME_EPOCH_HEADER, RUNTIME_PROTOCOL_VERSION, RUNTIME_REVISION_HEADER,
    };
    use axum::response::IntoResponse;
    (
        [
            (RUNTIME_EPOCH_HEADER, "epoch"),
            (RUNTIME_REVISION_HEADER, "1"),
        ],
        axum::Json(json!({
            "protocol_version": RUNTIME_PROTOCOL_VERSION, "epoch": "epoch",
            "namespace": "fixture", "local_owner": false, "profiles": ["default"],
            "read_only": false, "cityhall_mode": false, "health": {"state": "healthy"},
            (capability): true,
            "interaction_capabilities": {"mutations": true, "native_interaction": false},
        })),
    )
        .into_response()
}

#[tokio::test]
#[parallel]
async fn cli_set_worktree_name_sanitizes_remote_bootstrap_and_snapshot_errors() {
    use axum::{http::StatusCode, routing::get, Router};

    for snapshot in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/api/runtime",
                get(move || async move {
                    if snapshot {
                        stub_runtime_info("cli_set_worktree_name")
                    } else {
                        use axum::response::IntoResponse;
                        (StatusCode::BAD_REQUEST, "bootstrap\u{1b}diagnostic").into_response()
                    }
                }),
            )
            .route(
                "/api/runtime/snapshot",
                get(|| async { (StatusCode::BAD_REQUEST, "snapshot\u{1b}diagnostic") }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = tokio::task::spawn_blocking(move || {
            TuiTestHarness::new_in_tmp("cli_worktree_remote_error").run_cli_err(&[
                "--daemon-url",
                &url,
                "session",
                "set-worktree-name",
                "example",
                "--name",
                "edited",
            ])
        })
        .await
        .unwrap();
        server.abort();
        let stage = if snapshot { "snapshot" } else { "bootstrap" };
        assert!(error.contains(&format!("{stage}diagnostic")), "{error:?}");
        assert!(!error.contains('\u{1b}'), "{error:?}");
    }
}

#[test]
#[parallel]
fn cli_set_worktree_name_never_writes_without_its_daemon() {
    let mut h = TuiTestHarness::new_in_tmp("cli_worktree_offline");
    h.use_claude_agent();
    h.stop_daemon_on_drop();
    h.append_config("[session]\ntie_workdir_to_name = false\n");
    let repo = h.project_path();
    init_git_repo(&repo);
    let id = h.add_session(&[repo.to_str().unwrap(), "-w", "original", "-b"]);
    h.run_cli_ok(&["serve", "--stop"]);
    let before = h.read_sessions();
    let path = Path::new(before[0]["project_path"].as_str().unwrap());
    let command = [
        "session",
        "set-worktree-name",
        &id,
        "--name",
        "refused",
        "--rename-branch",
    ];
    let error = h.run_cli_err(&[&["--no-autostart"][..], &command].concat());
    assert!(error.contains("autostart is disabled"), "{error}");
    assert_eq!(h.read_sessions(), before);
    assert!(path.is_dir());
    assert!(!path.with_file_name("refused").exists());
    let error = h.run_cli_err(&[
        "--daemon-url",
        "http://127.0.0.1:0",
        "session",
        "set-worktree-name",
        "--name",
        "refused",
    ]);
    assert!(
        error.contains("Specify a session ID or title when using a remote Daemon"),
        "{error}"
    );
    let error = h.run_cli_err(&[&["--daemon-url", "http://127.0.0.1:0"][..], &command].concat());
    assert!(
        error.contains("endpoint") || error.contains("transport"),
        "{error}"
    );
    assert_eq!(h.read_sessions(), before);

    h.run_cli_ok(&["serve", "--core-only", "--read-only", "--daemon"]);
    let error = h.run_cli_err(&command);
    assert!(error.contains("read-only"), "{error}");
    assert_eq!(h.read_sessions(), before);
    let checkout = git2::Repository::open(path).unwrap();
    assert_eq!(checkout.head().unwrap().shorthand().unwrap(), "original");
    assert!(!path.with_file_name("refused").exists());
}

/// #969: `aoe add -w <branch>` without `-b` attaches to an existing worktree
/// rather than bailing on the path collision, and does not claim ownership.
#[test]
#[parallel]
fn cli_add_attaches_to_existing_worktree() {
    let mut h = TuiTestHarness::new("cli_attach_existing");
    h.use_claude_agent();
    let project = h.home_path().join("attach-project");
    init_git_repo(&project);
    let project = project.to_str().unwrap();

    h.run_cli_ok(&[
        "add",
        project,
        "-w",
        "feat/existing",
        "-b",
        "-t",
        "FirstSession",
    ]);
    let output = h.run_cli_ok(&["add", project, "-w", "feat/existing", "-t", "SecondSession"]);

    let sessions = h.read_sessions();
    let second = crate::harness::session_by_title(&sessions, "SecondSession");
    let first = crate::harness::session_by_title(&sessions, "FirstSession");
    assert_eq!(second["project_path"], first["project_path"]);
    assert!(
        output.contains(second["project_path"].as_str().unwrap()),
        "{output}"
    );
    assert_eq!(second["worktree_info"]["managed_by_aoe"], false);
    assert_eq!(
        second["worktree_info"]["branch"].as_str(),
        Some("feat/existing")
    );
}

/// The CLI sanitizes an explicit `-w` branch the way the TUI and API do, and a
/// blank one falls back to a normal titled session rather than a `session`
/// branch.
#[test]
#[parallel]
fn cli_add_sanitizes_or_ignores_the_explicit_worktree_branch() {
    for (branch, expected_branch) in [
        (
            "Exploration and issues v2",
            Some("Exploration-and-issues-v2"),
        ),
        ("   ", None),
    ] {
        let mut h = TuiTestHarness::new("cli_branch_sanitize");
        h.use_claude_agent();
        let project = h.home_path().join("branch-project");
        init_git_repo(&project);
        h.run_cli_ok(&[
            "add",
            project.to_str().unwrap(),
            "-w",
            branch,
            "-b",
            "-t",
            "Sanitized",
        ]);

        let sessions = h.read_sessions();
        let session = crate::harness::session_by_title(&sessions, "Sanitized");
        assert_eq!(
            session["worktree_info"]["branch"].as_str(),
            expected_branch,
            "branch {branch:?}"
        );

        let listed = Command::new("git")
            .args(["branch", "--list"])
            .current_dir(&project)
            .output()
            .expect("git branch --list");
        let listed = String::from_utf8_lossy(&listed.stdout);
        match expected_branch {
            Some(name) => assert!(listed.contains(name), "{name} missing from:\n{listed}"),
            None => assert!(
                !listed.contains("session"),
                "a blank branch must not create the sanitizer fallback branch:\n{listed}"
            ),
        }
    }
}

/// A scratch session provisions a dir under `<app_dir>/scratch/`, which
/// `rm --purge` removes and `--keep-scratch` leaves behind.
#[test]
#[parallel]
fn cli_scratch_session_provisions_and_purges_its_dir() {
    for keep_scratch in [false, true] {
        let h = TuiTestHarness::new("cli_add_scratch");
        let stdout = h.run_cli_ok(&["add", "--scratch", "-t", "QuickScratch"]);
        assert!(
            stdout.contains("Scratch:") && stdout.contains("yes"),
            "expected the scratch summary line; got:\n{stdout}"
        );

        let sessions = h.read_sessions();
        let session = crate::harness::session_by_title(&sessions, "QuickScratch");
        assert_eq!(session["scratch"].as_bool(), Some(true));
        let path = Path::new(session["project_path"].as_str().expect("project_path")).to_path_buf();
        assert!(path.exists(), "scratch dir must exist: {}", path.display());
        assert_eq!(
            path.parent().and_then(|p| p.file_name()),
            Some(std::ffi::OsStr::new("scratch")),
            "scratch dir must sit under a `scratch/` parent: {}",
            path.display()
        );

        // A bare `rm` trashes the row (#2489), so purge to reach the cleanup.
        let mut args = vec!["rm", "--purge", "QuickScratch"];
        if keep_scratch {
            args.push("--keep-scratch");
        }
        h.run_cli_ok(&args);
        assert_eq!(
            path.exists(),
            keep_scratch,
            "keep_scratch={keep_scratch}: {}",
            path.display()
        );
        assert!(
            h.read_sessions()
                .as_array()
                .is_some_and(|rows| rows.is_empty()),
            "the session row goes even with --keep-scratch"
        );
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// `aoe add --effort` stores the explicit effort on a structured session, and
/// each refusal happens before the scratch dir is provisioned.
#[test]
#[parallel]
fn cli_add_effort_is_stored_and_refusals_provision_nothing() {
    let mut h = TuiTestHarness::new("cli_add_effort");
    h.install_path_command("fake-agent");
    h.install_path_command("claude-agent-acp");

    h.run_cli_ok(&[
        "add",
        "--scratch",
        "-t",
        "Effort",
        "-c",
        "fake-agent",
        "--structured-view",
        "--effort",
        " high ",
    ]);
    let sessions = h.read_sessions();
    let session = crate::harness::session_by_title(&sessions, "Effort");
    assert_eq!(session["acp_effort"].as_str(), Some("high"));

    let scratch_root = app_dir_in(h.home_path()).join("scratch");
    let provisioned = || std::fs::read_dir(&scratch_root).map_or(0, Iterator::count);
    let before = provisioned();
    for (extra, expect) in [
        (
            &["--structured-view", "--effort", "  "][..],
            "cannot be empty",
        ),
        (&["--effort", "high"][..], "needs the structured view"),
    ] {
        let mut args = vec!["add", "--scratch", "-t", "Refused", "-c", "fake-agent"];
        args.extend_from_slice(extra);
        let out = h.run_cli(&args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && stderr.contains(expect), "{stderr}");
        assert_eq!(provisioned(), before, "a refused add must not provision");
    }
}

/// An explicit `--agent` whose relative adapter is missing is refused after the scratch dir
/// is provisioned, so the refusal must remove it.
#[test]
#[parallel]
fn cli_add_missing_relative_adapter_leaves_no_scratch_dir() {
    let h = TuiTestHarness::new("cli_add_missing_adapter");
    h.append_config("[session.agent_acp_cmd]\nfake = \"./missing-acp\"");

    let stderr = h.run_cli_err(&["add", "--scratch", "-t", "Refused", "--agent", "fake"]);
    assert!(stderr.contains("is not installed"), "{stderr}");

    let scratch_root = app_dir_in(h.home_path()).join("scratch");
    assert_eq!(
        std::fs::read_dir(&scratch_root).map_or(0, Iterator::count),
        0,
        "the refused add left its scratch dir behind"
    );
}

/// #1051: `aoe ps --json` is fail-soft on an empty profile with no tmux
/// server: an empty array and exit 0, never a failed substrate probe.
#[test]
#[parallel]
fn cli_ps_empty_json() {
    let h = TuiTestHarness::new("cli_ps_empty_json");
    assert_eq!(json_out(&h, &["ps", "--json"]), json!([]));
}

/// `aoe send` straight after `aoe session start` (what a headless dispatcher
/// must do) waits for the agent's readiness marker instead of typing into a
/// still-booting pane. `--tool opencode` exercises the real registered marker;
/// that the wait blocks until the marker appears is unit-tested in
/// `src/tmux/session.rs`.
#[test]
#[parallel]
fn cli_send_waits_for_slow_boot_before_typing() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_send_settle_wait");
    h.install_path_command("opencode");

    let dir = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&dir).expect("create fake-bin dir");
    let fake_agent = dir.join("fake-slow-agent");
    // Boots slowly, prints opencode's input-ready text, then echoes one line.
    write_executable(
        &fake_agent,
        "#!/bin/sh\n\
         echo '=== Fake Agent booting ==='\n\
         sleep 1\n\
         echo 'Ask anything...'\n\
         read -r line\n\
         echo \"GOT:[$line]\"\n\
         sleep 60\n",
    );

    let project = h.project_path();
    let session_id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "SlowBootSend",
        "--tool",
        "opencode",
        "--cmd-override",
        fake_agent.to_str().unwrap(),
    ]);
    h.run_cli_ok(&["session", "start", &session_id]);
    // `session start` returns as soon as the pane exists, before the boot delay.
    h.run_cli_ok(&["send", &session_id, "hello there"]);

    // The echo only appears once the agent's `read -r line` returned.
    let pane = format!("{}:^.0", tmux_name(&session_id, "SlowBootSend"));
    wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        let out = h
            .tmux()
            .args(["capture-pane", "-t", &pane, "-p"])
            .output()
            .expect("capture-pane");
        let content = String::from_utf8_lossy(&out.stdout).to_string();
        if content.contains("GOT:[hello there]") {
            // The tty echoes typed input at once, so early typing shows up above the marker.
            let marker = content.find("Ask anything...").expect("marker printed");
            let typed = content.find("hello there").expect("message echoed");
            assert!(
                typed > marker,
                "message typed before the agent was ready:\n{content}"
            );
            Ok(())
        } else {
            Err(format!("agent has not echoed the message:\n{content}"))
        }
    });
}

#[test]
#[parallel]
fn cli_list_and_show_expose_lifecycle_state() {
    let h = TuiTestHarness::new("cli_list_state");
    let project = h.project_path();
    h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", "State Probe"]);
    let show = |h: &TuiTestHarness| json_out(h, &["session", "show", "State Probe", "--json"]);
    // #4467: local writes return before Daemon adoption.
    let adopted = |args: &[&str], ready: fn(&Value) -> bool| {
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            let value = json_out(&h, args);
            if ready(&value) {
                Ok(value)
            } else {
                Err(format!("Daemon has not adopted {args:?}: {value}"))
            }
        })
    };

    let live = json_out(&h, &["list", "--json", "--state=live"]);
    assert_eq!(live[0]["state"], "live");
    assert!(live[0].get("trashed_at").is_none());
    let shown = show(&h);
    assert_eq!(shown["state"], "live");
    assert!(shown.get("snoozed_until").is_none());
    // `pinned_at` has no CLI producer; it is set from the web sidebar.
    assert!(shown.get("pinned_at").is_none());

    h.run_cli_ok(&["session", "snooze", "State Probe", "--minutes", "5"]);
    let snoozed = adopted(&["list", "--json"], |rows| {
        rows[0]["title"] == "State Probe"
            && rows[0]["state"] == "live"
            && rows[0]["snoozed_until"].is_string()
    });
    assert_eq!(snoozed[0]["state"], "live");
    assert!(snoozed[0]["snoozed_until"].is_string());
    let snoozed = adopted(&["session", "show", "State Probe", "--json"], |row| {
        row["snoozed_until"].is_string()
    });
    assert!(snoozed["snoozed_until"].is_string());

    h.run_cli_ok(&["session", "archive", "State Probe"]);
    let archived = adopted(&["session", "show", "State Probe", "--json"], |row| {
        row["state"] == "archived" && row["archived_at"].is_string()
    });
    assert_eq!(archived["state"], "archived");
    assert!(archived["archived_at"].is_string());
    assert!(archived.get("trashed_at").is_none());

    h.run_cli_ok(&["rm", "State Probe"]);
    let trashed = adopted(&["session", "show", "State Probe", "--json"], |row| {
        row["state"] == "trashed" && row["trashed_at"].is_string() && row["archived_at"].is_string()
    });
    assert_eq!(
        trashed["state"], "trashed",
        "trashed outranks archived, and archived_at survives the trash"
    );
    assert!(trashed["trashed_at"].is_string());
    assert!(trashed["archived_at"].is_string());

    let listed = json_out(&h, &["list", "--json", "--state=trashed"]);
    assert_eq!(listed[0]["title"], "State Probe");
    assert_eq!(listed[0]["state"], "trashed");
    assert_eq!(
        json_out(&h, &["list", "--json", "--state=live"]),
        json!([]),
        "an empty filtered listing must stay parseable"
    );
}

/// #3267: `aoe acp doctor` runs its version-gate probe on configured agents,
/// so a present-but-stale adapter reads `[!! ]` with remediation. The pinned
/// bundled copy decides the verdict whenever it is installed, because spawn
/// prefers it over a stale PATH copy.
#[test]
#[parallel]
fn cli_acp_doctor_flags_adapters_below_the_version_floor() {
    let at_floor = agent_of_empires::acp::agent_compat::CLAUDE_AGENT_ACP_MIN_VERSION;
    // (PATH adapter version, bundled adapter version, expected mark)
    let cases = [
        (Some("0.37.0"), None, "[!! ] claude"),
        (Some("0.37.0"), Some(at_floor), "[OK] claude"),
        (Some("0.37.0"), Some("0.44.0"), "[!! ] claude"),
        (None, Some(at_floor), "[OK] claude"),
        (None, Some("0.44.0"), "[!! ] claude"),
    ];
    for (path_version, bundle_version, expected) in cases {
        let label = format!("path={path_version:?} bundle={bundle_version:?}");
        let mut h = TuiTestHarness::new("cli_acp_doctor");
        match path_version {
            Some(version) => {
                let bin = h.home_path().join("fixture-bin");
                std::fs::create_dir_all(&bin).expect("create fixture bin dir");
                write_executable(
                    &bin.join("claude-agent-acp"),
                    &format!("#!/bin/sh\necho {version}\n"),
                );
                h.add_path_dir(&bin);
            }
            // A global adapter would route the listing through the
            // PATH-present branch; every call here uses absolute paths.
            None => h.set_env("PATH", ""),
        }
        if let Some(version) = bundle_version {
            let bin = h.home_path().join(
                ".config/agent-of-empires-dev/acp-worker/adapters/claude-agent-acp/node_modules/.bin",
            );
            std::fs::create_dir_all(&bin).expect("create bundle bin dir");
            write_executable(
                &bin.join("claude-agent-acp"),
                &format!("#!/bin/sh\necho {version}\n"),
            );
        }

        let stdout = String::from_utf8_lossy(&h.run_cli(&["acp", "doctor"]).stdout).into_owned();
        assert!(stdout.contains(expected), "{label}: {stdout}");
        let other = if expected.starts_with("[OK]") {
            "[!! ] claude"
        } else {
            "[OK] claude"
        };
        assert!(!stdout.contains(other), "{label}: {stdout}");
        if expected.starts_with("[!! ]") && path_version.is_some() && bundle_version.is_none() {
            assert!(stdout.contains("installed 0.37.0; requires >="), "{stdout}");
            assert!(
                stdout.contains("npm install -g @agentclientprotocol/claude-agent-acp@latest"),
                "{stdout}"
            );
        }
    }
}

#[test]
#[parallel]
fn cli_migration_34_37_43_persists_policy_and_second_run_bytes() {
    let completed_checkpoint = agent_of_empires::migrations::current_schema_version();
    for version in [34, 37, 43] {
        let h = TuiTestHarness::new("cli_policy_upgrade");
        let app = app_dir_in(h.home_path());
        std::fs::write(app.join(".schema_version"), version.to_string()).unwrap();
        let retained = agent_of_empires::session::config::AppStateConfig {
            sort_order: Some(agent_of_empires::session::config::SortOrder::Custom),
            sessions_created: 19,
            sessions_created_seeded: true,
            tips_seen: vec!["retained-tip".into()],
            ..Default::default()
        };
        let state = toml::to_string_pretty(&toml::Table::try_from(&retained).unwrap()).unwrap();
        std::fs::write(app.join("state.toml"), &state).unwrap();
        let identity = "01234567-89ab-4cde-8fab-0123456789ab";
        let row = json!({
            "id":"retained",
            "title":"Retained legacy session",
            "project_path":h.project_path().to_str().unwrap(),
            "created_at":"2026-10-10T00:00:00Z",
            "tool":"fake-agent",
            "trashed_at":"2026-10-11T00:00:00Z",
            "trash_lifecycle_id":identity,
            "lifecycle_generation":7,
            "failed_purge":{"trashed_at":"2026-10-11T00:00:00Z","trash_lifecycle_id":identity,"lifecycle_generation":7,"forced":true}
        });
        let sessions = app.join("profiles/default/sessions.json");
        std::fs::write(&sessions, json!([row]).to_string()).unwrap();
        let launch = json!({"schema":2,"pid":42,"instance_id":"retained-instance","auth_mode":"token","remote":false});
        for name in ["serve.launch", "serve.rollback.launch"] {
            std::fs::write(app.join(name), launch.to_string()).unwrap();
        }
        std::fs::write(app.join("serve.passphrase"), "secondary login").unwrap();
        let journal = "{\"version\":2,\"owners\":[]}\n";
        std::fs::write(app.join("pending-purge-owners.json"), journal).unwrap();
        let first = h.run_cli(&["settings", "explain", "acp.default_agent"]);
        assert!(
            first.status.success(),
            "schema={version}: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(app.join(".schema_version"))
                .unwrap()
                .parse::<u32>()
                .unwrap(),
            completed_checkpoint
        );
        for name in ["serve.launch", "serve.rollback.launch"] {
            let converted: Value =
                serde_json::from_slice(&std::fs::read(app.join(name)).unwrap()).unwrap();
            assert_eq!(converted["pid"], 42);
            assert_eq!(converted["instance_id"], "retained-instance");
            assert_eq!(converted["auth_mode"], "token");
            assert_eq!(converted["has_passphrase"], true);
        }
        let converted: Value = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
        assert_eq!(converted[0]["trash_lifecycle_id"], identity);
        assert_eq!(converted[0]["failed_purge"]["forced"], true);
        assert_eq!(converted[0].get("terminal_scopes"), Some(&Value::Null), "the real legacy upgrade must publish unresolved authority, not invent an empty known-unscoped list");
        assert_eq!(
            std::fs::read_to_string(app.join("state.toml")).unwrap(),
            state
        );
        let paths = [
            app.join("state.toml"),
            sessions,
            app.join("serve.launch"),
            app.join("serve.rollback.launch"),
            app.join("serve.rollback.passphrase"),
            app.join("pending-purge-owners.json"),
        ];
        let bytes: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        let second = h.run_cli(&["settings", "explain", "acp.default_agent"]);
        assert!(
            second.status.success(),
            "{}",
            String::from_utf8_lossy(&second.stderr)
        );
        for (path, before) in paths.iter().zip(bytes) {
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }
}

struct GatedCli {
    child: std::process::Child,
    release: std::path::PathBuf,
    stdout: tempfile::NamedTempFile,
    stderr: tempfile::NamedTempFile,
}

impl GatedCli {
    fn spawn(mut command: Command, release: std::path::PathBuf) -> Self {
        // Files avoid pipe backpressure and EOF waits on inherited descriptors.
        let stdout = tempfile::NamedTempFile::new().unwrap();
        let stderr = tempfile::NamedTempFile::new().unwrap();
        let child = command
            .stdin(std::process::Stdio::null())
            .stdout(stdout.reopen().unwrap())
            .stderr(stderr.reopen().unwrap())
            .spawn()
            .expect("spawn gated CLI");
        Self {
            child,
            release,
            stdout,
            stderr,
        }
    }

    fn wait_with_output(&mut self, timeout: Duration) -> std::process::Output {
        let status = wait_until(timeout, Duration::from_millis(20), || {
            self.child.try_wait().unwrap().ok_or_else(|| {
                format!(
                    "CLI did not exit; stderr: {}",
                    std::fs::read_to_string(self.stderr.path()).unwrap()
                )
            })
        });
        std::process::Output {
            status,
            stdout: std::fs::read(self.stdout.path()).unwrap(),
            stderr: std::fs::read(self.stderr.path()).unwrap(),
        }
    }
}

impl Drop for GatedCli {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "release");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn gated_cli_collects_large_output_and_reaps_after_timeout() {
    let root = tempfile::tempdir().unwrap();
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "i=0; while [ \"$i\" -lt 8192 ]; do printf '0123456789abcdef'; printf 'fedcba9876543210' >&2; i=$((i+1)); done; exit 7",
    ]);
    let mut pending = GatedCli::spawn(command, root.path().join("normal-release"));
    let output = pending.wait_with_output(Duration::from_secs(10));
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"0123456789abcdef".repeat(8192));
    assert_eq!(output.stderr, b"fedcba9876543210".repeat(8192));
    drop(pending);

    let mut command = Command::new("/bin/sh");
    command.args(["-c", "printf waiting >&2; exec sleep 600"]);
    let release = root.path().join("timeout-release");
    let mut pending = GatedCli::spawn(command, release.clone());
    wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        (std::fs::read(pending.stderr.path()).unwrap() == b"waiting")
            .then_some(())
            .ok_or_else(|| "child did not enter its blocking phase".to_owned())
    });
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pending.child.id()).unwrap());
    let timed_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pending.wait_with_output(Duration::from_millis(50))
    }));
    assert!(timed_out.is_err());
    drop(pending);
    assert!(release.exists());
    assert_eq!(
        nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)),
        Err(nix::errno::Errno::ECHILD),
        "timed-out child must be reaped"
    );
}

#[test]
#[parallel]
fn cli_agent_probe_does_not_block_daemon_requests() {
    require_tmux!();
    let mut h = TuiTestHarness::new("cli_probe_executor");
    h.set_env("TOKIO_WORKER_THREADS", "1");
    let entered = h.home_path().join("probe-entered");
    let release = h.home_path().join("probe-release");
    let shell = h.home_path().join("probe-shell");
    write_executable(
        &shell,
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n*aoe-review-missing*) : > {}; while [ ! -e {} ]; do sleep .02; done; exit 1;;\nesac\nexec /bin/bash \"$@\"\n",
            shell_words::quote(entered.to_str().unwrap()),
            shell_words::quote(release.to_str().unwrap()),
        ),
    );
    h.set_env("SHELL", &shell);
    h.append_config("[session]\nagent_command_override = { fake-agent = \"aoe-review-missing\" }");
    let port = h.start_daemon();
    let project = h.project_path();
    let mut pending = GatedCli::spawn(
        h.cli_command(&[
            "add",
            project.to_str().unwrap(),
            "-t",
            "probe",
            "--cmd",
            "fake-agent",
        ]),
        release,
    );
    wait_until(Duration::from_secs(20), Duration::from_millis(20), || {
        entered
            .exists()
            .then_some(())
            .ok_or_else(|| "probe not entered".to_owned())
    });
    let response = tokio::runtime::Runtime::new().unwrap().block_on(async {
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/api/runtime"))
            .timeout(Duration::from_secs(3))
            .send()
            .await
    });
    std::fs::write(&pending.release, "release").unwrap();
    let output = pending.wait_with_output(Duration::from_secs(20));
    assert_eq!(response.unwrap().status(), reqwest::StatusCode::OK);
    assert!(
        !output.status.success(),
        "the missing program became available"
    );
    if h.sessions_path().exists() {
        assert_eq!(h.read_sessions(), json!([]));
    }
}

#[test]
#[parallel]
fn cli_launch_waits_for_a_hook_beyond_the_read_timeout() {
    require_tmux!();
    let h = TuiTestHarness::new("cli_long_launch_hook");
    let entered = h.home_path().join("launch-entered");
    let release = h.home_path().join("launch-release");
    let ready = h.home_path().join("agent-ready");
    let agent = h.home_path().join("held-agent");
    write_executable(
        &agent,
        &format!(
            "#!/bin/sh\n: > {}\nexec sleep 600\n",
            shell_words::quote(ready.to_str().unwrap())
        ),
    );
    h.append_config(&format!(
        "[session]\ndefault_tool = \"held-agent\"\ncustom_agents = {{ held-agent = {} }}",
        serde_json::to_string(agent.to_str().unwrap()).unwrap()
    ));
    let project = h.project_path();
    std::fs::create_dir(project.join(".agent-of-empires")).unwrap();
    std::fs::write(
        project.join(".agent-of-empires/config.toml"),
        format!(
            "[hooks]\non_launch = [{}]",
            serde_json::to_string(&format!(
                "printf x >> {}; while [ ! -e {} ]; do sleep .02; done",
                shell_words::quote(entered.to_str().unwrap()),
                shell_words::quote(release.to_str().unwrap())
            ))
            .unwrap()
        ),
    )
    .unwrap();
    let mut pending = GatedCli::spawn(
        h.cli_command(&[
            "add",
            project.to_str().unwrap(),
            "-t",
            "long-hook",
            "--trust-hooks",
            "--launch",
        ]),
        release,
    );
    wait_until(Duration::from_secs(20), Duration::from_millis(20), || {
        entered
            .exists()
            .then_some(())
            .ok_or_else(|| "hook not entered".to_owned())
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut exited_early = false;
    while std::time::Instant::now() < deadline {
        if pending.child.try_wait().unwrap().is_some() {
            exited_early = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&pending.release, "release").unwrap();
    let output = pending.wait_with_output(Duration::from_secs(20));
    assert!(!exited_early, "{output:?}");
    assert!(output.status.success(), "{output:?}");
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        ready
            .exists()
            .then_some(())
            .ok_or_else(|| "agent not launched".to_owned())
    });
    assert_eq!(std::fs::read_to_string(entered).unwrap(), "x");
    assert_eq!(h.read_sessions().as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_repo_base_uses_original_symlink_names_without_hiding_ambiguity() {
    let mut h = TuiTestHarness::new("cli_repo_base_alias");
    h.use_claude_agent();
    let primary = h.home_path().join("primary");
    let added = h.home_path().join("api");
    let other = h.home_path().join("other");
    let mut expected = Vec::new();
    for path in [&primary, &added, &other] {
        init_git_repo(path);
        let repo = git2::Repository::open(path).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let mut tree = repo.treebuilder(Some(&parent.tree().unwrap())).unwrap();
        tree.insert("develop", repo.blob(b"base branch").unwrap(), 0o100644)
            .unwrap();
        let tree = repo.find_tree(tree.write().unwrap()).unwrap();
        let oid = repo
            .commit(
                Some("refs/heads/develop"),
                &signature,
                &signature,
                "base",
                &tree,
                &[&parent],
            )
            .unwrap();
        expected.push(oid);
    }
    let primary_alias = h.home_path().join("app-link");
    let added_alias = h.home_path().join("api-link");
    std::os::unix::fs::symlink(&primary, &primary_alias).unwrap();
    std::os::unix::fs::symlink(&added, &added_alias).unwrap();
    h.add_session(&[
        primary_alias.to_str().unwrap(),
        "-t",
        "aliases",
        "-w",
        "alias-bases",
        "-b",
        "--repo",
        added_alias.to_str().unwrap(),
        "--repo-base",
        "app-link=develop",
        "--repo-base",
        "api-link=develop",
    ]);
    let rows = h.read_sessions();
    let row = crate::harness::session_by_title(&rows, "aliases");
    let workspace = Path::new(row["project_path"].as_str().unwrap());
    for (name, expected) in ["primary", "api"].into_iter().zip(expected) {
        let checkout = git2::Repository::open(workspace.join(name)).unwrap();
        assert_eq!(checkout.head().unwrap().target(), Some(expected));
    }
    let aliases = h.home_path().join("aliases");
    std::fs::create_dir(&aliases).unwrap();
    let ambiguous = aliases.join("api");
    std::os::unix::fs::symlink(&other, &ambiguous).unwrap();
    h.run_cli_err(&[
        "add",
        primary.to_str().unwrap(),
        "-t",
        "ambiguous",
        "-w",
        "ambiguous",
        "-b",
        "--repo",
        added.to_str().unwrap(),
        "--repo",
        ambiguous.to_str().unwrap(),
        "--repo-base",
        "api=develop",
    ]);
    assert_eq!(h.read_sessions(), rows);
    assert!(git2::Repository::open(&other)
        .unwrap()
        .find_branch("ambiguous", git2::BranchType::Local)
        .is_err());
}

#[cfg(target_os = "linux")]
#[test]
#[parallel]
fn cli_review_boundary_sigint_during_launch_preserves_the_created_session() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    require_tmux!();
    let h = TuiTestHarness::new("cli_interrupt_launch");
    let created = h.home_path().join("create-count");
    let entered = h.home_path().join("launch-entered");
    let release = h.home_path().join("launch-release");
    let finished = h.home_path().join("launch-finished");
    let agent = h.home_path().join("held-agent");
    write_executable(&agent, "#!/bin/sh\nexec sleep 600\n");
    h.append_config(&format!(
        "[session]\ndefault_tool = \"held-agent\"\ncustom_agents = {{ held-agent = {} }}",
        serde_json::to_string(agent.to_str().unwrap()).unwrap()
    ));
    let project = h.project_path();
    std::fs::create_dir(project.join(".agent-of-empires")).unwrap();
    std::fs::write(
        project.join(".agent-of-empires/config.toml"),
        format!(
            "[hooks]\non_create = [{}]\non_launch = [{}]",
            serde_json::to_string(&format!(
                "printf x >> {}",
                shell_words::quote(created.to_str().unwrap())
            ))
            .unwrap(),
            serde_json::to_string(&format!(
                "printf x >> {}; while [ ! -e {} ]; do sleep .02; done; printf x >> {}",
                shell_words::quote(entered.to_str().unwrap()),
                shell_words::quote(release.to_str().unwrap()),
                shell_words::quote(finished.to_str().unwrap())
            ))
            .unwrap(),
        ),
    )
    .unwrap();
    let mut pending = GatedCli::spawn(
        h.cli_command(&[
            "add",
            project.to_str().unwrap(),
            "-t",
            "interrupted-launch",
            "--trust-hooks",
            "--launch",
        ]),
        release,
    );
    wait_until(Duration::from_secs(20), Duration::from_millis(20), || {
        entered
            .exists()
            .then_some(())
            .ok_or_else(|| "launch hook not entered".to_owned())
    });
    let pid = pending.child.id();
    wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let caught = status
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .unwrap();
        let mask = u64::from_str_radix(caught.trim(), 16).unwrap();
        (mask & (1 << (libc::SIGINT - 1)) != 0)
            .then_some(())
            .ok_or_else(|| "SIGINT handler not installed".to_owned())
    });
    kill(Pid::from_raw(i32::try_from(pid).unwrap()), Signal::SIGINT).unwrap();
    wait_until(Duration::from_secs(3), Duration::from_millis(20), || {
        pending
            .child
            .try_wait()
            .unwrap()
            .ok_or_else(|| "CLI ignored SIGINT while launch remained blocked".to_owned())
    });
    let output = pending.wait_with_output(Duration::from_secs(3));
    assert!(!output.status.success(), "{output:?}");
    let rows = h.read_sessions();
    let row = crate::harness::session_by_title(&rows, "interrupted-launch");
    assert!(String::from_utf8_lossy(&output.stderr).contains(row["id"].as_str().unwrap()));
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(&created).unwrap(), "x");
    assert_eq!(std::fs::read_to_string(&entered).unwrap(), "x");
    h.run_cli_ok(&["serve", "--status"]);
    std::fs::write(&pending.release, "release").unwrap();
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        finished
            .exists()
            .then_some(())
            .ok_or_else(|| "launch hook did not finish".to_owned())
    });
    assert_eq!(std::fs::read_to_string(created).unwrap(), "x");
    assert_eq!(std::fs::read_to_string(entered).unwrap(), "x");
}

#[test]
#[parallel]
fn cli_review_boundary_repo_base_from_a_linked_worktree() {
    let mut h = TuiTestHarness::new("cli_linked_repo_base");
    h.use_claude_agent();
    let primary = h.home_path().join("principal");
    init_git_repo(&primary);
    let repo = git2::Repository::open(&primary).unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let signature = git2::Signature::now("Test", "test@example.com").unwrap();
    let expected = repo
        .commit(
            Some("refs/heads/develop"),
            &signature,
            &signature,
            "develop",
            &parent.tree().unwrap(),
            &[&parent],
        )
        .unwrap();
    let linked = h.home_path().join("old-worktree");
    repo.worktree("old-worktree", &linked, None).unwrap();
    let selectors = [
        "principal".to_owned(),
        primary.to_str().unwrap().to_owned(),
        "old-worktree".to_owned(),
        linked.to_str().unwrap().to_owned(),
    ];
    for (index, selector) in selectors.iter().enumerate() {
        let title = format!("linked-base-{index}");
        let branch = format!("from-linked-{index}");
        h.add_session(&[
            linked.to_str().unwrap(),
            "-t",
            &title,
            "-w",
            &branch,
            "-b",
            "--repo-base",
            &format!("{selector}=develop"),
        ]);
        let rows = h.read_sessions();
        let row = crate::harness::session_by_title(&rows, &title);
        let checkout = git2::Repository::open(row["project_path"].as_str().unwrap()).unwrap();
        assert_eq!(checkout.head().unwrap().target(), Some(expected));

        let title = format!("linked-workspace-{index}");
        let branch = format!("workspace-from-linked-{index}");
        h.add_session(&[
            linked.to_str().unwrap(),
            "-t",
            &title,
            "-w",
            &branch,
            "-b",
            "--workspace",
            "--repo-base",
            &format!("{selector}=develop"),
        ]);
        let rows = h.read_sessions();
        let row = crate::harness::session_by_title(&rows, &title);
        let worktree = row["workspace_info"]["repos"][0]["worktree_path"]
            .as_str()
            .unwrap();
        let checkout = git2::Repository::open(worktree).unwrap();
        assert_eq!(checkout.head().unwrap().target(), Some(expected));
    }
    let before = h.read_sessions();
    h.run_cli_err(&[
        "add",
        linked.to_str().unwrap(),
        "-t",
        "duplicate-base",
        "-w",
        "duplicate-base",
        "-b",
        "--repo-base",
        "principal=develop",
        "--repo-base",
        "old-worktree=develop",
    ]);
    assert_eq!(h.read_sessions(), before);
    assert!(repo
        .find_branch("duplicate-base", git2::BranchType::Local)
        .is_err());
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_sandbox_images_preserve_normalization_and_default_fallback() {
    // Blank resolves to the automatic image; its tag policy is tested where it is derived.
    let automatic = agent_of_empires::containers::sandbox_image::automatic_sandbox_image();
    for (flag, configured, expected) in [
        (Some(" ubuntu:latest "), "ignored:latest", "ubuntu:latest"),
        (None, " ubuntu:latest ", "ubuntu:latest"),
        (None, "   ", automatic),
        (Some("   "), " custom:latest ", "custom:latest"),
        (Some(""), "   ", automatic),
    ] {
        let mut h = TuiTestHarness::new("cli_sandbox_image");
        h.use_claude_agent();
        let bin = h.install_path_command("docker");
        write_executable(
            &bin.join("docker"),
            "#!/bin/sh\ncase \"$1\" in\n--version|version|info) exit 0;;\nesac\nexit 1\n",
        );
        h.append_config(&format!(
            "[sandbox]\ncontainer_runtime = \"docker\"\ndefault_image = {configured:?}\n"
        ));
        let project = h.project_path();
        let mut args = vec![
            "add",
            project.to_str().unwrap(),
            "-t",
            "image-normalization",
            "--sandbox",
        ];
        if let Some(image) = flag {
            args.extend(["--sandbox-image", image]);
        }
        h.run_cli_ok(&args);
        let rows = h.read_sessions();
        let row = crate::harness::session_by_title(&rows, "image-normalization");
        assert_eq!(row["sandbox_info"]["image"], expected);
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_deferred_sandbox_preserves_offline_creation_and_runtime_guards() {
    for (default_sandbox, create_hook, no_sandbox) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let mut h = TuiTestHarness::new_in_tmp("cli_deferred_sandbox");
        h.use_claude_agent();
        h.stop_daemon_on_drop();
        let engine_down = h.home_path().join("engine-down");
        let container_effect = h.home_path().join("container-effect");
        let create_effect = h.home_path().join("create-effect");
        let launch_effect = h.home_path().join("launch-effect");
        let bin = h.install_path_command("docker");
        write_executable(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n\
                 --version) exit 0;;\n\
                 info) test ! -f {}; exit $?;;\n\
                 create|run) : > {}; exit 1;;\n\
                 container|inspect) echo 'Error: No such container: fixture' >&2; exit 1;;\n\
                 esac\nexit 1\n",
                shell_words::quote(engine_down.to_str().unwrap()),
                shell_words::quote(container_effect.to_str().unwrap()),
            ),
        );
        let on_create = if create_hook {
            vec![format!(
                "touch {}",
                shell_words::quote(create_effect.to_str().unwrap())
            )]
        } else {
            Vec::new()
        };
        h.append_config(&format!(
            "[sandbox]\ncontainer_runtime = \"docker\"\nenabled_by_default = {default_sandbox}\n\
             [hooks]\non_create = {on_create:?}\non_launch = [{:?}]\n",
            format!(
                "touch {}",
                shell_words::quote(launch_effect.to_str().unwrap())
            ),
        ));
        h.run_cli_ok(&["serve", "--core-only"]);
        std::fs::write(&engine_down, "").unwrap();
        let project = h.project_path();
        let mut args = vec![
            "--no-autostart",
            "add",
            project.to_str().unwrap(),
            "-t",
            "deferred-sandbox",
        ];
        if !default_sandbox {
            args.push("--sandbox");
        }
        if no_sandbox {
            args.push("--no-sandbox");
        }
        if create_hook {
            h.run_cli_err(&args);
            if h.sessions_path().exists() {
                assert_eq!(h.read_sessions(), json!([]));
            }
        } else if no_sandbox {
            h.run_cli_ok(&args);
            let rows = h.read_sessions();
            let row = crate::harness::session_by_title(&rows, "deferred-sandbox");
            assert!(row["sandbox_info"].is_null(), "{row}");

            let path = project.to_str().unwrap();
            h.run_cli_ok(&["add", path, "-t", "boxed"]);
            let before = h.read_sessions();
            let error = h.run_cli_err(&[
                "add",
                path,
                "-t",
                "child",
                "--no-sandbox",
                "--parent",
                "boxed",
            ]);
            assert!(error.contains("'boxed' is sandboxed"), "{error}");
            assert_eq!(h.read_sessions(), before);
        } else {
            h.run_cli_ok(&args);
            let rows = h.read_sessions();
            let row = crate::harness::session_by_title(&rows, "deferred-sandbox");
            assert_eq!(row["status"], "stopped");
            assert_eq!(row["sandbox_info"]["enabled"], true);
            assert!(row["sandbox_info"]["container_id"].is_null());
            h.run_cli_err(&[
                "--no-autostart",
                "session",
                "start",
                row["id"].as_str().unwrap(),
            ]);
            let after = h.read_sessions();
            let retained = crate::harness::session_by_title(&after, "deferred-sandbox");
            assert_eq!(retained["id"], row["id"]);
            assert_eq!(retained["sandbox_info"]["enabled"], true);
        }
        assert!(!create_effect.exists());
        assert!(!launch_effect.exists());
        assert!(!container_effect.exists());
    }
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_fork_from_inherits_source_session_sandbox_in_both_directions() {
    let parent_id = "11111111-2222-3333-4444-555555555555";
    for (default_sandbox, parent_flag, fork_title, expected_image) in [
        (true, "--no-sandbox", "host-fork", None),
        (
            false,
            "--sandbox",
            "sandboxed-fork",
            Some("custom-fork-img:1"),
        ),
    ] {
        let mut h = TuiTestHarness::new_in_tmp("cli_fork_sandbox_inherit");
        h.use_claude_agent();
        h.stop_daemon_on_drop();
        std::fs::create_dir_all(h.home_path().join(".claude")).unwrap();
        let bin = h.install_path_command("docker");
        write_executable(
            &bin.join("docker"),
            "#!/bin/sh\ncase \"$1\" in\n--version|version|info) exit 0;;\nesac\nexit 1\n",
        );
        h.append_config(&format!(
            "[sandbox]\ncontainer_runtime = \"docker\"\nenabled_by_default = {default_sandbox}\ndefault_image = \"ubuntu:latest\"\n"
        ));
        h.run_cli_ok(&["serve", "--core-only"]);
        let project = h.project_path();
        let path = project.to_str().unwrap();
        let mut parent_args = vec![
            "--no-autostart",
            "add",
            path,
            "--tool",
            "claude",
            "-t",
            "parent",
        ];
        parent_args.push(parent_flag);
        if let Some(image) = expected_image {
            parent_args.extend([
                "--sandbox-image",
                image,
                "--hook-env",
                "HOOK_VAR=from_parent",
            ]);
        }
        h.run_cli_ok(&parent_args);
        h.run_cli_ok(&["serve", "--stop"]);
        let mut sessions = h.read_sessions();
        let parent = sessions
            .as_array_mut()
            .expect("sessions array")
            .iter_mut()
            .find(|s| s["title"].as_str() == Some("parent"))
            .expect("parent session present");
        if expected_image.is_some() {
            parent["sandbox_info"]["extra_env"] = serde_json::json!(["EXTRA_VAR=from_parent"]);
        }
        parent["agent_session_id"] = serde_json::json!(parent_id);
        parent["agent_session_binding"] = serde_json::json!({
            "session_id": parent_id,
            "execution": null,
            "provenance": "unknown",
        });
        std::fs::write(
            h.sessions_path(),
            serde_json::to_string_pretty(&sessions).unwrap(),
        )
        .unwrap();
        h.run_cli_ok(&["serve", "--core-only"]);

        let refused = h.run_cli_err(&[
            "add",
            path,
            "-t",
            "refused-fork",
            "--no-sandbox",
            "--fork-from",
            "parent",
        ]);
        assert!(
            refused
                .contains("--fork-from cannot use scratch, worktrees, sandbox or --cmd-override"),
            "{refused}"
        );

        let out = h.run_cli_ok(&[
            "--no-autostart",
            "add",
            path,
            "-t",
            fork_title,
            "--fork-from",
            "parent",
        ]);
        let rows = h.read_sessions();
        let fork = crate::harness::session_by_title(&rows, fork_title);
        if let Some(image) = expected_image {
            assert_eq!(fork["sandbox_info"]["enabled"], true, "{fork}");
            assert_eq!(fork["sandbox_info"]["image"], image, "{fork}");
            assert_eq!(
                fork["sandbox_info"]["extra_env"],
                serde_json::json!(["EXTRA_VAR=from_parent"]),
                "{fork}"
            );
            assert_eq!(
                fork["sandbox_info"]["before_start_hook_env"],
                serde_json::json!(["HOOK_VAR=from_parent"]),
                "{fork}"
            );
        } else {
            assert!(!out.contains("Sandbox: enabled"), "{out}");
            assert!(fork["sandbox_info"].is_null(), "{fork}");
        }
    }
}

#[tokio::test]
#[parallel]
async fn cli_add_no_sandbox_refuses_a_daemon_without_support_before_creating() {
    use axum::{extract::Request, response::IntoResponse, routing::get, Json, Router};
    use std::sync::{Arc, Mutex};

    let posts = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = posts.clone();
    let app = Router::new()
        .route(
            "/api/runtime",
            get(|| async { stub_runtime_info("cli_creation") }),
        )
        .fallback(move |request: Request| {
            let recorded = recorded.clone();
            async move {
                if request.method() == axum::http::Method::GET
                    && request.uri().path() == "/api/sessions"
                {
                    return Json(json!({"sessions": []})).into_response();
                }
                if request.method() == axum::http::Method::POST {
                    recorded
                        .lock()
                        .unwrap()
                        .push(request.uri().path().to_string());
                }
                (axum::http::StatusCode::BAD_REQUEST, "fixture refusal").into_response()
            }
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for no_sandbox in [false, true] {
        posts.lock().unwrap().clear();
        let url = url.clone();
        let error = tokio::task::spawn_blocking(move || {
            let h = TuiTestHarness::new_in_tmp("cli_add_no_sandbox_old_daemon");
            let project = h.project_path();
            let mut args = vec![
                "--daemon-url",
                &url,
                "-p",
                "default",
                "add",
                project.to_str().unwrap(),
            ];
            if no_sandbox {
                args.push("--no-sandbox");
            }
            h.run_cli_err(&args)
        })
        .await
        .unwrap();
        let refusal = "Daemon does not support --no-sandbox; upgrade the Daemon";
        let requests = posts.lock().unwrap().clone();
        if no_sandbox {
            assert!(error.contains(refusal), "{error:?}");
            assert!(requests.is_empty(), "{requests:?}");
        } else {
            assert!(!error.contains(refusal), "{error:?}");
            assert_eq!(requests, ["/api/sessions/creation-trust"], "{error:?}");
        }
    }
    server.abort();
}

#[cfg(unix)]
#[test]
#[parallel]
fn cli_group_move_refuses_to_write_without_a_daemon() {
    let h = TuiTestHarness::new_in_tmp("cli_group_move_offline");
    let row =
        agent_of_empires::session::Instance::new("offline", h.project_path().to_str().unwrap());
    std::fs::write(h.sessions_path(), serde_json::to_vec(&[row]).unwrap()).unwrap();
    h.run_cli_ok(&["migrate"]);
    let sessions = h.sessions_path();
    let groups = sessions.with_file_name("groups.json");
    let before = (
        std::fs::read(&sessions).unwrap(),
        std::fs::read(&groups).ok(),
    );

    let error = h.run_cli_err(&["--no-autostart", "group", "move", "offline", "team/new"]);
    assert!(error.contains("no local daemon is running"), "{error}");
    assert_eq!(
        (std::fs::read(sessions).unwrap(), std::fs::read(groups).ok()),
        before
    );
    assert!(!app_dir_in(h.home_path()).join("serve.pid").exists());
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn cli_group_move_keeps_empty_groups_in_the_selected_profile() {
    use agent_of_empires::daemon::{local_unix_client, RUNTIME_EPOCH_HEADER};
    use agent_of_empires::session::Instance;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cli_group_move_online");
    h.stop_daemon_on_drop();
    let app = app_dir_in(h.home_path());
    let mut main = Instance::new("shared title", h.project_path().to_str().unwrap());
    main.group_path = "default-only".into();
    let mut target = Instance::new("shared title", h.project_path().to_str().unwrap());
    target.id = "ab100000-0000-4000-8000-000000000000".into();
    let mut peer = Instance::new("other session", h.project_path().to_str().unwrap());
    peer.id = "ab200000-0000-4000-8000-000000000000".into();
    let id = target.id.clone();
    std::fs::write(h.sessions_path(), serde_json::to_vec(&[main]).unwrap()).unwrap();
    let work = app.join("profiles/work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(
        work.join("sessions.json"),
        serde_json::to_vec(&[target, peer]).unwrap(),
    )
    .unwrap();
    h.append_config("default_profile = \"work\"");
    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);

    let socket = app.join("daemon/api.sock");
    let daemon = local_unix_client(&socket).unwrap();
    let epoch = daemon.runtime_info().await.unwrap().epoch;
    let http = reqwest::Client::builder()
        .unix_socket(socket.as_path())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("http://localhost/api/sessions/{id}/group");
    let invalid = http
        .patch(&url)
        .json(&json!({"group": 42}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let diagnostic = invalid.text().await.unwrap();
    assert!(diagnostic.contains("group: invalid type"), "{diagnostic}");

    let stored_group = || {
        let rows: Value =
            serde_json::from_slice(&std::fs::read(work.join("sessions.json")).unwrap()).unwrap();
        crate::harness::session_by_title(&rows, "shared title")["group_path"].clone()
    };
    let groups_before = std::fs::read(work.join("groups.json")).ok();

    for (group, count) in [("web/temporary", Some(1)), ("", None)] {
        let response = http
            .patch(&url)
            .json(&json!({"group": group, "destination": 42}))
            .send()
            .await
            .unwrap();
        let body: Value = response.error_for_status().unwrap().json().await.unwrap();
        assert_eq!(body["group_path"], group);
        assert!(body.get("outcome").is_none());
        assert_eq!(stored_group(), group);
        assert_eq!(std::fs::read(work.join("groups.json")).ok(), groups_before);
        let groups = json_out(&h, &["--profile", "work", "group", "list", "--json"]);
        let temporary = groups
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == "web/temporary");
        assert_eq!(
            temporary.map(|row| row["session_count"].as_u64().unwrap()),
            count
        );
    }

    let before = std::fs::read(work.join("sessions.json")).unwrap();
    let move_body =
        json!({"destination": {"profile": "work", "path": "refused"}, "identifier": &id});
    for path in [
        agent_of_empires::session::TRASH_SECTION_PATH,
        agent_of_empires::session::ARCHIVED_SECTION_PATH,
        agent_of_empires::session::SCRATCH_GROUP_PATH,
    ] {
        let response = http
            .patch(&url)
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&json!({"destination": {"profile": "work", "path": path}, "identifier": &id}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
    let destination = r#"{"profile":"work","path":"refused"}"#;
    for body in [
        format!(
            r#"{{"identifier":"{id}","destination":{destination},"destination":{destination}}}"#
        ),
        format!(r#"{{"identifier":"{id}","identifier":"{id}","destination":{destination}}}"#),
        format!(
            r#"{{"identifier":"{id}","destination":{{"profile":"work","path":"refused","path":"other"}}}}"#
        ),
        format!(r#"{{"group":42,"identifier":"{id}","destination":{destination}}}"#),
    ] {
        let response = http
            .patch(&url)
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
    }
    for request_epoch in [None, Some("stale-epoch")] {
        let mut request = http.patch(&url).json(&move_body);
        if let Some(epoch) = request_epoch {
            request = request.header(RUNTIME_EPOCH_HEADER, epoch);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(
            response.headers()["aoe-error-code"],
            "runtime_epoch_mismatch"
        );
    }
    for (profile, identifier) in [
        ("default", id.as_str()),
        ("work", "ab"),
        ("work", "other session"),
    ] {
        let response = http
            .patch(&url)
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&json!({"destination": {"profile": profile, "path": "refused"}, "identifier": identifier}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(response.headers()["aoe-error-code"], "stale_target");
    }
    let error = h.run_cli_err(&["--profile", "work", "group", "move", "ab", "refused"]);
    assert!(error.contains("Ambiguous session identifier"), "{error}");
    assert_eq!(std::fs::read(work.join("sessions.json")).unwrap(), before);
    assert_eq!(std::fs::read(work.join("groups.json")).ok(), groups_before);

    let moved = h.run_cli_ok(&[
        "--profile",
        "work",
        "group",
        "move",
        " shared title ",
        " team/nested ",
    ]);
    assert_eq!(moved.trim(), "✓ Moved session to group: team/nested");
    let work_groups = || json_out(&h, &["--profile", "work", "group", "list", "--json"]);
    assert!(work_groups()
        .as_array()
        .unwrap()
        .iter()
        .any(|row| { row["path"] == "team/nested" && row["session_count"] == 1 }));

    let cleared = h.run_cli_ok(&["group", "move", &id, ""]);
    assert_eq!(cleared.trim(), "✓ Moved session from 'team/nested' to ''");
    assert_eq!(stored_group(), "");
    let groups = work_groups();
    for path in ["team", "team/nested"] {
        assert!(
            groups
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["path"] == path && row["session_count"] == 0 }),
            "{path} absent or occupied: {groups}"
        );
    }
    let default_groups = json_out(&h, &["--profile", "default", "group", "list", "--json"]);
    assert!(default_groups
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["path"] != "team"));
    assert_eq!(
        crate::harness::session_by_title(&h.read_sessions(), "shared title")["group_path"],
        "default-only"
    );
}
