use serial_test::parallel;
use std::time::{Duration, Instant};

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

#[test]
#[parallel]
fn test_ctrl_p_browse_dir_picker_renders_as_full_overlay() {
    // Regression: the dir picker's render call used to receive a
    // local `area` shadowed by the per-field layout chunks, so the
    // picker ended up clamped inside the Group row's 1-line strip
    // and was unusable. Verify the picker renders at a meaningful
    // size (more than a single line and wide enough for its filter
    // input + at least one directory entry).
    require_tmux!();

    let mut h = TuiTestHarness::new("ctrl_p_picker");
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.send_keys("Enter"); // dismiss welcome
    h.wait_for("No sessions yet");
    h.send_keys("n");
    h.wait_for(" New Session ");
    // Prompt has focus; Ctrl+P on Path opens the dir picker.
    h.send_keys("Tab");
    h.send_keys("C-p");
    h.wait_for("Browse:");
    let screen = h.capture_screen();
    assert!(
        screen.contains("Filter:"),
        "dir picker should render its Filter input\nscreen:\n{screen}"
    );
    assert!(
        screen.contains("../"),
        "dir picker should list at least the parent-dir entry\nscreen:\n{screen}"
    );
    // The picker has its own hint line; if it rendered crammed into
    // the underlying form's hint chunk this would be missing.
    assert!(
        screen.contains("Enter open/select"),
        "dir picker should render its full hint line\nscreen:\n{screen}"
    );
}

/// From the focused Prompt row, replace the Path with `path`.
fn enter_path(h: &TuiTestHarness, path: &str) {
    h.send_keys("Tab");
    h.send_keys("C-u");
    h.type_text(path);
}

/// From the Path row, unfold More options and focus Title, its first row. More options is the
/// last row while folded, so Shift+Tab from Prompt wraps to it.
fn focus_title_row(h: &TuiTestHarness) {
    h.send_keys("BTab");
    h.send_keys("BTab");
    h.send_keys("Space");
    h.wait_for("▾ More options");
    h.send_keys("Tab");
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

#[test]
#[parallel]
fn test_creating_stub_appears_during_hook_execution() {
    require_tmux!();

    let mut h = TuiTestHarness::new("creating_stub");
    // Use a slow hook so we can observe the Creating state.
    write_config_with_hooks(&h, "sleep 5");
    let project = h.project_path();
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    // Open new session dialog and fill in the path.
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);

    // The dialog should close and a Creating stub should appear in the list.
    // The preview pane shows "Creating..." with hook output.
    h.wait_for_timeout("Creating...", Duration::from_secs(10));
    h.assert_screen_contains("Hook Output");
}

#[test]
#[parallel]
fn test_creating_stub_cancelled_with_ctrl_c() {
    require_tmux!();

    let mut h = TuiTestHarness::new("creating_cancel");
    write_config_with_hooks(&h, "sleep 10");
    let project = h.project_path();
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    // Create a session with a slow hook.
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);

    h.wait_for_timeout("Creating...", Duration::from_secs(10));

    // Cancel with Ctrl+C.
    h.send_keys("C-c");

    // The Creating stub should be removed and we should be back to empty state.
    h.wait_for_absent("Creating...", Duration::from_secs(5));
    h.assert_screen_contains("No sessions yet");
}

#[test]
#[parallel]
fn test_creating_blocks_second_session_creation() {
    require_tmux!();

    let mut h = TuiTestHarness::new("creating_blocks_new");
    write_config_with_hooks(&h, "sleep 10");
    let project = h.project_path();
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    // Start creating a session.
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);

    h.wait_for_timeout("Creating...", Duration::from_secs(10));

    // Try to create another session while one is in progress.
    h.send_keys("n");

    // Should show an info dialog instead of the new session dialog.
    h.wait_for_timeout("Please Wait", Duration::from_secs(3));
    h.assert_screen_contains("already being created");

    // Clean up.
    h.send_keys("Enter");
    h.send_keys("C-c");
    h.wait_for_absent("Creating...", Duration::from_secs(5));
}

#[test]
#[parallel]
fn test_quit_during_creation_shows_confirm() {
    require_tmux!();

    let mut h = TuiTestHarness::new("quit_creating");
    write_config_with_hooks(&h, "sleep 10");
    let project = h.project_path();
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    // Start creating a session.
    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);

    h.wait_for_timeout("Creating...", Duration::from_secs(10));

    // Navigate away from the creating stub so Ctrl+C triggers quit path.
    // With only one session (the stub), pressing 'q' is more reliable.
    h.send_keys("q");

    // Should show a confirmation dialog instead of quitting.
    // Use a 5s timeout (the convention in this file) so a CI runner under
    // load has enough headroom for tmux capture-pane to see the dialog
    // after the `q` key triggers the state transition; the previous 3s
    // budget was a flake source on ubuntu-latest (empty screen captures
    // mid-render).
    h.wait_for_timeout("Session Creating", Duration::from_secs(5));
    h.assert_screen_contains("Quit anyway");

    // Decline to quit.
    h.send_keys("n");
    h.wait_for_absent("Session Creating", Duration::from_secs(5));
    // TUI is still running with the Creating stub.
    h.assert_screen_contains("Creating...");

    // Clean up by cancelling creation (stub is selected again).
    h.send_keys("C-c");
    h.wait_for_absent("Creating...", Duration::from_secs(5));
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

/// Write a global config that keeps existing-session activation at its
/// historical tmux default while opening newly-created sessions in live mode.
/// No hooks; the sync create path applies.
fn write_config_new_session_mode_live_send(h: &TuiTestHarness) {
    std::fs::write(
        app_dir_in(h.home_path()).join("state.toml"),
        format!(
            "has_seen_welcome = true\nhas_responded_to_telemetry = true\nlast_seen_version = \"{}\"\nhas_acknowledged_agent_hooks = true\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .expect("write state with harness flags and hook acknowledgment");
    h.append_config("[session]\nnew_session_mode = \"live_send\"");
}

/// New-session mode must remain independent from the setting that controls
/// Enter and double-click for existing sessions.
#[test]
#[parallel]
fn test_new_session_enters_live_mode_when_configured() {
    require_tmux!();

    let mut h = TuiTestHarness::new("attach_live_send");
    write_config_new_session_mode_live_send(&h);
    // The daemon starts the agent while creating, so the pane must outlive the
    // attach this test is about: a stub agent that exits immediately would make
    // the live-send preparation fail for a reason unrelated to the mode.
    let bin = h.install_path_command("fake-agent");
    std::fs::write(bin.join("fake-agent"), "#!/bin/sh\nexec sleep 120\n").unwrap();
    let project = h.project_path();
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.wait_for_runtime_ready();

    h.send_keys("n");
    h.wait_for(" New Session ");
    enter_path(&h, project.to_str().unwrap());
    submit_new_session_dialog(&h);

    // A tmux-attach dispatch would replace the whole screen, so the footer
    // banner plus the home chrome is the tell that live mode was used.
    h.wait_for_timeout("LIVE", Duration::from_secs(10));
    // Sanity: the home view's title chrome is still on screen, meaning
    // the dispatch didn't flip into the tmux attach view.
    h.assert_screen_contains(" aoe ");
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

/// `N` opens the form from the row under the cursor: a group row gives its group, a session
/// row its group and its agent too.
#[test]
#[parallel]
fn test_new_from_selection_starts_on_the_selected_sessions_agent() {
    require_tmux!();
    let mut h = TuiTestHarness::new("new_from_selection_agent");
    h.install_path_command("codex");
    let project = h.project_path();
    h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        "codex-source",
        "--tool",
        "codex",
        "-g",
        "work",
    ]);
    h.spawn_tui();
    h.wait_for("codex-source");

    let new_from_selection_shows = |row: &str, label: &str| {
        h.send_keys("N");
        h.wait_for(" New Session ");
        let screen = h.capture_screen();
        let tool_row = screen.lines().find_map(|line| {
            let rest = &line[line.find("Agent: [")? + "Agent: [".len()..];
            let (digit, rest) = rest.split_once("] ")?;
            digit.parse::<u8>().ok()?;
            Some(rest.to_lowercase())
        });
        // The row shows the agent display name, then dialog chrome.
        assert!(
            tool_row
                .as_deref()
                .is_some_and(|row| row.starts_with(label)),
            "N on the {row} row should show {label} on the numbered tool row\nscreen:\n{screen}"
        );
        assert!(
            screen.contains("group work"),
            "N on the {row} row should name the work group under More options\nscreen:\n{screen}"
        );
        h.send_keys("Escape");
        h.wait_for_absent(" New Session ", Duration::from_secs(5));
    };

    new_from_selection_shows("group", "fake agent");
    h.send_keys("j");
    new_from_selection_shows("session", "codex");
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
    // Live mode keeps the home view, and so the new row, on screen after the create.
    h.append_config("[session]\nnew_session_mode = \"live_send\"");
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
