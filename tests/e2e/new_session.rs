use serial_test::parallel;
use std::time::{Duration, Instant};

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

#[test]
#[parallel]
fn active_profile_rename_requires_reselection() {
    require_tmux!();
    check_active_profile_reselection("rename");
}

#[test]
#[parallel]
fn active_profile_delete_requires_reselection() {
    require_tmux!();
    check_active_profile_reselection("delete");
}

fn check_active_profile_reselection(change: &str) {
    let mut h = TuiTestHarness::new_in_tmp(change);
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.run_cli_ok(&["profile", "create", "work"]);
    h.run_cli_ok(&["profile", "create", "chosen"]);
    h.spawn(&["-p", "work"]);
    h.wait_for_runtime_ready();
    h.wait_for("[work]");

    let project = h.project_path();
    let open_form = |title: &str| {
        h.send_keys("n");
        h.wait_for(" New Session ");
        enter_path(&h, project.to_str().unwrap());
        focus_title_row(&h);
        h.type_text(title);
        h.wait_for(&format!("Title: {title}"));
    };
    open_form("stale-draft");
    match change {
        "rename" => {
            h.run_cli_ok(&["profile", "rename", "work", "renamed"]);
        }
        "delete" => {
            let output = h.run_cli_with_stdin(&["profile", "delete", "work"], "y\n");
            assert!(output.status.success(), "{output:?}");
        }
        _ => unreachable!(),
    }

    // The notice is drawn only after the TUI applies the changed profile catalogue.
    h.wait_for("The active profile is no longer available.");
    h.send_keys("Enter");
    h.wait_for("Profile Unavailable");
    h.send_keys("Enter");
    h.assert_screen_contains("Title: stale-draft");
    h.send_keys("Escape");
    h.send_keys("n");
    h.wait_for(" Profiles ");
    h.assert_screen_not_contains(" New Session ");
    h.wait_for_processed_mutations();
    let sessions = || -> Vec<serde_json::Value> {
        serde_json::from_str(&h.run_cli_ok(&["list", "--all", "--json"])).unwrap()
    };
    assert!(sessions().is_empty(), "refused draft reached the Daemon");

    h.send_keys("Down");
    h.wait_for("> chosen");
    h.send_keys("Enter");
    h.wait_for("[chosen]");
    open_form("reselected-draft");
    h.send_keys("Enter");
    h.wait_for_absent(" New Session ", Duration::from_secs(10));
    h.wait_for_processed_mutations();
    let rows = sessions();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["title"], "reselected-draft");
    assert_eq!(rows[0]["profile"], "chosen");
}

/// From the focused Path row, replace the Path with `path`.
fn enter_path(h: &TuiTestHarness, path: &str) {
    h.send_keys("C-u");
    h.type_text(path);
}

/// From the Path row, focus Title, the row above More options: Shift+Tab from Path wraps to More
/// options, the last row while folded.
fn focus_title_row(h: &TuiTestHarness) {
    h.send_keys("BTab");
    h.send_keys("BTab");
}

/// Submit the new session dialog, handling the "Path does not exist. Create?"
/// prompt if it appears.
///
/// macOS CI tmux occasionally drops the first Enter when sent right after a
/// long literal-text burst, leaving the dialog stuck in the input state. We
/// detect that by polling for the dialog to close (or for the create-dir
/// prompt to appear) and re-send Enter if the dialog is still up after a grace
/// period. Resending Enter is idempotent: by the time the dialog has closed it
/// is already gone, so a late-arriving second Enter falls through to the home
/// view, where Enter is a no-op when no session row is selected (the Creating
/// stub is auto-selected only after the dialog closes).
fn submit_new_session_dialog(h: &TuiTestHarness) {
    h.send_keys("Enter");
    let start = std::time::Instant::now();
    let mut resent = false;
    loop {
        let screen = h.capture_screen();
        if screen.contains("Path does not exist") {
            h.send_keys("y");
            return;
        }
        // The dialog is gone: Enter was accepted.
        if !screen.contains(" New Session ") {
            return;
        }
        if !resent && start.elapsed() > Duration::from_millis(800) {
            // Dialog still in input state. Assume Enter was lost; resend.
            h.send_keys("Enter");
            resent = true;
        }
        if start.elapsed() > Duration::from_secs(5) {
            // Give up; downstream wait_for will produce the diagnostic.
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Write a global config with on_create hooks so the daemon runs them and a
/// Creating stub shows in the session list.
fn write_config_with_hooks(h: &TuiTestHarness, hook_cmd: &str) {
    let config_dir = crate::harness::app_dir_in(h.home_path());
    let config_content = format!(
        r#"[hooks]
on_create = ["{hook_cmd}"]

[updates]
update_check_mode = "off"

[session]
default_tool = "fake-agent"

[acp]
structured_view = "off"

[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
last_seen_version = "{version}"
has_acknowledged_agent_hooks = true

[systemd]
enabled = false
"#,
        hook_cmd = hook_cmd,
        version = env!("CARGO_PKG_VERSION"),
    );
    std::fs::write(config_dir.join("config.toml"), config_content)
        .expect("write config with hooks");
}

#[tokio::test]
#[parallel]
async fn test_quit_creation_waits_for_cancellation_admission_before_exit() {
    use agent_of_empires::daemon::{RuntimeConnection, RuntimeEvent};
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("quit_creation_ack");
    h.stop_daemon_on_drop();
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    let bin = h.install_path_command("fake-agent");
    let launched = h.home_path().join("agent-launched");
    std::fs::write(bin.join("fake-agent"), format!(
        "#!/bin/sh\ncase \"$1\" in --version|--help) echo '2.1.0'; exit 0;; esac\n: > '{}'\nexec sleep 120\n",
        launched.display(),
    )).unwrap();
    let release = h.home_path().join("quit-hook-release");
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }
    let _release_on_failure = Release(release.clone());
    write_config_with_hooks(
        &h,
        &format!(
            "echo quit-hook-entered; while [ ! -f '{}' ]; do sleep 0.01; done",
            release.display(),
        ),
    );
    let project = h.project_path();
    h.spawn_tui();
    h.wait_for_runtime_ready();
    let endpoint = agent_of_empires::daemon::local_unix_endpoint(
        app_dir_in(h.home_path()).join("daemon/api.sock"),
        None,
    );
    let mut connection = RuntimeConnection::connect(&endpoint, None).await.unwrap();
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);
    let id = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let RuntimeEvent::Progress(progress) = connection.next_event().await.unwrap() {
                if let Some(entry) = progress.iter().find(|entry| {
                    entry
                        .output
                        .iter()
                        .any(|line| line.contains("quit-hook-entered"))
                }) {
                    assert!(entry.request_key.is_some());
                    break entry.session_id.clone();
                }
            }
        }
    })
    .await
    .expect("hook output must establish creation progress");
    h.send_keys("q");
    h.wait_for_timeout("Session Creating", Duration::from_secs(5));
    h.send_keys("y");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let RuntimeEvent::Progress(progress) = connection.next_event().await.unwrap() {
                if progress
                    .iter()
                    .any(|entry| entry.session_id == id && entry.cancelled)
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("quit must admit cancellation while the hook is still held");
    h.wait_for_exit(Duration::from_secs(5));
    assert!(
        !launched.exists(),
        "quit cancellation must not launch an agent"
    );
    std::fs::write(&release, "").unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let RuntimeEvent::Snapshot(snapshot) = connection.next_event().await.unwrap() {
                if snapshot.contents.sessions.iter().all(|row| row.id != id) {
                    break;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|error| {
        let sessions = h.read_sessions();
        let row = sessions.as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["id"].as_str() == Some(id.as_str()))
        });
        let log = std::fs::read_to_string(app_dir_in(h.home_path()).join("debug.log"))
            .unwrap_or_else(|error| format!("<daemon log unreadable: {error}>"));
        panic!(
            "daemon must finish the cancelled creation rollback: {error:?}\n\
             persisted target row: {row:#?}\n\
             daemon log:\n{log}",
        );
    });
    assert!(!launched.exists());
}

/// A `claude` stub whose `--help` lists `--name` and which records any other argv, one
/// argument per line, so a title split by bad quoting fails here.
fn install_named_claude_stub(h: &mut TuiTestHarness) -> std::path::PathBuf {
    let bin = h.install_path_command("claude");
    let record = h.home_path().join("claude.argv");
    let record_str = record.to_string_lossy().to_string();
    assert!(
        !record_str.contains(['"', '$', '`', '\\']),
        "record path has shell metacharacters: {record_str}"
    );
    std::fs::write(
        bin.join("claude"),
        format!(
            "#!/bin/sh\n\
             case \"$1\" in --help) printf '  -n, --name <name>  Set a display name\\n'; exit 0;; esac\n\
             printf '%s\\n' \"$@\" > \"{record_str}\"\n\
             exit 0\n"
        ),
    )
    .expect("write claude stub");
    record
}

/// The launch argv the stub recorded, once it carries `--session-id`.
fn wait_for_launch_argv(record: &std::path::Path) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(content) = std::fs::read_to_string(record) {
            if content.lines().any(|arg| arg == "--session-id") {
                return content.lines().map(str::to_string).collect();
            }
        }
        assert!(
            Instant::now() < deadline,
            "no launch argv recorded at {}",
            record.display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// With `session.name_agent_session` on, a title typed in the dialog reaches the agent as one
/// `--name` argument through the real launch wrapper and login shell.
#[test]
#[parallel]
fn test_a_typed_title_names_the_agent_session() {
    require_tmux!();
    let mut h = TuiTestHarness::new("name_agent_session");
    let record = install_named_claude_stub(&mut h);
    h.append_config("[session]\ndefault_tool = \"claude\"\nname_agent_session = true");
    let project = h.project_path();
    h.spawn_tui();
    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    let title = "O'Brien's plan";
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    focus_title_row(&h);
    h.type_text(title);
    h.wait_for(&format!("Title: {title}"));
    submit_new_session_dialog(&h);

    let argv = wait_for_launch_argv(&record);
    let at = argv
        .iter()
        .position(|arg| arg == "--name")
        .unwrap_or_else(|| panic!("no --name in the launch argv: {argv:?}"));
    assert_eq!(
        argv.get(at + 1).map(String::as_str),
        Some(title),
        "{argv:?}"
    );
}

/// A failing on_create hook no longer costs the form: the TUI offers Retry, Create without
/// setup and Cancel, and Create without setup lands the session tagged `[no setup]`.
#[test]
#[parallel]
fn test_a_failing_on_create_hook_offers_create_without_setup() {
    require_tmux!();
    let mut h = TuiTestHarness::new("create_hook_failed");
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        "#!/bin/sh\ncase \"$1\" in --help) exit 0;; esac\nexec sleep 300\n",
    )
    .expect("write fake-agent stub");
    write_config_with_hooks(&h, "exit 3");
    let project = h.project_path();
    h.spawn_tui();
    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    let title = "setup-skipped";
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    focus_title_row(&h);
    h.type_text(title);
    h.wait_for(&format!("Title: {title}"));
    submit_new_session_dialog(&h);

    h.wait_for_timeout("Session setup failed", Duration::from_secs(20));
    h.assert_screen_contains("on_create hook failed");
    h.assert_screen_contains("[Create without setup (s)]");
    h.send_keys("s");
    h.wait_for_absent("Session setup failed", Duration::from_secs(5));
    h.wait_for_timeout("[no setup]", Duration::from_secs(20));
    h.assert_screen_contains(title);
}
