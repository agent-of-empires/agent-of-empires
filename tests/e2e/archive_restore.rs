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
    let _ = Command::new("tmux")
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
fn trash_retained_transcript_is_read_only() {
    use crate::harness::{app_dir_in, wait_until};
    use agent_of_empires::{
        acp::{
            event_store::EventStore,
            state::{Event, ToolCall},
        },
        session::{Instance, Status},
    };
    require_tmux!();
    let mut h = TuiTestHarness::new("trash_retained");
    h.stop_daemon_on_drop();
    h.append_config("[session]\nshow_diagnostics_pane = true");
    let project = h.project_path();
    let mut retained = Instance::new("TrashRetained", project.to_str().unwrap());
    retained.tool = "fake-agent".to_string();
    retained.trashed_at = Some(agent_of_empires::time::Timestamp::now());
    retained.status = Status::Stopped;
    retained.mark_unread();
    let id = retained.id.clone();
    let mut empty = Instance::new("TrashEmpty", project.to_str().unwrap());
    empty.tool = "fake-agent".to_string();
    empty.trashed_at = Some(agent_of_empires::time::Timestamp::now());
    empty.archived_at = empty.trashed_at;
    empty.status = Status::Stopped;
    let empty_id = empty.id.clone();
    std::fs::write(
        h.sessions_path(),
        serde_json::to_vec(&[retained, empty]).unwrap(),
    )
    .unwrap();
    let app_dir = app_dir_in(h.home_path());
    let database = app_dir.join("acp_events.db");
    drop(EventStore::open(&database, 0, Default::default()).unwrap());
    let schema = agent_of_empires::events::Schema::new("acp").unwrap();
    // Descriptive legacy data only: no private Native metadata, receipt or completion is minted.
    let seed_history = |connection: &rusqlite::Connection, id: &str, seq: u64, event: &Event| {
        agent_of_empires::events::insert_event(
            connection,
            &schema,
            id,
            seq,
            &serde_json::to_string(event).unwrap(),
            agent_of_empires::time::Timestamp::now().as_millis(),
        )
    };
    let store = agent_of_empires::events::open(&database, &schema).unwrap();
    seed_history(
        &store,
        &id,
        1,
        &Event::AvailableCommandsUpdated {
            commands: Vec::new(),
        },
    )
    .unwrap();
    seed_history(
        &store,
        &id,
        8,
        &Event::ToolCallStarted {
            tool_call: ToolCall {
                id: "unfinished-tool".into(),
                name: "RetainedPendingTool".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                prompt: None,
                started_at: agent_of_empires::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                tool_presentation: None,
                diffs: Vec::new(),
            },
        },
    )
    .unwrap();
    for seq in 10..=1014 {
        let event = if seq == 1008 {
            Event::ToolCallContent {
                tool_call_id: "retained-tool".into(),
                content: (0..40)
                    .map(|i| format!("success-output-{i:02}\n"))
                    .collect::<String>()
                    + "SUCCESS-OUTPUT-END",
            }
        } else {
            Event::AgentMessageChunk {
                text: format!("retained-{seq:04}\n\n"),
                message_id: None,
            }
        };
        seed_history(&store, &id, seq, &event).unwrap();
    }
    seed_history(
        &store,
        &id,
        1015,
        &Event::ToolCallCompleted {
            tool_call_id: "retained-tool".into(),
            is_error: false,
            content: String::new(),
            output: Vec::new(),
            completed_at: agent_of_empires::time::Timestamp::now(),
            async_subagent: false,
            output_redacted: false,
        },
    )
    .unwrap();
    seed_history(
        &store,
        &id,
        1016,
        &Event::ToolCallContent {
            tool_call_id: "failed-tool".into(),
            content: (0..40)
                .map(|i| format!("error-output-{i:02}\n"))
                .collect::<String>()
                + "ERROR-OUTPUT-END",
        },
    )
    .unwrap();
    seed_history(
        &store,
        &id,
        1017,
        &Event::ToolCallCompleted {
            tool_call_id: "failed-tool".into(),
            is_error: true,
            content: String::new(),
            output: Vec::new(),
            completed_at: agent_of_empires::time::Timestamp::now(),
            async_subagent: false,
            output_redacted: false,
        },
    )
    .unwrap();
    for (seq, content) in [
        (1018, "superseded unfinished output".to_string()),
        (1019, "a".repeat(62) + "♥️x\nUNFINISHED-OUTPUT-END"),
    ] {
        seed_history(
            &store,
            &id,
            seq,
            &Event::ToolCallContent {
                tool_call_id: "unfinished-tool".into(),
                content,
            },
        )
        .unwrap();
    }
    seed_history(
        &store,
        &id,
        1020,
        &Event::ToolCallContent {
            tool_call_id: "media-tool".into(),
            content: "MEDIA-RETAINED-TEXT".into(),
        },
    )
    .unwrap();
    seed_history(
        &store,
        &id,
        1021,
        &Event::ToolCallCompleted {
            tool_call_id: "media-tool".into(),
            is_error: false,
            content: String::new(),
            output: vec![agent_of_empires::acp::state::ToolOutputBlock::Image {
                mime_type: "image/png".into(),
                data: None,
                uri: None,
            }],
            completed_at: agent_of_empires::time::Timestamp::now(),
            async_subagent: false,
            output_redacted: false,
        },
    )
    .unwrap();
    for seq in [1, 3] {
        seed_history(
            &store,
            &empty_id,
            seq,
            &Event::AvailableCommandsUpdated {
                commands: Vec::new(),
            },
        )
        .unwrap();
    }
    drop(store);
    let launch_marker = h.home_path().join("agent-launched");
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        format!(
            "#!/bin/sh\nprintf started >> {}\n",
            shell_words::quote(launch_marker.to_str().unwrap())
        ),
    )
    .unwrap();
    let clipboard = h.home_path().join("copied");
    for command in ["wl-copy", "xclip", "xsel", "pbcopy"] {
        let bin = h.install_path_command(command);
        std::fs::write(
            bin.join(command),
            format!(
                "#!/bin/sh\ncat > {}\n",
                shell_words::quote(clipboard.to_str().unwrap())
            ),
        )
        .unwrap();
    }
    h.start_daemon();
    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("Trash (");
    h.send_keys("End");
    h.send_keys("Right");
    h.wait_for("TrashRetained");
    let screen = h.capture_screen();
    let row = screen
        .lines()
        .position(|line| line.contains("TrashRetained"))
        .unwrap() as u16
        + 1;
    h.send_mouse_click(0, 7, row);
    // Identity changes replay this fixture; viewport-only waits stay short.
    let replay_timeout = Duration::from_secs(60);
    h.wait_for_timeout("UNFINISHED-OUTPUT-END", replay_timeout);
    h.send_keys("S-PageUp");
    h.wait_for_absent("UNFINISHED-OUTPUT-END", Duration::from_secs(5));
    h.assert_screen_contains("Trash · read-only");
    h.send_keys("S-PageDown");
    h.wait_for("UNFINISHED-OUTPUT-END");
    let screen = h.capture_screen();
    let (y, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("Earlier"))
        .unwrap();
    let x =
        unicode_width::UnicodeWidthStr::width(&line[..line.find("Earlier").unwrap()]) as u16 + 1;
    h.send_mouse_click(0, x, y as u16 + 1);
    h.wait_for_absent("UNFINISHED-OUTPUT-END", Duration::from_secs(5));
    h.assert_screen_contains("Trash · read-only");
    h.send_keys("S-PageDown");
    h.wait_for("UNFINISHED-OUTPUT-END");
    h.send_keys("Enter");
    h.wait_for("Esc: sessions");
    let screen = h.capture_screen();
    let row = screen
        .lines()
        .position(|line| line.contains("CPU ") && line.contains("Mem "))
        .unwrap() as u16
        + 1;
    h.send_mouse_click(0, 5, row);
    h.wait_for("System Health");
    h.send_keys("Enter");
    h.wait_for("UNFINISHED-OUTPUT-END");
    h.wait_for("ERROR-OUTPUT-END");
    h.assert_screen_contains("history is incomplete");
    h.assert_screen_contains("Trash · read-only");
    h.wait_for("UNFINISHED-OUTPUT-END");
    h.wait_for("♥️x");
    h.assert_screen_contains("completion unavailable");
    h.assert_screen_not_contains("superseded unfinished output");
    for marker in ["♥️x", "MEDIA-RETAINED-TEXT"] {
        h.wait_for(marker);
        let screen = h.capture_screen();
        let (y, line) = screen
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(marker))
            .unwrap();
        let x =
            unicode_width::UnicodeWidthStr::width(&line[..line.find(marker).unwrap()]) as u16 + 1;
        let width = unicode_width::UnicodeWidthStr::width(marker) as u16;
        h.send_mouse_drag((x, y as u16 + 1), (x + width, y as u16 + 1));
        wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
            let copied = std::fs::read_to_string(&clipboard).unwrap_or_default();
            (copied == marker)
                .then_some(())
                .ok_or_else(|| format!("expected {marker:?} in clipboard, got {copied:?}"))
        });
    }
    record_trash_management(&h, "trash-unfinished");
    let before = h.read_sessions();
    let events = agent_of_empires::events::open(&database, &schema).unwrap();
    seed_history(
        &events,
        &id,
        1022,
        &Event::AgentMessageChunk {
            text: "LATE-RETAINED-OUTPUT\n\n".into(),
            message_id: Some("late".into()),
        },
    )
    .unwrap();
    drop(events);
    h.wait_for_timeout("LATE-RETAINED-OUTPUT", replay_timeout);
    h.assert_screen_contains("Esc: sessions");
    let screen = h.capture_screen();
    let (y, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("LATE-RETAINED-OUTPUT"))
        .unwrap();
    let x =
        unicode_width::UnicodeWidthStr::width(&line[..line.find("LATE-RETAINED-OUTPUT").unwrap()])
            as u16
            + 1;
    h.send_mouse_drag((x, y as u16 + 1), (x + 19, y as u16 + 1));
    wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
        let copied = std::fs::read_to_string(&clipboard).unwrap_or_default();
        (copied == "LATE-RETAINED-OUTPUT")
            .then_some(())
            .ok_or_else(|| format!("expected fresh retained output, got {copied:?}"))
    });
    record_trash_management(&h, "trash-late-output");
    let events = agent_of_empires::events::open(&database, &schema).unwrap();
    seed_history(
        &events,
        &id,
        1024,
        &Event::ConversationSummary {
            text: "CONCURRENT-TEARDOWN-SUMMARY".into(),
            summarized_until_seq: 1022,
        },
    )
    .unwrap();
    h.wait_for_timeout("CONCURRENT-TEARDOWN-SUMMARY", replay_timeout);
    h.assert_screen_not_contains("◼");
    seed_history(
        &events,
        &id,
        1023,
        &Event::Stopped {
            reason: "user_stopped".into(),
            initiator: None,
        },
    )
    .unwrap();
    drop(events);
    h.wait_for_absent("completion unavailable", replay_timeout);
    h.assert_screen_contains("CONCURRENT-TEARDOWN-SUMMARY");
    h.assert_screen_contains("Esc: sessions");
    h.send_keys("Home");
    h.wait_for("◼");
    let marker = "UNFINISHED-OUTPUT-END";
    let screen = h.capture_screen();
    let (y, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(marker))
        .unwrap();
    let x = unicode_width::UnicodeWidthStr::width(&line[..line.find(marker).unwrap()]) as u16 + 1;
    h.send_mouse_drag(
        (x, y as u16 + 1),
        (x + marker.len() as u16 - 1, y as u16 + 1),
    );
    wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
        let copied = std::fs::read_to_string(&clipboard).unwrap_or_default();
        (copied == marker)
            .then_some(())
            .ok_or_else(|| format!("expected stopped retained output, got {copied:?}"))
    });
    record_trash_management(&h, "trash-late-stop");
    h.send_keys("End");
    h.wait_for("CONCURRENT-TEARDOWN-SUMMARY");
    for _ in 0..10 {
        let previous = h.capture_screen();
        if previous.contains("SUCCESS-OUTPUT-END") {
            break;
        }
        h.send_keys("PageUp");
        wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
            (h.capture_screen() != previous)
                .then_some(())
                .ok_or_else(|| "waiting for retained scroll".to_string())
        });
    }
    h.wait_for("SUCCESS-OUTPUT-END");
    let screen = wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
        let screen = h.capture_screen();
        let middle = screen.lines().count() / 2;
        let row = screen
            .lines()
            .position(|line| line.contains("SUCCESS-OUTPUT-END"))
            .ok_or_else(|| "waiting for retained tool tail".to_string())?;
        if row.abs_diff(middle) <= 1 {
            return Ok(screen);
        }
        h.send_keys(if row < middle { "Up" } else { "Down" });
        Err("moving retained tool tail away from autoscroll edges".to_string())
    });
    let (y, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("SUCCESS-OUTPUT-END"))
        .unwrap();
    let byte = line.find("SUCCESS-OUTPUT-END").unwrap();
    let x = unicode_width::UnicodeWidthStr::width(&line[..byte]) as u16 + 1;
    h.send_mouse_drag((x, y as u16 + 1), (x + 17, y as u16 + 1));
    wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
        let copied = std::fs::read_to_string(&clipboard).unwrap_or_default();
        (copied == "SUCCESS-OUTPUT-END")
            .then_some(())
            .ok_or_else(|| format!("expected full retained tool tail, got {copied:?}"))
    });
    h.send_keys("C-q");
    h.wait_for("Enter: read");
    h.send_keys("Enter");
    h.send_keys("q");
    h.send_keys("Home");
    h.wait_for("retained-0010");
    h.type_text("must_not_send");
    h.send_paste("must_not_send");
    h.send_keys("Enter");
    h.assert_screen_not_contains("Message the agent");
    h.assert_screen_not_contains("Live send failed");
    let top = h.capture_screen();
    let (y, line) = top
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("retained-0010"))
        .unwrap();
    let byte = line.find("retained-0010").unwrap();
    let x = unicode_width::UnicodeWidthStr::width(&line[..byte]) as u16 + 1;
    h.send_mouse_drag((x, y as u16 + 1), (x + 12, y as u16 + 1));
    wait_until(Duration::from_secs(5), Duration::from_millis(10), || {
        let copied = std::fs::read_to_string(&clipboard).unwrap_or_default();
        (copied == "retained-0010")
            .then_some(())
            .ok_or_else(|| format!("expected retained text in isolated clipboard, got {copied:?}"))
    });
    record_trash_management(&h, "trash-readonly");
    h.send_keys("PageDown");
    h.wait_for_absent("retained-0010", Duration::from_secs(5));
    h.send_keys("Escape");
    for key in ["Tab", "t", "m", "r"] {
        h.send_keys(key);
    }
    h.assert_screen_contains("Trash · read-only");
    h.assert_screen_not_contains("Reviving");
    h.assert_screen_not_contains("LIVE");
    let after = h.read_sessions();
    assert_eq!(
        before, after,
        "inspection must not mutate retained sessions"
    );
    assert!(!launch_marker.exists(), "inspection launched an agent");
    let workers = h.run_cli_ok(&["ps", "--acp", "--dead", "--json"]);
    let workers: serde_json::Value = serde_json::from_str(&workers).unwrap();
    assert_eq!(workers, serde_json::json!([]));
    let sessions = h
        .tmux()
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .unwrap();
    let sessions = String::from_utf8_lossy(&sessions.stdout);
    assert!(
        !sessions.lines().any(|name| name.starts_with("aoe_dev_")),
        "{sessions}"
    );
    let screen = h.capture_screen();
    let row = screen
        .lines()
        .position(|line| line.contains("TrashEmpty"))
        .unwrap() as u16
        + 1;
    h.send_mouse_click(0, 7, row);
    h.wait_for("No readable retained ACP content");
    h.assert_screen_contains("Trash · read-only");
    h.assert_screen_contains("history is incomplete");
    h.send_keys("d");
    h.wait_for("Yes");
    h.run_cli_ok(&["session", "restore", &empty_id]);
    h.wait_for("Session Changed");
    h.send_keys("y");
    let restored = h.read_sessions();
    let restored = restored
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == empty_id)
        .expect("peer-restored session must survive old confirmation");
    assert!(restored["trashed_at"].is_null());
    record_trash_management(&h, "trash-purge-cancelled");
    h.send_keys("Enter");
    h.wait_for_absent("No readable retained ACP content", Duration::from_secs(5));
    h.wait_for("Archived (");
    let screen = h.capture_screen();
    let row = screen
        .lines()
        .position(|line| line.contains("TrashRetained"))
        .unwrap() as u16
        + 1;
    h.send_mouse_click(0, 7, row);
    h.wait_for_timeout("CONCURRENT-TEARDOWN-SUMMARY", replay_timeout);
    h.run_cli_ok(&["rm", &id, "--purge"]);
    h.wait_for_absent("TrashRetained", Duration::from_secs(5));
    h.wait_for_absent("CONCURRENT-TEARDOWN-SUMMARY", Duration::from_secs(5));
    assert!(
        !launch_marker.exists(),
        "restore or purge restarted an agent"
    );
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
