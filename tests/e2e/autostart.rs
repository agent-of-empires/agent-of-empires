//! A CLI command or the TUI that needs the daemon starts one, exactly once under a race,
//! and `--no-autostart` / `AOE_NO_AUTOSTART` opt out.

use std::fs;
use std::time::Duration;

use agent_of_empires::daemon::status::parse_positive_pid;
use agent_of_empires::session::Instance;
use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, wait_until, TuiTestHarness};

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
    let raw = std::fs::read_to_string(pid_path).expect("serve.pid after autostart");
    let pid = parse_positive_pid(&raw).expect("valid serve.pid");
    assert!(
        started[0].contains(&format!("{STARTED}{pid})")),
        "announced pid matches serve.pid {pid}: {}",
        started[0]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod cold_profiles {
    use super::*;
    use crate::harness::pid_alive;
    use agent_of_empires::session::Status;
    use fs2::FileExt;
    use std::path::Path;
    use std::time::Instant;

    #[cfg(target_os = "linux")]
    fn has_open_lock(pid: i32, path: &Path) -> bool {
        fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| fs::read_link(fd.path()).as_deref().ok() == Some(path))
        })
    }

    #[cfg(target_os = "macos")]
    fn has_open_lock(pid: i32, path: &Path) -> bool {
        std::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-p", &pid.to_string(), "--"])
            .arg(path)
            .output()
            .expect("inspect pane descriptors with macOS lsof")
            .status
            .success()
    }

    struct StopPanesFirst<'a>(&'a TuiTestHarness);

    impl Drop for StopPanesFirst<'_> {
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

    fn wait_for_pane(h: &TuiTestHarness, profile: &str, text: &str) -> String {
        wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
            let output = h
                .tmux()
                .args(["capture-pane", "-p", "-t", profile])
                .output()
                .expect("capture tmux pane");
            assert!(
                output.status.success(),
                "{profile} pane exited: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let screen = String::from_utf8_lossy(&output.stdout);
            if screen.contains(text) {
                Ok(screen.into_owned())
            } else {
                Err(format!("{profile}: waiting for {text:?}\n{screen}"))
            }
        })
    }

    #[test]
    #[parallel]
    fn two_cold_tuis_share_one_local_daemon_across_profiles() {
        require_tmux!();
        let mut h = TuiTestHarness::new_in_tmp("two_cold_tuis");
        h.stop_daemon_on_drop();
        // Only the panes can autostart, not the harness's cleanup commands.
        h.set_env("AOE_NO_AUTOSTART", "1");
        h.append_config("[logging]\nfile_path = \"startup.log\"\nrotation = \"never\"");
        h.run_cli_ok(&["migrate"]);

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

        let lock_path = fs::canonicalize(app.join("daemon/transaction.lock"))
            .expect("resolve lifecycle lock created by migrate");
        let gate = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open lifecycle lock");
        FileExt::try_lock_exclusive(&gate).expect("hold cold-start barrier");
        // On failure, stop both contenders before releasing the gate or stopping the Daemon.
        let _panes = StopPanesFirst(&h);
        let assert_cold = || {
            for file in ["serve.pid", "daemon/api.sock"] {
                assert!(!app.join(file).exists(), "not a cold launch: {file}");
            }
        };
        assert_cold();

        let cli = h.cli_command(&[]);
        let binary = cli.get_program().to_str().unwrap();
        let pane_pids = profiles.map(|(profile, _)| {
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
                "-u",
                "NOTIFY_SOCKET",
                "-u",
                "XPC_SERVICE_NAME",
                "AOE_LOG_LEVEL=debug",
                binary,
                "--profile",
                profile,
            ]);
            h.tmux_new_detached(profile, &format!("exec {launch}"));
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
        // On migrated storage, contenders retain the same lock descriptor while waiting.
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
        FileExt::unlock(&gate).expect("release cold-start barrier");

        for ((profile, title), (_, other_title)) in
            profiles.into_iter().zip(profiles.into_iter().rev())
        {
            let screen = wait_for_pane(&h, profile, title);
            assert!(
                !screen.contains(other_title),
                "{profile} leaked another profile:\n{screen}"
            );
        }
        let raw = fs::read_to_string(app.join("serve.pid")).expect("read shared Daemon PID");
        let pid = parse_positive_pid(&raw).expect("valid serve.pid");
        let stopped = h.run_cli_ok(&["serve", "--stop"]);
        assert!(
            stopped.contains(&format!("Stopped aoe serve daemon (PID {pid})")),
            "{stopped}"
        );
        for (profile, title) in profiles {
            let screen = wait_for_pane(&h, profile, "[ r Reconnect ]");
            assert!(
                !screen.contains(title),
                "{profile} kept its old row:\n{screen}"
            );
        }

        let log = fs::read_to_string(app.join("startup.log")).expect("read startup log");
        let launches: Vec<_> = log
            .lines()
            .filter(|line| line.contains("serve.daemon: daemon child spawned"))
            .collect();
        assert_eq!(
            launches.len(),
            1,
            "expected one Daemon launch: {launches:?}"
        );
        let pid_field = format!("pid={pid}");
        assert!(
            launches[0]
                .split_whitespace()
                .any(|field| field == pid_field),
            "{launches:?}"
        );
    }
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

/// systemd escapes a `-` in an instance name.
#[cfg(target_os = "linux")]
const UNIT: &str = r"aoe@my\x2dapp.service";

/// A home whose Daemon runs under a stand-in for systemd: this process, and a `systemctl`
/// that knows the service while `unit-loaded` exists.
#[cfg(target_os = "linux")]
struct Supervised {
    h: TuiTestHarness,
    notify_path: std::path::PathBuf,
    notify: tokio::net::UnixDatagram,
}

#[cfg(target_os = "linux")]
impl Supervised {
    fn new(name: &str) -> Self {
        let mut h = TuiTestHarness::new_in_tmp(name);
        h.stop_daemon_on_drop();
        h.append_config("[logging]\nfile_path = \"client.log\"\nrotation = \"never\"");
        h.set_env("AOE_LOG_LEVEL", "info");
        let systemctl = h.install_path_command("systemctl").join("systemctl");
        let loaded = h.home_path().join("unit-loaded");
        fs::write(&loaded, "").unwrap();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n*MainPID*) [ ! -e \"$HOME/exits-during-query\" ] ||\n\
             kill -KILL \"$(cat \"$HOME/exits-during-query\")\"; \
             if [ -e \"$HOME/unit-loaded\" ]; then printf 'LoadState=loaded\\n'; \
             else printf 'LoadState=not-found\\n'; fi\n\
             cat \"$HOME/unit-state\"; exit ;;\n\
             *' stop '*) printf '%s\\n' \"$*\" > \"$HOME/unit-stopped\"\n\
             [ ! -e \"$HOME/stop-denied\" ] || exit 1\n\
             [ ! -e \"$HOME/stop-hangs\" ] || exec sleep 60; exit ;;\nesac\n\
             [ -e '{}' ] && echo loaded || echo not-found\n",
            loaded.display()
        );
        fs::write(systemctl, script).unwrap();
        let notify_path = h.home_path().join("ready.sock");
        let notify = tokio::net::UnixDatagram::bind(&notify_path).unwrap();
        Self {
            h,
            notify_path,
            notify,
        }
    }

    fn start(&self) -> tokio::process::Child {
        self.start_with(&["serve", "--foreground", "--core-only"])
    }

    fn start_with(&self, args: &[&str]) -> tokio::process::Child {
        tokio::process::Command::from(self.h.cli_command(args))
            .env("NOTIFY_SOCKET", &self.notify_path)
            .env("MANAGERPID", std::process::id().to_string())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn start_ready(&self) -> tokio::process::Child {
        let daemon = self.start();
        tokio::time::timeout(Duration::from_secs(60), async {
            let mut buf = [0; 1024];
            loop {
                let len = self.notify.recv(&mut buf).await.unwrap();
                if buf[..len].starts_with(b"READY=1") {
                    break;
                }
            }
        })
        .await
        .expect("the supervised daemon never became ready");
        daemon
    }

    /// The record's file name ends in a digest of this machine and the app dir.
    fn record(&self) -> Option<std::path::PathBuf> {
        fs::read_dir(app_dir_in(self.h.home_path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("serve.supervisor.")
            })
    }

    /// The unit is the one this test happens to run in, or none, so it needs a fixed name.
    fn name_unit(&self) {
        let path = self.record().unwrap();
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["manager"] = "SystemdUser".into();
        record["name"] = UNIT.into();
        fs::write(path, record.to_string()).unwrap();
    }

    fn set_unit_state(&self, main_pid: u32, state: &str) {
        let state = format!("MainPID={main_pid}\nActiveState={state}\n");
        fs::write(self.h.home_path().join("unit-state"), state).unwrap();
    }

    fn wait_for_log(&self, line: &str) {
        let log = app_dir_in(self.h.home_path()).join("client.log");
        wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
            let log = fs::read_to_string(&log).unwrap_or_default();
            log.contains(line).then_some(()).ok_or(log)
        });
    }
}

#[cfg(target_os = "linux")]
fn terminate(daemon: &tokio::process::Child) {
    let pid = nix::unistd::Pid::from_raw(daemon.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
}

#[cfg(target_os = "linux")]
async fn stop(mut daemon: tokio::process::Child) {
    terminate(&daemon);
    assert!(daemon.wait().await.unwrap().success());
}

/// Under a service manager, a Client leaves the restart to that manager.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_client_waits_for_the_supervised_daemon_to_come_back() {
    let service = Supervised::new("autostart_supervised");
    let app = app_dir_in(service.h.home_path());
    let first = service.start_ready().await;
    let first_pid = first.id().unwrap();

    // A stopping Daemon refuses connections before its process is gone.
    fs::remove_file(app.join("daemon/api.sock")).unwrap();
    let client = service.h.spawn_cli(&["list", "--json"]);
    service.wait_for_log("waiting for the service manager");
    stop(first).await;
    service.name_unit();

    // Agents run the command an error names, so it must not name one that starts a daemon.
    let commands = [
        &["--no-autostart", "acp", "status", "no-such-session"][..],
        &["serve", "--status"],
        &["url"],
        &["log-level"],
    ];
    for args in commands {
        let advice = service.h.run_cli_err(args);
        assert!(
            advice.contains(&format!("`systemctl --user start '{UNIT}'`")),
            "{args:?}: {advice}"
        );
        assert!(!advice.contains("aoe serve`"), "{args:?}: {advice}");
        assert!(!advice.contains("aoe serve --"), "{args:?}: {advice}");
        assert!(!advice.contains("with: aoe serve"), "{args:?}: {advice}");
    }
    let loaded = service.h.home_path().join("unit-loaded");
    fs::remove_file(&loaded).unwrap();
    for args in commands {
        let advice = service.h.run_cli_err(args);
        assert!(
            advice.contains(&format!("{UNIT} is not loaded"))
                && advice.contains("run `aoe serve` once"),
            "{args:?}: {advice}"
        );
    }
    fs::write(&loaded, "").unwrap();

    let second = service.start();
    let output = tokio::task::spawn_blocking(move || client.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).expect("replacement returns the session list JSON");
    assert!(
        sessions.is_empty(),
        "isolated home has no Sessions: {sessions:?}"
    );
    assert!(stderr.contains("Waiting up to 30s for systemd"), "{stderr}");
    assert!(!stderr.contains(STARTED), "{stderr}");
    assert!(!stderr.contains("could not start"), "{stderr}");
    let raw = fs::read_to_string(app.join("serve.pid")).expect("replacement pid");
    let pid = parse_positive_pid(&raw).expect("valid serve.pid");
    assert_ne!(pid as u32, first_pid, "replacement must be a new process");
    assert_eq!(pid as u32, second.id().unwrap(), "{stderr}");
}

/// Holds a start that comes after the signal handlers, until dropped.
#[cfg(target_os = "linux")]
fn block_start(app: &std::path::Path) -> fs::File {
    // A forced exit leaves its report behind.
    let _ = fs::remove_file(app.join("daemon/startup.progress"));
    let identity = fs::File::create(app.join(".title-mutation.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&identity).unwrap();
    identity
}

/// Waits for the third step, which follows the PID file and the bundle.
#[cfg(target_os = "linux")]
fn wait_for_blocked_start(app: &std::path::Path) {
    wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
        let progress = fs::read_to_string(app.join("daemon/startup.progress")).unwrap_or_default();
        progress.ends_with(" 3").then_some(()).ok_or(progress)
    });
}

#[cfg(target_os = "linux")]
fn stop_blocked_start(h: &TuiTestHarness) {
    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(stopped.contains("Stopped aoe serve daemon"), "{stopped}");
    assert!(!app_dir_in(h.home_path()).join("serve.pid").exists());
}

/// A stop must not wait for a startup step that never ends.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_signal_or_stop_ends_a_daemon_that_is_still_starting() {
    let service = Supervised::new("autostart_signal");
    stop(service.start_ready().await).await;
    let app = app_dir_in(service.h.home_path());

    for command in [false, true] {
        let _blocked = block_start(&app);
        let mut daemon = service.start();
        wait_for_blocked_start(&app);
        if command {
            service.name_unit();
            let home = service.h.home_path();
            service.set_unit_state(daemon.id().unwrap(), "activating");
            stop_blocked_start(&service.h);
            // Else systemd starts it again: no exit before READY is a success to it.
            let stopped = fs::read_to_string(home.join("unit-stopped")).unwrap();
            assert_eq!(
                stopped.trim(),
                format!("--user --no-ask-password --no-block stop -- {UNIT}")
            );
        } else {
            terminate(&daemon);
        }
        let status = tokio::time::timeout(Duration::from_secs(60), daemon.wait()).await;
        assert!(status.unwrap().unwrap().success());
    }

    // In the background, the launcher holds the lifecycle lock too.
    let _blocked = block_start(&app);
    let mut launcher = service.h.spawn_cli(&["serve", "--core-only"]);
    wait_for_blocked_start(&app);
    stop_blocked_start(&service.h);
    assert!(!launcher.wait().unwrap().success());
}

/// The documented units start a Daemon that fails again, so a stopped one must not fail.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_stop_while_the_tunnel_starts_is_no_failure_to_restart() {
    let mut service = Supervised::new("autostart_tunnel_stop");
    service
        .h
        .set_env("AOE_SERVE_PASSPHRASE", "fixture-passphrase");
    let waiting = service.h.home_path().join("tunnel-waiting");
    let bin = service.h.install_path_command("cloudflared");
    let script = "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n\
                  : > \"$HOME/tunnel-waiting\"\nexec sleep 3600\n";
    fs::write(bin.join("cloudflared"), script).unwrap();
    let port = crate::harness::pick_free_port().to_string();
    let args = ["serve", "--foreground", "--remote", "--no-tailscale"];
    let mut daemon = service.start_with(&[&args[..], &["--port", port.as_str()]].concat());
    wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
        waiting
            .exists()
            .then_some(())
            .ok_or_else(|| "no tunnel start yet".into())
    });
    service.name_unit();
    let home = service.h.home_path();
    service.set_unit_state(1, "activating");

    stop_blocked_start(&service.h);
    let stopped = home.join("unit-stopped");
    assert!(
        !stopped.exists(),
        "stopped a unit that runs another process"
    );
    let status = daemon.wait().await.unwrap();
    assert!(status.success(), "systemd would start it again: {status}");
}

/// An owned service needs an accepted stop request even when systemd sees the Daemon as ready.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_service_stop_requires_systemd_to_accept_the_request() {
    let service = Supervised::new("autostart_lost_ready");
    let home = service.h.home_path();
    let app = app_dir_in(home);
    fs::remove_file(&service.notify_path).unwrap();
    // State, manager response, ownership, loading, and expected request/confirmation.
    for (state, response, owned, loaded, asked, noted) in [
        ("activating", "accept", true, true, true, false),
        ("activating", "hang", true, true, true, true),
        ("active", "accept", true, true, true, false),
        ("active", "deny", true, true, true, true),
        ("active", "accept", false, true, false, true),
        ("active", "accept", true, false, false, true),
        // A start timeout, after which systemd starts it again.
        (
            "deactivating\nSubState=stop-sigterm",
            "accept",
            true,
            true,
            true,
            false,
        ),
        // Don't cancel the next start if `ExecStop` was invoked by `systemctl restart`.
        (
            "deactivating\nSubState=stop",
            "accept",
            true,
            true,
            false,
            true,
        ),
    ] {
        let _ = fs::remove_file(app.join("client.log"));
        let mut daemon = service.start();
        service.wait_for_log("sd_notify READY failed");
        service.name_unit();
        let main_pid = if owned { daemon.id().unwrap() } else { 1 };
        service.set_unit_state(main_pid, state);
        if !loaded {
            fs::remove_file(home.join("unit-loaded")).unwrap();
        }
        match response {
            "hang" => fs::write(home.join("stop-hangs"), "").unwrap(),
            "deny" => fs::write(home.join("stop-denied"), "").unwrap(),
            _ => {}
        }
        let stop = service.h.spawn_cli(&["serve", "--stop"]);
        let output = stop.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{state}: {stderr}");
        let note = stderr.contains("systemd did not confirm");
        assert_eq!(note, noted, "{state}: {stderr}");
        assert_eq!(
            stderr.contains("service manager accepted the stop request"),
            !noted,
            "{state} {response}: {stderr}"
        );
        let stopped = fs::read_to_string(home.join("unit-stopped")).ok();
        assert_eq!(stopped.is_some(), asked, "{state} {response}");
        if let Some(stopped) = stopped {
            assert_eq!(
                stopped.trim(),
                format!("--user --no-ask-password --no-block stop -- {UNIT}")
            );
            fs::remove_file(home.join("unit-stopped")).unwrap();
        }
        let _ = fs::remove_file(home.join("stop-hangs"));
        let _ = fs::remove_file(home.join("stop-denied"));
        fs::write(home.join("unit-loaded"), "").unwrap();
        assert!(daemon.wait().await.unwrap().success(), "{state}");
    }
}

/// Without a main process, systemd can be about to start the one that just exited again.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_stop_cancels_the_restart_of_a_daemon_that_exits_during_the_query() {
    let service = Supervised::new("autostart_pending_restart");
    let home = service.h.home_path();
    let app = app_dir_in(home);
    stop(service.start_ready().await).await;
    // The unit once the Daemon is gone: its main process, its state, whether it ran the Daemon
    // last, and what is expected of aoe.
    for (main_pid, state, own, asked, noted) in [
        (0, "activating\nSubState=auto-restart", true, true, false),
        (
            0,
            "activating\nSubState=auto-restart-queued",
            true,
            true,
            false,
        ),
        (
            0,
            "failed\nSubState=failed-before-auto-restart",
            true,
            true,
            false,
        ),
        (0, "activating\nSubState=auto-restart", false, false, true),
        (0, "deactivating\nSubState=stop", true, false, true),
        (0, "failed\nSubState=failed", true, true, false),
        // A successor, which is not this stop's to end.
        (1, "activating\nSubState=start", false, false, true),
    ] {
        let _blocked = block_start(&app);
        let mut daemon = service.start();
        wait_for_blocked_start(&app);
        service.name_unit();
        let pid = daemon.id().unwrap();
        let last = if own { pid } else { pid + 1 };
        service.set_unit_state(main_pid, &format!("{state}\nExecMainPID={last}"));
        fs::write(home.join("exits-during-query"), pid.to_string()).unwrap();
        let stop = service.h.spawn_cli(&["serve", "--stop"]);
        let output = stop.wait_with_output().unwrap();
        fs::remove_file(home.join("exits-during-query")).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{state}: {stderr}");
        let note = stderr.contains("systemd did not confirm");
        assert_eq!(note, noted, "{state} {own}: {stderr}");
        let stopped = fs::remove_file(home.join("unit-stopped")).is_ok();
        assert_eq!(stopped, asked, "{state} {own}");
        daemon.wait().await.unwrap();
    }
}

/// The test is the launcher, so that `--stop` can end it before its detached child takes over.
#[cfg(target_os = "linux")]
#[test]
#[parallel]
fn a_stop_that_ends_the_launcher_also_ends_its_detached_start() {
    let mut h = TuiTestHarness::new_in_tmp("autostart_handoff");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&["serve", "--stop"]);
    let app = app_dir_in(h.home_path());
    let transaction = fs::File::options()
        .write(true)
        .open(app.join("daemon/transaction.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&transaction).unwrap();
    let mut launcher = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let birth = agent_of_empires::process::process_birth_identity(launcher.id())
        .unwrap()
        .unwrap();
    let ours = agent_of_empires::daemon::serve_files::namespace_scope(&app).unwrap();
    let report = format!(
        "handoff {} {} {} {ours} 1",
        launcher.id(),
        birth.start_id,
        birth.boot_id
    );
    fs::write(app.join("daemon/startup.progress"), report).unwrap();
    let stop = h.spawn_cli(&["serve", "--stop"]);
    wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
        let exited = launcher.try_wait().unwrap();
        exited.ok_or_else(|| "--stop has not ended the launcher".into())
    });

    let args = ["serve", "--daemon-child", "--core-only", "--start-attempt"];
    let mut command = h.cli_command(&[&args[..], &["handoff"]].concat());
    let mut child = command.stdin(transaction).spawn().unwrap();
    drop(command);
    let status = wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
        let exited = child.try_wait().unwrap();
        exited.ok_or_else(|| "the detached start still runs".into())
    });
    assert!(status.success(), "{status}");
    let output = stop.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    // A child that came up would be stopped too, and named here.
    let stopped = String::from_utf8_lossy(&output.stdout);
    let launcher = format!("(PID {})", launcher.id());
    assert!(stopped.contains(&launcher), "{stopped}");
    h.run_cli_ok(&["serve", "--core-only"]);
}

/// The state lock belongs to whoever reads or writes the serve state.
#[cfg(target_os = "linux")]
#[test]
#[parallel]
fn a_signal_or_stop_ends_a_start_that_waits_for_the_serve_state() {
    for through_cli in [false, true] {
        let mut h = TuiTestHarness::new_in_tmp("autostart_state_lock");
        h.stop_daemon_on_drop();
        h.run_cli_ok(&["serve", "--core-only"]);
        h.run_cli_ok(&["serve", "--stop"]);
        let app = app_dir_in(h.home_path());
        let lock = fs::File::options()
            .write(true)
            .open(app.join("serve.state.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let args = ["serve", "--foreground", "--core-only"];
        let mut child = h.cli_command(&args).spawn().unwrap();
        let waiter = format!(" {} ", child.id());
        wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
            let locks = fs::read_to_string("/proc/locks").unwrap();
            let blocked = |line: &str| line.contains("->") && line.contains(&waiter);
            locks.lines().any(blocked).then_some(()).ok_or(locks)
        });

        if through_cli {
            stop_blocked_start(&h);
        } else {
            let pid = nix::unistd::Pid::from_raw(child.id() as i32);
            nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait().unwrap() {
                Some(status) => break status,
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the start still runs after SIGTERM");
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        assert!(status.success(), "{status}");
    }
}

/// The start clears secrets from tmux before the server can watch for a signal.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_stop_does_not_wait_for_an_unresponsive_tmux() {
    let mut service = Supervised::new("autostart_tmux_stop");
    let pid_file = service.h.home_path().join("tmux-waiting");
    let bin = service.h.install_path_command("tmux");
    let script = "#!/bin/sh\ncase \"$*\" in *'set-environment -g -u'*) ;; *) exit 1 ;; esac\n\
                  echo $$ > \"$HOME/tmux-waiting.new\"\n\
                  mv \"$HOME/tmux-waiting.new\" \"$HOME/tmux-waiting\"\nexec sleep 60\n";
    fs::write(bin.join("tmux"), script).unwrap();
    let mut daemon = service.start();
    let tmux = wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
        fs::read_to_string(&pid_file).map_err(|error| error.to_string())
    });

    stop_blocked_start(&service.h);
    let status = daemon.wait().await.unwrap();
    assert!(status.success(), "{status}");
    // aoe kills a tmux command that takes too long, so one that still runs was not waited for.
    let tmux = nix::unistd::Pid::from_raw(tmux.trim().parse().unwrap());
    nix::sys::signal::kill(tmux, nix::sys::signal::Signal::SIGKILL)
        .expect("the stop waited for tmux");
}

/// Migrations and launch checks hold the lifecycle lock before the start has written its PID file.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_stop_ends_a_start_that_still_migrates() {
    struct MigrationGate {
        path: std::path::PathBuf,
        _writer: fs::File,
    }

    impl Drop for MigrationGate {
        fn drop(&mut self) {
            // A late Docker invocation must fail to open, not wait for a new writer.
            let _ = fs::remove_file(&self.path);
            // Closing the writer after unlinking releases every already-open reader.
        }
    }

    let mut service = Supervised::new("autostart_migration_stop");
    let home = service.h.home_path().to_path_buf();
    let app = app_dir_in(&home);
    let bin = service.h.install_path_command("docker");
    stop(service.start_ready().await).await;
    // Block in the shell itself, with no sleep child left behind when aoe exits.
    let script = "#!/bin/sh\nexec 3< \"$HOME/docker-release\" || exit 1\n\
                  : > \"$HOME/docker-waiting\"\nread -r release <&3\n";
    fs::write(bin.join("docker"), script).unwrap();

    for foreground in [true, false] {
        let path = home.join("docker-release");
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        // O_RDWR opens without waiting for Docker; CLOEXEC keeps the writer in this test.
        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let _gate = MigrationGate {
            path,
            _writer: writer,
        };
        // Makes the start retry the import of agent logins from Docker volumes.
        let attempts = app.join(".v002_volume_import_pending");
        fs::write(&attempts, "1").unwrap();
        let _ = fs::remove_file(home.join("docker-waiting"));
        let args: &[_] = match foreground {
            true => &["serve", "--foreground", "--core-only"],
            false => &["daemon", "start"],
        };
        let mut daemon = match foreground {
            true => service.start_with(args),
            false => tokio::process::Command::from(service.h.cli_command(args))
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        };
        wait_until(Duration::from_secs(60), Duration::from_millis(20), || {
            let waiting = home.join("docker-waiting").exists();
            waiting.then_some(()).ok_or_else(|| "no migration".into())
        });
        assert!(!app.join("serve.pid").exists());
        if foreground {
            service.name_unit();
            service.set_unit_state(daemon.id().unwrap(), "activating");
        }
        stop_blocked_start(&service.h);
        let status = daemon.wait().await.unwrap();
        assert_eq!(status.success(), foreground, "{status}");
        let attempts = fs::read_to_string(&attempts).unwrap();
        assert_eq!(attempts, "1", "the stop waited for the migration");
        assert_eq!(home.join("unit-stopped").exists(), foreground);
        let _ = fs::remove_file(home.join("unit-stopped"));
    }
}

/// The bundle is fetched before the server starts, so this start is found by its startup report.
/// It is also the first start of this service, which Clients must know about from then on.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_first_start_that_waits_for_its_cityhall_bundle_can_be_stopped() {
    let mut service = Supervised::new("autostart_bundle_stop");
    let cityhall = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/bundle", cityhall.local_addr().unwrap());
    service.h.set_env("AOE_CITYHALL_BUNDLE_URL", &url);
    let mut daemon = service.start();
    let unanswered = tokio::time::timeout(Duration::from_secs(60), cityhall.accept())
        .await
        .expect("the daemon never asked for its bundle")
        .unwrap();
    let record = service
        .record()
        .expect("the held start did not record its service");

    stop_blocked_start(&service.h);
    let status = daemon.wait().await.unwrap();
    assert!(status.success(), "launchd would start it again: {status}");
    assert!(record.exists(), "the stop forgot the service");

    fs::remove_file(&record).unwrap();
    drop((unanswered, cityhall));
    assert!(!service.start().wait().await.unwrap().success());
    let status = service.h.run_cli_err(&["serve", "--status"]);
    assert!(
        status.contains("starts aoe, so do not start another one"),
        "{status}"
    );
}

/// An older Daemon left no record, so a Client can win the first restart after an update.
#[cfg(target_os = "linux")]
#[tokio::test]
#[parallel]
async fn a_service_that_finds_another_daemon_gets_the_next_start() {
    let service = Supervised::new("autostart_service_lost");
    // In the foreground it leaves no launch record, so the service fails earlier.
    let mut other = service
        .h
        .spawn_cli(&["serve", "--foreground", "--core-only"]);
    let socket = app_dir_in(service.h.home_path()).join("daemon/api.sock");
    wait_until(Duration::from_secs(60), Duration::from_millis(50), || {
        let connected = std::os::unix::net::UnixStream::connect(&socket);
        connected.map(drop).map_err(|error| error.to_string())
    });
    assert!(!service.start().wait().await.unwrap().success());

    service.h.run_cli_ok(&["serve", "--stop"]);
    other.wait().unwrap();
    let status = service.h.run_cli_err(&["serve", "--status"]);
    assert!(
        status.contains("starts aoe, so do not start another one"),
        "{status}"
    );
}
