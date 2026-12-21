//! A CLI command or the TUI that needs the daemon starts one, exactly once under a race,
//! and `--no-autostart` / `AOE_NO_AUTOSTART` opt out.

use std::fs;

use agent_of_empires::session::Instance;
use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

const STARTED: &str = "Started aoe daemon (pid ";

#[test]
#[parallel]
fn racing_clients_start_exactly_one_daemon() {
    let mut h = TuiTestHarness::new_in_tmp("autostart_race");
    h.stop_daemon_on_drop();

    let children: Vec<_> = (0..4)
        .map(|_| h.spawn_cli(&["acp", "status", "no-such-session"]))
        .collect();
    let started: Vec<String> = children
        .into_iter()
        .map(|child| {
            let out = child.wait_with_output().expect("wait for aoe");
            String::from_utf8_lossy(&out.stderr).into_owned()
        })
        .filter(|stderr| stderr.contains(STARTED))
        .collect();
    assert_eq!(
        started.len(),
        1,
        "one winner announces the start: {started:?}"
    );

    let pid_path = app_dir_in(h.home_path()).join("serve.pid");
    let pid = std::fs::read_to_string(pid_path).expect("serve.pid after autostart");
    assert!(
        started[0].contains(&format!("{STARTED}{})", pid.trim())),
        "announced pid matches serve.pid {pid}: {}",
        started[0]
    );
}

#[test]
#[parallel]
fn cold_tui_without_autostart_waits_for_explicit_reconnect() {
    require_tmux!();
    for (name, args) in [
        ("cold_no_autostart_flag", &["--no-autostart"][..]),
        ("cold_no_autostart_env", &[][..]),
    ] {
        let mut h = TuiTestHarness::new_in_tmp(name);
        h.stop_daemon_on_drop();
        h.remove_env("AOE_CITYHALL_MODE");
        if args.is_empty() {
            h.set_env("AOE_NO_AUTOSTART", "1");
        }
        let app = app_dir_in(h.home_path());
        let (disk_title, renamed_title) = ("DiskSeed3898", "DaemonRenamed3898");
        let row = Instance::new(disk_title, h.project_path().to_str().unwrap());
        fs::write(
            app.join("profiles/default/sessions.json"),
            serde_json::to_vec(std::slice::from_ref(&row)).unwrap(),
        )
        .unwrap();

        h.spawn(args);
        h.wait_for("aoe serve --core-only");
        h.assert_screen_contains("Not responding");
        h.assert_screen_not_contains(disk_title);
        assert!(!app.join("serve.pid").exists(), "opt-out started a daemon");
        assert!(
            !app.join("daemon/api.sock").exists(),
            "opt-out bound a socket"
        );

        h.run_cli_ok(&["serve", "--core-only"]);
        h.run_cli_ok(&[
            "--no-autostart",
            "session",
            "rename",
            &row.id,
            "--title",
            renamed_title,
        ]);
        h.send_keys("n"); // Fence a render after the Daemon is ready, without reconnecting.
        h.assert_screen_contains("[ r Reconnect ]");
        let rendered = fs::read(h.home_path().join("render.log")).unwrap();
        let rendered = String::from_utf8_lossy(&rendered);
        assert!(!rendered.contains(disk_title), "rendered a row from disk");
        assert!(!rendered.contains(renamed_title), "reconnected without r");

        h.send_keys("r");
        h.wait_for(renamed_title);
        h.assert_screen_not_contains(disk_title);
        h.assert_screen_not_contains("Not responding");
    }
}

/// `[serve] remote = true` reaches an autostart, which then refuses to start without a passphrase.
#[test]
#[parallel]
fn autostart_with_remote_in_config_requires_a_passphrase() {
    let mut h = TuiTestHarness::new_in_tmp("autostart_remote_config");
    h.stop_daemon_on_drop();
    h.remove_env("AOE_SERVE_PASSPHRASE");
    let app = app_dir_in(h.home_path());
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[mcp]\nenabled = true\n[serve]\nremote = true\n",
    )
    .unwrap();

    let stderr = h.run_cli_err(&["acp", "status", "no-such-session"]);
    assert!(stderr.contains("[serve] remote"), "{stderr}");
    assert!(
        !app.join("serve.pid").exists(),
        "a refused start left a daemon"
    );

    h.set_env("AOE_SERVE_PASSPHRASE", "");
    let stderr = h.run_cli_err(&["acp", "status", "no-such-session"]);
    assert!(stderr.contains("[serve] remote"), "{stderr}");
    assert!(
        !app.join("serve.pid").exists(),
        "an empty passphrase started a daemon"
    );
}
