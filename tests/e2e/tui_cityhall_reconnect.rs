use std::{fs, time::Duration};

use agent_of_empires::daemon::local_unix_client;
use agent_of_empires::session::{Instance, View};
use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

#[tokio::test]
#[parallel]
async fn explicit_reconnect_renegotiates_cityhall_native_access() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cityhall_reconnect");
    h.remove_env("AOE_CITYHALL_MODE");
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.stop_daemon_on_drop();
    let (old_title, new_title) = ("Before CityHall", "Fresh CityHall row");
    let app = app_dir_in(h.home_path());
    let sessions = app.join("profiles/default/sessions.json");
    let mut row = Instance::new(old_title, h.project_path().to_str().unwrap());
    row.runtime = View::Structured;
    let write_row = |row: &Instance| {
        fs::write(&sessions, serde_json::to_vec(&[row]).unwrap()).unwrap();
    };
    write_row(&row);

    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);
    h.spawn_tui();
    h.wait_for(old_title);
    h.wait_for_runtime_ready();
    let before = tmux_inventory(&h);
    assert!(
        before.contains("pane ") && !before.contains("client "),
        "{before}"
    );
    let resume = h.terminal_resume_sequence();

    h.run_cli_ok(&["serve", "--stop"]);
    h.wait_for("[ r Reconnect ]");
    h.assert_screen_not_contains(old_title);
    row.title = new_title.into();
    write_row(&row);
    h.run_cli_ok(&["serve", "--core-only", "--daemon", "--cityhall"]);
    let info = local_unix_client(app.join("daemon/api.sock"))
        .unwrap()
        .runtime_info()
        .await
        .unwrap();
    assert!(info.local_owner && info.cityhall_mode && !info.read_only);
    h.assert_screen_contains("[ r Reconnect ]");
    h.assert_screen_not_contains(new_title);

    h.send_keys("r");
    h.wait_for_timeout(new_title, Duration::from_secs(30));
    h.assert_screen_not_contains(old_title);
    h.assert_screen_not_contains("Not responding");
    h.assert_screen_not_contains("Native unavailable");

    h.send_keys("T"); // Attach to the selected Session's paired terminal.
    h.wait_for("Attachment failed");
    h.assert_screen_contains("Native interaction is unavailable");
    assert_eq!(tmux_inventory(&h), before, "tmux inventory changed");
    assert_eq!(
        h.terminal_resume_sequence(),
        resume,
        "native handoff occurred"
    );
}

fn tmux_inventory(h: &TuiTestHarness) -> String {
    let args = [
        "list-clients",
        "-F",
        "client #{client_name}",
        ";",
        "list-panes",
        "-a",
        "-F",
        "pane #{pane_id} #{pane_pid}",
    ];
    let output = h.tmux().args(args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}
