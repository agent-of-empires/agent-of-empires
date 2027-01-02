//! `aoe serve` must take `serve.lock` before its startup migrations, so it cannot
//! write migrations while `aoe migrate` holds the lock.

use std::{path::PathBuf, time::Duration};

use fs2::FileExt;
use serial_test::parallel;

use crate::harness::{app_dir_in, pick_free_port, pid_alive, wait_for_port, TuiTestHarness};

const VERSION_FILE: &str = ".schema_version";

#[test]
#[parallel]
fn serve_is_refused_before_it_migrates_while_the_lock_is_held() {
    let control = TuiTestHarness::new("serve_lock_control");
    control.run_cli_ok(&["list"]);
    assert!(
        app_dir_in(control.home_path()).join(VERSION_FILE).exists(),
        "an ordinary command must migrate on a fresh home"
    );

    let h = TuiTestHarness::new("serve_lock_held");
    let app_dir = app_dir_in(h.home_path());
    std::fs::create_dir_all(&app_dir).unwrap();
    let lock = std::fs::File::create(app_dir.join("serve.lock")).unwrap();
    lock.try_lock_exclusive().unwrap();

    let stderr = h.run_cli_err(&["serve", "--port", "0"]);
    assert!(stderr.contains("starting or running"), "{stderr}");
    assert!(
        !app_dir.join(VERSION_FILE).exists(),
        "serve ran migrations while the lock was held"
    );
}

#[test]
#[parallel]
fn managed_controls_migrate_historical_launch_before_replay() {
    for (rollback, protected) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut h = TuiTestHarness::new(&format!("legacy_control_{rollback}_{protected}"));
        h.stop_daemon_on_drop();
        let port = crate::harness::pick_free_port();
        let port_text = port.to_string();
        let mut args = vec!["serve", "--port", &port_text];
        if protected {
            args.extend(["--passphrase", "legacy-auth"]);
        } else {
            args.extend(["--no-auth", "--behind-proxy", "--allowed-host", "127.0.0.1"]);
        }
        h.run_cli_ok(&args);
        let app = app_dir_in(h.home_path());
        let mut launch: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        let old_pid = launch["pid"].clone();
        launch["schema"] = 2.into();
        launch.as_object_mut().unwrap().remove("has_passphrase");
        let path = if rollback {
            "serve.rollback.launch"
        } else {
            "serve.launch"
        };
        std::fs::write(app.join(path), serde_json::to_vec(&launch).unwrap()).unwrap();
        if rollback {
            std::fs::write(
                app.join("serve.rollback.passphrase"),
                serde_json::to_vec(&serde_json::json!({
                    "pid": launch["pid"], "instance_id": launch["instance_id"],
                    "passphrase": if protected { Some("legacy-auth") } else { None },
                }))
                .unwrap(),
            )
            .unwrap();
        }
        std::fs::write(app.join(VERSION_FILE), "43").unwrap();
        h.run_cli_ok(&["serve", if rollback { "--rollback" } else { "--restart" }]);
        let current: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        assert_ne!(current["pid"], old_pid);
        assert_eq!(current["schema"], 4);
        assert_eq!(current["has_passphrase"], protected);
        assert_eq!(current["port"], launch["port"]);
        assert_eq!(current["profile"], launch["profile"]);
        assert_eq!(
            std::fs::read_to_string(app.join(VERSION_FILE)).unwrap(),
            agent_of_empires::migrations::current_schema_version().to_string()
        );
        assert!(crate::harness::wait_for_port(
            port,
            std::time::Duration::from_secs(10)
        ));
        h.run_cli_ok(&["serve", "--stop"]);
    }
}

#[test]
#[parallel]
fn managed_controls_refuse_future_launch_schema_without_stopping_predecessor() {
    for control in ["restart", "rollback", "promotion"] {
        let mut h = TuiTestHarness::new(&format!("future_launch_{control}"));
        h.stop_daemon_on_drop();
        let port = crate::harness::pick_free_port();
        if control == "promotion" {
            h.run_cli_ok(&["serve", "--core-only"]);
        } else {
            h.run_cli_ok(&[
                "serve",
                "--port",
                &port.to_string(),
                "--no-auth",
                "--behind-proxy",
                "--allowed-host",
                "127.0.0.1",
            ]);
        }
        let app = app_dir_in(h.home_path());
        let mut launch: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        let original = launch.clone();
        let pid = launch["pid"].as_u64().unwrap();
        launch["schema"] = 99.into();
        let record = if control == "rollback" {
            "serve.rollback.launch"
        } else {
            "serve.launch"
        };
        let bytes = serde_json::to_vec(&launch).unwrap();
        std::fs::write(app.join(record), &bytes).unwrap();
        if control == "rollback" {
            std::fs::write(
                app.join("serve.rollback.passphrase"),
                serde_json::to_vec(&serde_json::json!({
                    "pid": launch["pid"], "instance_id": launch["instance_id"], "passphrase": null,
                }))
                .unwrap(),
            )
            .unwrap();
        }
        std::fs::write(app.join(VERSION_FILE), "43").unwrap();
        let refused = match control {
            "restart" => h.run_cli(&["serve", "--restart"]),
            "rollback" => h.run_cli(&["serve", "--rollback"]),
            _ => h.run_cli(&[
                "serve",
                "--port",
                &port.to_string(),
                "--no-auth",
                "--behind-proxy",
                "--allowed-host",
                "127.0.0.1",
            ]),
        };
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("Unsupported daemon launch schema"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(std::fs::read(app.join(record)).unwrap(), bytes);
        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok(),
            "unsupported schema must not stop the verified predecessor"
        );
        let status = h.run_cli(&["serve", "--status"]);
        assert!(status.status.success());
        assert!(
            String::from_utf8_lossy(&status.stdout)
                .contains(&format!("Daemon: running (PID {pid})")),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );
        if control == "rollback" {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(
                    &std::fs::read(app.join("serve.launch")).unwrap()
                )
                .unwrap(),
                original
            );
        }
        h.run_cli_ok(&["serve", "--stop"]);
    }
}

#[test]
#[parallel]
fn managed_core_promotion_migrates_historical_launch_before_replay() {
    let mut h = TuiTestHarness::new("legacy_core_promotion");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    let app = app_dir_in(h.home_path());
    let mut launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
    let old_pid = launch["pid"].clone();
    launch["schema"] = 2.into();
    launch.as_object_mut().unwrap().remove("has_passphrase");
    std::fs::write(
        app.join("serve.launch"),
        serde_json::to_vec(&launch).unwrap(),
    )
    .unwrap();
    std::fs::write(app.join(VERSION_FILE), "43").unwrap();
    let port = crate::harness::pick_free_port();
    h.run_cli_ok(&[
        "serve",
        "--port",
        &port.to_string(),
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    let current: serde_json::Value =
        serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
    assert_ne!(current["pid"], old_pid);
    assert_eq!(current["schema"], 4);
    assert_eq!(current["core_only"], false);
    assert_eq!(current["has_passphrase"], false);
    assert_eq!(current["profile"], launch["profile"]);
    assert_eq!(current["port"], port);
    assert_eq!(
        std::fs::read_to_string(app.join(VERSION_FILE)).unwrap(),
        agent_of_empires::migrations::current_schema_version().to_string()
    );
    assert!(crate::harness::wait_for_port(
        port,
        std::time::Duration::from_secs(10)
    ));
    h.run_cli_ok(&["serve", "--stop"]);
}

#[test]
#[parallel]
fn tui_restart_failure_retains_predecessor_credential_for_rotation_and_removal() {
    use crate::harness::{app_dir_in, bind_saved_port, require_tmux, TuiTestHarness};
    use std::net::Ipv4Addr;
    use std::time::Duration;
    for rotate in [false, true] {
        require_tmux!();
        let mut h = TuiTestHarness::new(&format!("tui_rollback_credential_{rotate}"));
        h.stop_daemon_on_drop();
        let port = crate::harness::pick_free_port();
        let port_text = port.to_string();
        let predecessor_secret = "predecessor-secret-only-for-this-fixture";
        h.run_cli_ok(&[
            "serve",
            "--port",
            &port_text,
            "--passphrase",
            predecessor_secret,
        ]);
        let app = app_dir_in(h.home_path());
        let predecessor: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        let blocker = bind_saved_port(Ipv4Addr::UNSPECIFIED);
        let blocked_port = blocker.local_addr().unwrap().port();
        std::fs::write(app.join("serve.last_port"), blocked_port.to_string()).unwrap();
        if rotate {
            let tailscale = h.install_path_command("tailscale");
            std::fs::write(tailscale.join("tailscale"), "#!/bin/sh\nexit 1\n").unwrap();
            let cloudflared = h.install_path_command("cloudflared");
            std::fs::write(cloudflared.join("cloudflared"), "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'cloudflared version fixture'; exit 0; fi\nexit 7\n").unwrap();
            // Drive the actual G rotation path without exposing a public fixture tunnel.
            std::fs::write(app.join("serve.mode"), "tunnel").unwrap();
        }
        h.spawn_tui();
        h.wait_for_runtime_ready();
        h.send_keys("R");
        h.wait_for("Connections");
        h.send_keys("Enter");
        h.wait_for(if rotate { "tunnel" } else { "local" });
        let key = if rotate { "g" } else { "r" };
        h.send_keys_unfenced(key);
        h.wait_for(if rotate {
            "Press Enter for a new passphrase."
        } else {
            "Press Enter to restart."
        });
        h.send_keys_unfenced("Enter");
        h.wait_for_timeout("Dashboard start failed", Duration::from_secs(75));
        let retained: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.rollback.launch")).unwrap())
                .unwrap();
        let credential: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.rollback.passphrase")).unwrap())
                .unwrap();
        assert_eq!(retained["instance_id"], predecessor["instance_id"]);
        assert_eq!(credential["passphrase"], predecessor_secret);
        assert_eq!(credential["instance_id"], predecessor["instance_id"]);
        drop(blocker);
        h.run_cli_ok(&["serve", "--rollback"]);
        let restored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(app.join("serve.launch")).unwrap()).unwrap();
        assert_eq!(restored["port"], predecessor["port"]);
        assert_eq!(restored["has_passphrase"], true);
        assert_eq!(restored["remote"], false);
        assert_eq!(
            std::fs::read_to_string(app.join("serve.passphrase")).unwrap(),
            predecessor_secret
        );
    }
}

#[test]
#[parallel]
fn pending_schema_startup_gates_cli_tui_and_explicit_migrate_before_daemon_writes() {
    let mut h = TuiTestHarness::new("pending_schema_active_writer");
    h.stop_daemon_on_drop();
    h.run_cli_ok(&["serve", "--core-only"]);
    let app = app_dir_in(h.home_path());
    let marker = app.join(VERSION_FILE);
    std::fs::write(
        &marker,
        (agent_of_empires::migrations::current_schema_version() - 1).to_string(),
    )
    .unwrap();
    let original_marker = std::fs::read(&marker).unwrap();
    let original_launch = std::fs::read(app.join("serve.launch")).unwrap();
    for args in [&["list"][..], &[][..], &["migrate"][..]] {
        let result = h.run_cli(args);
        assert!(
            !result.status.success(),
            "startup must gate pending migrations"
        );
        assert_eq!(std::fs::read(&marker).unwrap(), original_marker);
        assert_eq!(
            std::fs::read(app.join("serve.launch")).unwrap(),
            original_launch
        );
    }
    h.run_cli_ok(&["serve", "--restart"]);
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        agent_of_empires::migrations::current_schema_version().to_string()
    );
    h.run_cli_ok(&["serve", "--stop"]);
}

fn install_tailnet_fixture(h: &mut TuiTestHarness) -> PathBuf {
    let bin = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::harness::write_executable(
        &bin.join("tailscale"),
        r#"#!/bin/sh
route() { printf '{"TCP":{"443":{"HTTPS":true}},"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"%s"}}}}}' "$1"; }
case "$*" in
  "status --json") echo '{"Self":{"DNSName":"fixture.tailnet.ts.net."}}' ;;
  "serve status --json") cat "$AOE_TEST_SERVE_STATE" 2>/dev/null || echo '{}' ;;
  "serve --bg "*) route "$4" > "$AOE_TEST_SERVE_STATE" ;;
  "serve --https=443 off") echo '{}' > "$AOE_TEST_SERVE_STATE" ;;
esac
"#,
    );
    h.add_path_dir(&bin);
    let state = h.home_path().join("serve.json");
    h.set_env("AOE_TEST_SERVE_STATE", &state);
    state
}

fn seed_tailnet_rollback(h: &TuiTestHarness, port: u16) -> Vec<(PathBuf, String)> {
    let path = app_dir_in(h.home_path()).join("serve.launch");
    let mut launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    launch["port"] = port.into();
    assert_eq!(launch["has_passphrase"], false);
    let credential = serde_json::json!({
        "pid": launch["pid"], "instance_id": launch["instance_id"], "passphrase": null,
    });
    let pair = vec![
        (
            path.with_file_name("serve.rollback.launch"),
            launch.to_string(),
        ),
        (
            path.with_file_name("serve.rollback.passphrase"),
            credential.to_string(),
        ),
    ];
    for (file, content) in &pair {
        std::fs::write(file, content).unwrap();
    }
    pair
}

/// #8035: both replacements refuse a foreign route without touching the old Daemon.
#[test]
#[parallel]
fn cli_tailnet_promotion_and_rollback_refuse_a_foreign_route() {
    for rollback in [false, true] {
        let mut h = TuiTestHarness::new(&format!("serve_tailnet_replacement_{rollback}"));
        h.stop_daemon_on_drop();
        h.remove_env("AOE_SERVE_PASSPHRASE");
        let state = install_tailnet_fixture(&mut h);
        let port = pick_free_port();
        let port_text = port.to_string();
        let (args, retained) = if rollback {
            // The retained launch and its running predecessor must be distinct routes.
            let running_port = loop {
                let candidate = pick_free_port();
                if candidate != port {
                    break candidate.to_string();
                }
            };
            h.run_cli_ok(&["serve", "--tailnet", "--port", &running_port]);
            (vec!["serve", "--rollback"], seed_tailnet_rollback(&h, port))
        } else {
            h.run_cli_ok(&["serve", "--core-only"]);
            (vec!["serve", "--tailnet", "--port", &port_text], Vec::new())
        };
        let pid = || {
            std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.pid"))
                .ok()
                .and_then(|value| value.trim().parse::<i32>().ok())
        };
        let before = pid().expect("serve.pid missing");
        let our_route = if rollback {
            std::fs::read_to_string(&state).expect("running tailnet route")
        } else {
            assert!(!state.exists(), "core-only started a tailnet route");
            "{}".to_owned()
        };
        let rollback_files = ["serve.rollback.launch", "serve.rollback.passphrase"]
            .map(|name| app_dir_in(h.home_path()).join(name));
        if !rollback {
            assert!(rollback_files.iter().all(|file| !file.exists()));
        }
        let foreign = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:9"}}}}}"#;
        std::fs::write(&state, foreign).unwrap();

        let stderr = h.run_cli_err(&args);
        assert!(stderr.contains("left untouched"), "{rollback}: {stderr}");
        assert_eq!(pid(), Some(before));
        assert!(pid_alive(before), "{rollback}: predecessor stopped");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), foreign);
        for (file, content) in &retained {
            assert_eq!(&std::fs::read_to_string(file).unwrap(), content);
        }
        if !rollback {
            assert!(
                rollback_files.iter().all(|file| !file.exists()),
                "refused promotion must not retain a rollback pair"
            );
        }
        h.run_cli_ok(&["--no-autostart", "profile", "list"]);

        // The same request succeeds once :443 is free, or our own route can be replaced.
        std::fs::write(&state, our_route).unwrap();
        h.run_cli_ok(&args);
        assert_ne!(pid().expect("replacement PID missing"), before);
        assert!(wait_for_port(port, Duration::from_secs(10)));
    }
}
