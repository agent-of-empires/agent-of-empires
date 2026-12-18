//! A CLI command or the TUI that needs the daemon starts one, exactly once under a race,
//! and `--no-autostart` / `AOE_NO_AUTOSTART` opt out.

use serial_test::parallel;

use crate::harness::{app_dir_in, TuiTestHarness};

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

// Both the startup barrier and the TCP check use Linux process descriptors.
#[cfg(target_os = "linux")]
mod cold_tui_race {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    use agent_of_empires::daemon::local_unix_client;
    use agent_of_empires::session::{Instance, Status};
    use serial_test::parallel;

    use crate::harness::{app_dir_in, wait_until, TuiTestHarness};

    fn fd_targets(pid: u32) -> std::io::Result<impl Iterator<Item = PathBuf>> {
        Ok(fs::read_dir(format!("/proc/{pid}/fd"))?
            .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok()))
    }

    fn assert_no_tcp_listener(pid: u32) {
        let fds: Vec<_> = fd_targets(pid).unwrap().collect();
        for table in ["tcp", "tcp6"] {
            let path = format!("/proc/{pid}/net/{table}");
            let rows = match fs::read_to_string(&path) {
                Ok(rows) => rows,
                Err(err) if table == "tcp6" && err.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(err) => panic!("read {path}: {err}"),
            };
            for row in rows.lines().skip(1) {
                let mut fields = row.split_ascii_whitespace();
                if fields.nth(3) == Some("0A") {
                    let inode = fields.nth(5).expect("TCP socket inode");
                    let target = format!("socket:[{inode}]");
                    assert!(
                        !fds.iter().any(|fd| fd.as_os_str() == target.as_str()),
                        "Daemon {pid} owns a TCP listener: {row}"
                    );
                }
            }
        }
    }

    struct Panes<'a>(&'a TuiTestHarness);

    impl Drop for Panes<'_> {
        fn drop(&mut self) {
            // Prevent the racing clients from starting a Daemon during fixture teardown.
            let _ = self.0.tmux().arg("kill-server").output();
        }
    }

    fn pane_output(h: &TuiTestHarness, args: &[&str]) -> String {
        let output = h.tmux().args(args).output().expect("query tmux pane");
        assert!(
            output.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("tmux pane output")
    }

    #[tokio::test]
    #[parallel]
    async fn two_profiles_share_one_daemon_on_cold_tui_start() {
        crate::harness::require_tmux!();
        let mut h = TuiTestHarness::new_in_tmp("cold_tui_race");
        h.stop_daemon_on_drop();
        h.set_env("AOE_NO_AUTOSTART", "1");
        h.run_cli_ok(&["migrate"]);
        h.append_config("[logging]\nfile_path = \"startup.log\"\nrotation = \"never\"");

        let app = app_dir_in(h.home_path());
        let profiles = [("default", "Cold Cedar"), ("work", "Cold Maple")];
        let project = h.project_path();
        for (profile, title) in profiles {
            let dir = app.join("profiles").join(profile);
            fs::create_dir_all(&dir).unwrap();
            let mut row = Instance::new(title, project.to_str().unwrap());
            row.tool = "fake-agent".into();
            row.status = Status::Stopped;
            fs::write(
                dir.join("sessions.json"),
                serde_json::to_vec(&[row]).unwrap(),
            )
            .unwrap();
        }

        let socket = app.join("daemon/api.sock");
        let pid_path = app.join("serve.pid");
        let url_path = app.join("serve.url");
        let lock_path = fs::canonicalize(app.join("daemon/transaction.lock")).unwrap();
        let gate = fs::File::open(&lock_path).unwrap();
        fs2::FileExt::try_lock_exclusive(&gate).expect("hold cold-start gate");
        let _panes = Panes(&h);

        let command = h.cli_command(&[]);
        let binary = command.get_program().to_str().unwrap();
        let pids = profiles.map(|(profile, _)| {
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
                "AOE_LOG_LEVEL=info",
                binary,
                "--profile",
                profile,
            ]);
            h.tmux_new_detached(profile, &format!("exec {launch}"));
            pane_output(&h, &["display-message", "-p", "-t", profile, "#{pane_pid}"])
                .trim()
                .parse::<u32>()
                .expect("pane PID")
        });
        assert_ne!(pids[0], pids[1]);

        // Each client holds this descriptor while waiting for the transaction it cannot yet take.
        wait_until(Duration::from_secs(30), Duration::from_millis(25), || {
            for ((profile, _), pid) in profiles.into_iter().zip(pids) {
                let mut fds = fd_targets(pid).unwrap_or_else(|err| panic!("{profile} TUI: {err}"));
                if !fds.any(|fd| fd == lock_path) {
                    return Err(format!("{profile} TUI (PID {pid}) is not at the gate"));
                }
            }
            Ok(())
        });
        for path in [&pid_path, &socket, &url_path] {
            assert!(!path.exists(), "not a cold launch: {}", path.display());
        }
        drop(gate);

        for ((profile, title), (_, other_title)) in
            profiles.into_iter().zip(profiles.into_iter().rev())
        {
            let label = format!("[{profile}]");
            let screen = wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
                let screen = pane_output(&h, &["capture-pane", "-p", "-t", profile]);
                if screen.contains(&label) && screen.contains(title) {
                    Ok(screen)
                } else {
                    Err(format!("waiting for {label} and {title}:\n{screen}"))
                }
            });
            assert!(
                !screen.contains(other_title),
                "{profile} leaked another profile:\n{screen}"
            );
        }

        let pid: u32 = fs::read_to_string(pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let info = local_unix_client(&socket)
            .unwrap()
            .runtime_info_for_peer(pid)
            .await
            .expect("authenticate the winning Daemon over UDS");
        assert!(info.local_owner, "{info:?}");
        assert!(!url_path.exists(), "cold TUI start published a TCP URL");
        assert_no_tcp_listener(pid);

        let log = fs::read_to_string(app.join("startup.log")).unwrap();
        let starts: Vec<_> = log
            .lines()
            .filter(|line| line.contains("serve.daemon: daemon child spawned"))
            .collect();
        assert_eq!(starts.len(), 1, "expected one Daemon launch: {starts:?}");
        let winner = format!("pid={pid}");
        assert!(
            starts[0]
                .split_ascii_whitespace()
                .any(|field| field == winner),
            "launch does not match the live Daemon: {starts:?}"
        );
    }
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
