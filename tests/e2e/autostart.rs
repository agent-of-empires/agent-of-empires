//! A CLI command or the TUI that needs the daemon starts one, exactly once under a race,
//! and `--no-autostart` / `AOE_NO_AUTOSTART` opt out.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use agent_of_empires::daemon::local_unix_client;
use agent_of_empires::session::{Instance, Status};
use fs2::FileExt;
use serial_test::parallel;

use crate::harness::{app_dir_in, pid_alive, wait_until, TuiTestHarness};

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

#[cfg(target_os = "linux")]
fn has_open_lock(pid: i32, lock_path: &Path) -> bool {
    fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
        fds.flatten()
            .any(|fd| fs::read_link(fd.path()).as_deref().ok() == Some(lock_path))
    })
}

#[cfg(target_os = "macos")]
fn has_open_lock(pid: i32, lock_path: &Path) -> bool {
    std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "--"])
        .arg(lock_path)
        .output()
        .expect("inspect pane descriptors with macOS lsof")
        .status
        .success()
}

#[test]
#[parallel]
fn two_cold_tuis_share_one_local_daemon_across_profiles() {
    struct KillPanesBeforeDaemonStop<'a>(&'a TuiTestHarness);
    impl Drop for KillPanesBeforeDaemonStop<'_> {
        fn drop(&mut self) {
            let panes = self
                .0
                .tmux()
                .args(["list-panes", "-a", "-F", "#{pane_pid}"])
                .output()
                .ok();
            let _ = self.0.tmux().arg("kill-server").output();
            if let Some(panes) = panes {
                let pids: Vec<i32> = String::from_utf8_lossy(&panes.stdout)
                    .lines()
                    .filter_map(|line| line.parse().ok())
                    .collect();
                let deadline = Instant::now() + Duration::from_secs(5);
                while pids.iter().copied().any(pid_alive) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    crate::harness::require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("two_cold_tuis");
    h.stop_daemon_on_drop();
    // Teardown must not autostart a Daemon after the explicit stop.
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.append_config("[logging]\nfile_path = \"startup.log\"\nrotation = \"never\"");

    let app = app_dir_in(h.home_path());
    let socket = app.join("daemon/api.sock");
    let pid_path = app.join("serve.pid");
    let url_path = app.join("serve.url");
    let log_path = app.join("startup.log");
    let profiles = [("default", "Cold Cedar"), ("work", "Cold Maple")];
    let runtime_state = |profile: &str| h.home_path().join(format!("{profile}.runtime"));
    h.run_cli_ok(&["migrate"]);
    let project = h.project_path();
    let mut expected = Vec::new();
    for (profile, title) in profiles {
        let dir = app.join("profiles").join(profile);
        fs::create_dir_all(&dir).unwrap();
        let mut row = Instance::new(title, project.to_str().unwrap());
        row.tool = "fake-agent".into();
        row.status = Status::Stopped;
        fs::write(
            dir.join("sessions.json"),
            serde_json::to_vec(&[&row]).unwrap(),
        )
        .unwrap();
        expected.push((row.id, profile, title));
    }

    let wait_for_pane = |name: &str, texts: &[&str]| {
        wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
            let output = h
                .tmux()
                .args(["capture-pane", "-p", "-t", name])
                .output()
                .expect("capture tmux pane");
            if !output.status.success() {
                panic!(
                    "{name} pane exited: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let screen = String::from_utf8_lossy(&output.stdout);
            if texts.iter().all(|text| screen.contains(text)) {
                Ok(screen.into_owned())
            } else {
                Err(format!("{name}: waiting for {texts:?}\n{screen}"))
            }
        })
    };

    let assert_cold = || {
        for path in [&pid_path, &socket, &url_path] {
            assert!(!path.exists(), "not a cold launch: {}", path.display());
        }
    };

    let lock_path = fs::canonicalize(app.join("daemon/transaction.lock"))
        .expect("resolve lifecycle lock created by migrate");
    let gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open lifecycle lock");
    FileExt::try_lock_exclusive(&gate).expect("hold cold-start barrier");
    let _kill_panes = KillPanesBeforeDaemonStop(&h);
    assert_cold();

    let cli = h.cli_command(&[]);
    let binary = cli.get_program().to_str().unwrap();
    for (profile, _) in profiles {
        let state_env = format!("AOE_E2E_RUNTIME_STATE={}", runtime_state(profile).display());
        let launch = shell_words::join([
            "env",
            "-u",
            "AOE_NO_AUTOSTART",
            "-u",
            "AOE_DAEMON_URL",
            "-u",
            "AOE_DAEMON_TOKEN",
            "-u",
            "AOE_SERVE_PORT",
            "-u",
            "AOE_CITYHALL_MODE",
            "-u",
            "AOE_CITYHALL_BUNDLE_URL",
            "-u",
            "AOE_CITYHALL_BUNDLE_TOKEN",
            "AOE_LOG_LEVEL=debug",
            &state_env,
            binary,
            "--profile",
            profile,
        ]);
        h.tmux_new_detached(profile, &format!("exec {launch}"));
    }
    let pane_pids = profiles.map(|(profile, _)| {
        let output = h
            .tmux()
            .args(["display-message", "-p", "-t", profile, "#{pane_pid}"])
            .output()
            .expect("query tmux pane PID");
        assert!(
            output.status.success(),
            "{profile}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<i32>()
            .expect("parse tmux pane PID")
    });
    assert_ne!(pane_pids[0], pane_pids[1], "expected two TUI processes");
    // On the migrated store, each TUI opens this descriptor in native acquisition
    // and retains it across retries. The held gate prevents either from advancing.
    wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
        for ((profile, _), pid) in profiles.into_iter().zip(pane_pids) {
            assert!(pid_alive(pid), "{profile} TUI (PID {pid}) exited");
            if !has_open_lock(pid, &lock_path) {
                return Err(format!(
                    "{profile} TUI (PID {pid}) has not opened {lock_path:?}"
                ));
            }
        }
        Ok(())
    });
    assert_cold();
    drop(gate);

    for ((profile, title), (_, other_title)) in profiles.into_iter().zip(profiles.into_iter().rev())
    {
        let screen = wait_for_pane(profile, &[title]);
        assert!(
            !screen.contains(other_title),
            "{profile} leaked another profile:\n{screen}"
        );
    }

    let pid: u32 = fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let launch: serde_json::Value =
        serde_json::from_slice(&fs::read(app.join("serve.launch")).unwrap()).unwrap();
    assert_eq!(launch["pid"], pid);
    assert_eq!(launch["core_only"], true);
    assert!(!url_path.exists(), "cold TUI launch published a TCP URL");

    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let client = local_unix_client(&socket).expect("create local UDS client");
        let info = client
            .runtime_info_for_peer(pid)
            .await
            .expect("authenticate Daemon PID");
        assert!(info.local_owner, "{info:?}");
        let snapshot = client
            .runtime_snapshot(&info.epoch)
            .await
            .expect("read Daemon projection");
        for (id, profile, title) in expected {
            assert!(
                snapshot
                    .contents
                    .sessions
                    .iter()
                    .any(|row| row.id == id && row.profile == profile && row.title == title),
                "Daemon did not project {profile}/{title}: {snapshot:?}"
            );
        }
    });

    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        for (profile, _) in profiles {
            let state = fs::read_to_string(runtime_state(profile));
            if state.as_deref().ok() != Some("ready") {
                return Err(format!("{profile} runtime is not ready: {state:?}"));
            }
        }
        Ok(())
    });
    let pid_field = format!("pid={pid}");
    let startup_log = fs::read_to_string(&log_path).expect("read startup log");
    let starts: Vec<_> = startup_log
        .lines()
        .filter(|line| line.contains("[AOE_START_MARKER]"))
        .collect();
    assert_eq!(
        starts.len(),
        3,
        "expected two TUIs and one Daemon: {starts:?}"
    );
    assert!(starts
        .iter()
        .any(|line| line.split_whitespace().any(|field| field == pid_field)));

    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(
        stopped.contains(&format!("Stopped aoe serve daemon (PID {pid})")),
        "{stopped}"
    );
    for (profile, title) in profiles {
        let screen = wait_for_pane(profile, &["Not responding", "[ r Reconnect ]"]);
        assert!(
            !screen.contains(title),
            "{profile} kept its old row:\n{screen}"
        );
    }
    assert!(!socket.exists(), "Daemon stop left its UDS behind");

    // Count launches across both clients, not just the surviving PID.
    let log = fs::read_to_string(log_path).expect("read startup log");
    let launches: Vec<_> = log
        .lines()
        .filter(|line| line.contains("serve.daemon: daemon child spawned"))
        .collect();
    assert_eq!(
        launches.len(),
        1,
        "expected one Daemon launch: {launches:?}"
    );
    assert!(
        launches[0]
            .split_whitespace()
            .any(|field| field == pid_field),
        "{launches:?}"
    );
}

#[test]
#[parallel]
fn opt_out_hard_fails_without_spawning() {
    let mut h = TuiTestHarness::new_in_tmp("autostart_opt_out");
    h.stop_daemon_on_drop();

    h.run_cli_err(&["--no-autostart", "acp", "status", "no-such-session"]);
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.run_cli_err(&["acp", "status", "no-such-session"]);

    assert!(
        !app_dir_in(h.home_path()).join("serve.pid").exists(),
        "an opted-out client must not start a daemon"
    );
}

/// With autostart off and no Daemon, the TUI refuses to open and starts nothing; once a
/// core runs, the TUI reuses it.
#[test]
#[parallel]
fn native_opt_out_refuses_to_open_and_reuses_existing_core() {
    crate::harness::require_tmux!();
    for use_env in [false, true] {
        let mut h = TuiTestHarness::new_in_tmp(if use_env {
            "native_autostart_env"
        } else {
            "native_autostart_flag"
        });
        h.stop_daemon_on_drop();
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        let args: &[&str] = if use_env {
            h.set_env("AOE_NO_AUTOSTART", "1");
            &[]
        } else {
            &["--no-autostart"]
        };
        let (status, stderr) = h.run_tui_to_exit(args);
        assert_ne!(status, 0, "the TUI opened without a Daemon");
        assert!(stderr.contains("autostart is disabled"), "{stderr}");
        let app = app_dir_in(h.home_path());
        assert!(!app.join("serve.pid").exists(), "opt-out started a daemon");
        assert!(
            !app.join("daemon/api.sock").exists(),
            "opt-out created a native listener"
        );

        h.run_cli_ok(&["serve", "--core-only"]);
        let original_pid = std::fs::read_to_string(app.join("serve.pid")).unwrap();
        h.spawn(args);
        h.wait_for_runtime_ready();
        assert_eq!(
            std::fs::read_to_string(app.join("serve.pid")).unwrap(),
            original_pid,
            "the TUI replaced the existing owner"
        );
        let launch: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        assert_eq!(launch["core_only"], true, "the TUI changed exposure");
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
