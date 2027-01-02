//! The TUI's System Health reads usage owned by the Daemon process, not its own
//! process-local cache.

use std::fs;
use std::time::Duration;

use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

fn open_system_health(h: &TuiTestHarness) {
    h.wait_for(" aoe ");
    h.send_keys("C-k");
    h.wait_for("Commands");
    h.type_text("system health");
    h.wait_for("Open System Health");
    h.send_keys("Enter");
    // The palette lists both system-health actions; whichever ran, either the
    // preview opened or the strip appeared and a click on it opens the preview.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let screen = h.capture_screen();
        if screen.contains("System Health") {
            return;
        }
        if let Some(row) = screen
            .lines()
            .position(|line| line.contains("CPU ") && line.contains("Mem "))
        {
            h.send_mouse_click(0, 5, row as u16 + 1);
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("System Health did not open\n{screen}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    h.wait_for("System Health");
}

#[test]
#[parallel]
fn tui_shows_daemon_recorded_cost_from_a_separate_process() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("tui_daemon_usage_cost");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("fake-agent");
    fs::write(bin.join("fake-agent"), "#!/bin/sh\nsleep 600\n").expect("write fake agent");
    let project = h.project_path();
    let id = h.add_session(&[
        project.to_str().expect("utf8 project path"),
        "-t",
        "costly-agent",
        "-c",
        "fake-agent",
    ]);
    h.start_daemon();
    h.run_cli_ok(&["session", "start", &id]);

    // Record usage in the Daemon's own event store from this test process.
    let db = app_dir_in(h.home_path()).join("acp_events.db");
    let conn = rusqlite::Connection::open(&db).expect("open acp_events.db");
    let now = agent_of_empires::time::Timestamp::now().as_millis();
    conn.execute(
        "INSERT INTO acp_usage_turns
            (session_id, turn_id, turn_key, recorded_at_ms, cost_amount, cost_currency, source,
             input_tokens, output_tokens)
         VALUES (?1, 'turn-cost-1', 'turn-cost-1', ?2, 1.25, 'USD', 'acme.omp', 120, 30)",
        rusqlite::params![id, now],
    )
    .expect("record usage row");
    drop(conn);

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("costly-agent");
    open_system_health(&h);
    h.wait_for("costly-agent");
    h.wait_for_timeout("$1.25", Duration::from_secs(15));
}
