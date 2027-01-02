use serial_test::parallel;
use std::process::Command;
use std::time::Duration;

use crate::harness::{recordings_dir, require_tmux, TuiTestHarness};

/// Read sessions.json from the harness's isolated home.
fn read_sessions_json(h: &TuiTestHarness) -> serde_json::Value {
    let sessions_path =
        crate::harness::app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    let content = std::fs::read_to_string(&sessions_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {}", sessions_path.display(), e));
    serde_json::from_str(&content).expect("invalid sessions JSON")
}

/// Best-effort cleanup so failures don't leak into the next `#[parallel]` test.
fn kill_tmux(sock: &std::path::Path, name: &str) {
    _ = Command::new("tmux")
        .arg("-S")
        .arg(sock)
        .args(["kill-session", "-t", name])
        .output();
}

fn mark_tool_owned(h: &TuiTestHarness, name: &str, session_id: &str, tool_name: &str) {
    let target = format!("={name}:");
    let owner = serde_json::to_string(&(session_id, tool_name)).unwrap();
    let mark = h
        .tmux()
        .args([
            "set-option",
            "-t",
            &target,
            "@aoe_tool_owner",
            &owner,
            ";",
            "set-option",
            "-t",
            &target,
            "@aoe_kind",
            "tool",
        ])
        .output()
        .expect("mark archive tool fixture ownership");
    assert!(
        mark.status.success(),
        "mark archive tool fixture failed: {}",
        String::from_utf8_lossy(&mark.stderr)
    );
}

fn tmux_has_session(sock: &std::path::Path, name: &str) -> bool {
    Command::new("tmux")
        .arg("-S")
        .arg(sock)
        .args(["has-session", "-t", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Locks #1868: archive kills all four tmux session kinds. Pre-creates real
/// sessions, runs the CLI, asserts each kind is gone.
#[test]
#[parallel]
fn test_cli_archive_kills_agent_and_terminal_tmux_sessions() {
    require_tmux!();

    let h = TuiTestHarness::new("cli_archive_full_teardown");
    let project = h.project_path();

    let add_output = h.run_cli(&["add", project.to_str().unwrap(), "-t", "ArchiveTeardown"]);
    assert!(
        add_output.status.success(),
        "aoe add failed: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let sessions = read_sessions_json(&h);
    let session_id = sessions[0]["id"]
        .as_str()
        .expect("session should have id")
        .to_string();
    let truncated_id = session_id[..8.min(session_id.len())].to_string();

    let agent_tmux_name = format!(
        "{}ArchiveTeardown_{}",
        agent_of_empires::tmux::SESSION_PREFIX,
        truncated_id
    );
    let terminal_tmux_name =
        agent_of_empires::tmux::TerminalSession::generate_name(&session_id, "ArchiveTeardown");
    let cterm_tmux_name = agent_of_empires::tmux::ContainerTerminalSession::generate_name(
        &session_id,
        "ArchiveTeardown",
    );
    let tool_tmux_name =
        agent_of_empires::tmux::ToolSession::new(&session_id, "ArchiveTeardown", "lazygit")
            .session_name()
            .to_string();

    // Pre-create the four tmux kinds so archive can find and kill them. Created
    // on the harness's tmux socket (`AOE_TMUX_SOCKET`), the same one the CLI
    // resolves (#2608), so archive's teardown sweeps them.
    let sock = h.home_path().join("tmux.sock");
    let names = [
        &agent_tmux_name,
        &terminal_tmux_name,
        &cterm_tmux_name,
        &tool_tmux_name,
    ];
    for name in names {
        let target = format!("={name}:");
        let create = Command::new("tmux")
            .arg("-S")
            .arg(&sock)
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep",
                "600",
                ";",
                "set-option",
                "-t",
                &target,
                "pane-base-index",
                "0",
            ])
            .output()
            .expect("tmux new-session");
        assert!(
            create.status.success(),
            "failed to create tmux session {}: {}",
            name,
            String::from_utf8_lossy(&create.stderr)
        );
    }

    mark_tool_owned(&h, &tool_tmux_name, &session_id, "lazygit");

    let archive_output = h.run_cli(&["session", "archive", &session_id]);
    assert!(
        archive_output.status.success(),
        "aoe session archive failed: {}",
        String::from_utf8_lossy(&archive_output.stderr)
    );

    let alive: Vec<(&&String, bool)> = names
        .iter()
        .map(|n| (n, tmux_has_session(&sock, n)))
        .collect();

    // Cleanup BEFORE asserting so a single failure cannot leak survivors
    // into the next serial test.
    for (name, is_alive) in &alive {
        if *is_alive {
            kill_tmux(&sock, name);
        }
    }

    for (name, is_alive) in &alive {
        assert!(
            !is_alive,
            "tmux session '{}' must be killed by archive (#1868)",
            name
        );
    }
}

#[test]
#[parallel]
fn trash_retry_ignores_permanent_delete_policy() {
    use agent_of_empires::session::{Instance, LifecycleOperation, Status};
    require_tmux!();
    let mut h = TuiTestHarness::new("trash_retry_policy");
    h.stop_daemon_on_drop();
    h.append_config("[session]\ndelete_to_trash = false");
    let mut row = Instance::new("PendingTrashPolicy", h.project_path().to_str().unwrap());
    row.status = Status::Stopped;
    let generation = row
        .try_acquire_lifecycle_reservation(
            LifecycleOperation::Trash,
            Instance::LIFECYCLE_RESERVATION_TTL,
            agent_of_empires::time::Timestamp::now()
                - Instance::LIFECYCLE_RESERVATION_TTL
                - agent_of_empires::time::Duration::seconds(1),
        )
        .unwrap();
    row.trash();
    let id = row.id.clone();
    let identity = row.trash_lifecycle_id.clone().unwrap();
    std::fs::write(h.sessions_path(), serde_json::to_vec(&[row]).unwrap()).unwrap();
    h.start_daemon();
    let refused = h.run_cli(&["rm", "--purge", &id]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("aoe rm"), "{message}");
    h.run_cli_ok(&["rm", &id]);
    let rows = h.read_sessions();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert!(row["trashed_at"].is_string());
    assert_eq!(row["trash_lifecycle_id"], identity);
    assert_eq!(row["lifecycle_generation"], generation + 1);
    assert!(row["lifecycle_reservation"].is_null());
    h.run_cli_ok(&["session", "restore", &id]);
    // Restore writes locally; wait for the daemon's selection snapshot.
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let rows: serde_json::Value =
            serde_json::from_str(&h.run_cli_ok(&["list", "--json"])).unwrap();
        if rows
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == id && row["trashed_at"].is_null())
        {
            Ok(())
        } else {
            Err("daemon has not adopted the restored row".into())
        }
    });
    h.run_cli_ok(&["rm", &id]);
    assert!(!h
        .read_sessions()
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == id));
}

fn pending_trash_row(
    h: &TuiTestHarness,
    title: &str,
    unverified: bool,
) -> (serde_json::Value, String, std::path::PathBuf) {
    use agent_of_empires::session::{Instance, LifecycleOperation, Status, WorktreeInfo};
    let checkout = h.home_path().join(title);
    std::fs::create_dir(&checkout).unwrap();
    let sentinel = checkout.join("kept.txt");
    std::fs::write(&sentinel, b"retained files").unwrap();
    let mut row = Instance::new(title, checkout.to_str().unwrap());
    row.status = Status::Stopped;
    if unverified {
        row.worktree_info = Some(WorktreeInfo {
            branch: "unverified".into(),
            main_repo_path: h.project_path().to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: agent_of_empires::time::Timestamp::now(),
            base_branch: None,
        });
    }
    row.try_acquire_lifecycle_reservation(
        LifecycleOperation::Trash,
        Instance::LIFECYCLE_RESERVATION_TTL,
        agent_of_empires::time::Timestamp::now()
            - Instance::LIFECYCLE_RESERVATION_TTL
            - agent_of_empires::time::Duration::seconds(1),
    )
    .unwrap();
    row.trash();
    let id = row.id.clone();
    let mut value = serde_json::to_value(row).unwrap();
    value["terminal_scopes"] = serde_json::json!([]);
    (value, id, sentinel)
}

fn trash_management_click(h: &mut TuiTestHarness, text: &str) {
    let (x, y) =
        crate::harness::wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
            let screen = h.capture_screen();
            screen
                .lines()
                .enumerate()
                .find_map(|(y, line)| {
                    line.find(text).map(|byte| {
                        (
                            unicode_width::UnicodeWidthStr::width(&line[..byte]) as u16 + 1,
                            y as u16 + 1,
                        )
                    })
                })
                .ok_or_else(|| format!("waiting for {text}\n{screen}"))
        });
    h.send_mouse_click(0, x, y);
}

fn trash_management_menu(h: &mut TuiTestHarness, title: &str) {
    let y = crate::harness::wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let screen = h.capture_screen();
        screen
            .lines()
            .position(|line| {
                line.find(title)
                    .is_some_and(|byte| unicode_width::UnicodeWidthStr::width(&line[..byte]) < 24)
            })
            .map(|y| y as u16 + 1)
            .ok_or_else(|| format!("waiting for Trash row {title}\n{screen}"))
    });
    h.send_mouse_click(0, 7, y);
    h.wait_for("Trash · read-only");
    h.send_mouse_click(2, 7, y);
    h.wait_for("Retry Trash");
}

fn record_trash_management(h: &TuiTestHarness, name: &str) {
    if std::env::var_os("RECORD_E2E").is_some() {
        let directory = recordings_dir();
        std::fs::write(
            directory.join(format!("{name}.ansi")),
            h.capture_screen_styled(),
        )
        .unwrap();
        std::fs::write(directory.join(format!("{name}.txt")), h.capture_screen()).unwrap();
    }
}

#[test]
#[parallel]
fn trash_management_retry_finishes_or_keeps_unverified_files() {
    require_tmux!();
    let mut h = TuiTestHarness::new("trash_management_retry");
    h.stop_daemon_on_drop();
    let (complete, complete_id, complete_file) = pending_trash_row(&h, "RetryComplete", false);
    let (failed, failed_id, failed_file) = pending_trash_row(&h, "RetryUnverified", true);
    let generation = complete["lifecycle_generation"].as_u64().unwrap();
    let failed_generation = failed["lifecycle_generation"].as_u64().unwrap();
    std::fs::write(
        h.sessions_path(),
        serde_json::to_vec(&[complete, failed]).unwrap(),
    )
    .unwrap();
    h.start_daemon();
    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("Trash (");
    h.send_keys("End");
    h.send_keys("Enter");
    trash_management_menu(&mut h, "RetryComplete");
    record_trash_management(&h, "trash-retry-menu");
    h.send_keys("Enter");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let rows = h.read_sessions();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == complete_id)
            .unwrap();
        (row["lifecycle_generation"] == generation + 1 && row["lifecycle_reservation"].is_null())
            .then_some(())
            .ok_or_else(|| format!("retry not completed: {row}"))
    });
    trash_management_menu(&mut h, "RetryUnverified");
    trash_management_click(&mut h, "Retry Trash");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let rows = h.read_sessions();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == failed_id)
            .unwrap();
        (row["lifecycle_generation"] == failed_generation + 1
            && row["lifecycle_reservation"]["op"] == "trash")
            .then_some(())
            .ok_or_else(|| format!("unverified retry not settled: {row}"))
    });
    h.wait_for("Runtime change");
    h.send_keys("Escape");
    h.wait_for_processed_mutations();
    trash_management_menu(&mut h, "RetryUnverified");
    h.send_keys("Enter");
    crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let rows = h.read_sessions();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == failed_id)
            .unwrap();
        (row["lifecycle_generation"] == failed_generation + 2
            && row["lifecycle_reservation"]["op"] == "trash")
            .then_some(())
            .ok_or_else(|| format!("second unverified retry not settled: {row}"))
    });
    h.wait_for("Runtime change");
    h.send_keys("Escape");
    h.wait_for_processed_mutations();
    let before_purge = h.read_sessions();
    let refused = h.run_cli(&["rm", "--purge", &failed_id]);
    assert!(
        !refused.status.success(),
        "unfinished Trash must not grant purge authority"
    );
    assert_eq!(h.read_sessions(), before_purge);
    record_trash_management(&h, "trash-retry-unverified");
    for path in [complete_file, failed_file] {
        assert_eq!(std::fs::read(path).unwrap(), b"retained files");
    }
}

#[test]
#[parallel]
fn trash_retry_menu_rejects_old_epoch_and_accepts_fresh_consent() {
    require_tmux!();
    for mouse in [false, true] {
        let mut h = TuiTestHarness::new("trash_retry_epoch");
        h.stop_daemon_on_drop();
        let (original, id, sentinel) = pending_trash_row(&h, "RetryEpoch", true);
        std::fs::write(
            h.sessions_path(),
            serde_json::to_vec(std::slice::from_ref(&original)).unwrap(),
        )
        .unwrap();
        let port = h.start_daemon();
        h.spawn_tui();
        h.wait_for_runtime_ready();
        h.wait_for("Trash (");
        h.send_keys("End");
        h.send_keys("Enter");
        trash_management_menu(&mut h, "RetryEpoch");
        let screen = h.capture_screen();
        let (y, line) = screen
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains("Retry Trash"))
            .unwrap();
        let x = unicode_width::UnicodeWidthStr::width(&line[..line.find("Retry Trash").unwrap()])
            as u16
            + 1;
        let y = y as u16 + 1;

        h.run_cli_ok(&["serve", "--stop"]);
        h.run_cli_ok(&[
            "serve",
            "--port",
            &port.to_string(),
            "--no-auth",
            "--behind-proxy",
            "--allowed-host",
            "127.0.0.1",
        ]);
        assert!(crate::harness::wait_for_port(port, Duration::from_secs(10)));
        h.wait_for("Reconnect");
        h.send_keys("r");
        h.wait_for_runtime_ready();
        if mouse {
            h.send_mouse_click(0, x, y);
        } else {
            h.send_keys("Enter");
        }
        h.wait_for("Session changed; reopen the context menu");
        record_trash_management(&h, "trash-retry-epoch-rejected");
        let rows = h.read_sessions();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        for key in ["trashed_at", "trash_lifecycle_id", "lifecycle_generation"] {
            assert_eq!(row[key], original[key], "stale menu changed {key}");
        }
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"retained files");

        trash_management_menu(&mut h, "RetryEpoch");
        h.send_keys("Enter");
        crate::harness::wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
            let rows = h.read_sessions();
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap();
            (row["lifecycle_generation"].as_u64()
                == original["lifecycle_generation"]
                    .as_u64()
                    .map(|generation| generation + 1))
            .then_some(())
            .ok_or_else(|| format!("fresh Retry not admitted: {row}"))
        });
        assert_eq!(std::fs::read(sentinel).unwrap(), b"retained files");
    }
}
