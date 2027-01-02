use std::{fs, time::Duration};

use agent_of_empires::daemon::{local_unix_client, DaemonClient};
use agent_of_empires::tmux::Session;
use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, wait_until, write_executable, TuiTestHarness};

const LIVE_KEY: &str = "Enter";
const ATTACH_KEY: &str = "Tab";
const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

fn tmux(h: &TuiTestHarness, args: &[&str]) -> String {
    let output = h.tmux().args(args).output().expect("run harness tmux");
    assert!(
        output.status.success(),
        "tmux {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn submit_rename(h: &TuiTestHarness, title: &str) {
    h.send_keys("r");
    h.wait_for("Edit Session");
    h.type_text(title);
    h.send_keys("Enter");
}

async fn daemon_title(daemon: &DaemonClient, epoch: &str, id: &str) -> String {
    daemon
        .runtime_snapshot(epoch)
        .await
        .unwrap()
        .contents
        .sessions
        .into_iter()
        .find(|row| row.id == id)
        .expect("fixture Session in the Daemon snapshot")
        .title
}

#[tokio::test]
#[parallel]
async fn explicit_reconnect_adopts_read_only_admission() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("read_only_native_admission");
    h.remove_env("AOE_CITYHALL_MODE");
    h.set_env("SHELL", "/bin/sh");
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.stop_daemon_on_drop();
    h.append_config(
        r#"[session]
live_send_exit_chord = "C-q"
strict_hotkeys = false"#,
    );
    let receipt = h.home_path().join("agent-input");
    let bin = h.install_path_command("fake-agent");
    write_executable(
        &bin.join("fake-agent"),
        &format!(
            r#"#!/bin/sh
printf 'ADMISSION_AGENT_READY\n'
while IFS= read -r line; do
    case "$line" in
        admission-drain) printf 'ADMISSION_AGENT_DRAINED\n' ;;
        *) printf '%s\n' "$line" >> {} ;;
    esac
done
"#,
            shell_words::quote(receipt.to_str().unwrap())
        ),
    );

    let socket = app_dir_in(h.home_path()).join("daemon/api.sock");
    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);
    let daemon = local_unix_client(&socket).unwrap();
    let writable = daemon.runtime_info().await.unwrap();
    assert!(writable.local_owner && !writable.read_only && !writable.cityhall_mode);

    let (initial, title, fresh) = ("Original Agent", "Admission Agent", "Admission_Agent");
    let project = h.project_path();
    let id = h.add_session(&[project.to_str().unwrap(), "-t", initial]);
    h.spawn_tui();
    h.wait_for(initial);
    h.wait_for_runtime_ready();
    submit_rename(&h, title);
    h.wait_for_processed_mutations();
    h.wait_for(title);
    assert_eq!(daemon_title(&daemon, &writable.epoch, &id).await, title);

    h.run_cli_ok(&["session", "start", &id]);
    let name = Session::generate_name(&id, title);
    // Refresh the title without changing the name of the live tmux fixture.
    assert_eq!(Session::generate_name(&id, fresh), name);
    let session = format!("={name}");
    let pane = format!("{session}:^.0");
    let panes = |h: &TuiTestHarness| tmux(h, &["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"]);
    let clients = |h: &TuiTestHarness| tmux(h, &["list-clients", "-F", "#{client_name}"]);
    let wait_for_receipt = |expected| {
        wait_until(TIMEOUT, POLL, || {
            let lines = fs::read_to_string(&receipt).map_err(|error| error.to_string())?;
            (lines == expected)
                .then_some(())
                .ok_or_else(|| format!("agent receipt: {lines:?}"))
        });
    };

    h.wait_for("ADMISSION_AGENT_READY");
    let before = panes(&h);
    assert!(clients(&h).is_empty());

    h.send_keys(LIVE_KEY);
    h.wait_for("● LIVE");
    h.type_text("writable-live");
    h.send_keys("Enter");
    wait_for_receipt("writable-live\n");
    h.send_keys("C-q");
    h.assert_screen_not_contains("● LIVE");

    let resume = h.terminal_resume_sequence();
    h.send_keys_unfenced(ATTACH_KEY);
    wait_until(TIMEOUT, POLL, || {
        let attached = tmux(
            &h,
            &["list-clients", "-t", &session, "-F", "#{client_name}"],
        );
        (!attached.is_empty())
            .then_some(())
            .ok_or_else(|| format!("no native client on {session}"))
    });
    h.send_keys_unfenced("writable-attach");
    h.send_keys_unfenced("Enter");
    let expected = "writable-live\nwritable-attach\n";
    wait_for_receipt(expected);
    tmux(&h, &["detach-client", "-s", &session]);
    h.wait_for_terminal_resume(resume);
    // Regaining the terminal does not confirm the daemon's access write.
    h.wait_for_processed_mutations();
    assert!(clients(&h).is_empty());
    assert_eq!(panes(&h), before);

    h.wait_for_processed_mutations();
    h.run_cli_ok(&["serve", "--stop"]);
    h.wait_for("[ r Reconnect ]");
    h.assert_screen_not_contains(title);
    let mut rows = h.read_sessions();
    rows[0]["title"] = fresh.into();
    fs::write(h.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
    h.run_cli_ok(&["serve", "--core-only", "--read-only", "--daemon"]);
    let daemon = local_unix_client(&socket).unwrap();
    let read_only = daemon.runtime_info().await.unwrap();
    assert!(read_only.local_owner && read_only.read_only && !read_only.cityhall_mode);
    assert_ne!(read_only.epoch, writable.epoch);
    assert_eq!(daemon_title(&daemon, &read_only.epoch, &id).await, fresh);

    // Render after readiness, then span a normal two-second Serve probe cycle.
    // This does not cover arbitrarily delayed retries.
    h.send_keys("Down");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut observation = tokio::time::interval(Duration::from_millis(100));
    loop {
        observation.tick().await;
        let screen = h.capture_screen();
        assert!(screen.contains("[ r Reconnect ]"), "{screen}");
        assert!(!screen.contains(fresh), "{screen}");
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    assert_eq!(panes(&h), before);

    h.send_keys("r");
    h.wait_for_timeout(fresh, Duration::from_secs(30));
    h.assert_screen_not_contains(title);
    h.assert_screen_not_contains("[ r Reconnect ]");
    h.wait_for("Unavailable");
    h.send_keys("R");
    h.wait_for("Read-only");
    h.wait_for("This Daemon refuses changes");
    h.send_keys("Escape");
    h.assert_screen_contains(fresh);

    submit_rename(&h, "Forbidden Rename");
    h.wait_for("Could Not Rename");
    h.send_keys("Escape");
    h.wait_for_absent("Could Not Rename", TIMEOUT);
    if h.capture_screen().contains("Edit Session") {
        h.send_keys("Escape");
        h.wait_for_absent("Edit Session", TIMEOUT);
    }

    h.send_keys(LIVE_KEY);
    h.wait_for("Live send failed");
    h.assert_screen_contains("Native interaction is unavailable");
    h.send_keys("Escape");
    h.assert_screen_not_contains("● LIVE");

    let resume = h.terminal_resume_sequence();
    // Native attach is silent on refusal. The input fence must render in the
    // TUI, not pass through to a child tmux client.
    h.send_keys(ATTACH_KEY);
    h.assert_screen_contains(fresh);

    // Acknowledge the drain on this pane after both input fences. The marker
    // also catches partial input concatenated with it instead of a new line.
    h.send_session_keys(&pane, "admission-drain");
    h.send_session_keys(&pane, "Enter");
    wait_until(TIMEOUT, POLL, || {
        let screen = h.capture_session_screen(&pane);
        screen
            .contains("ADMISSION_AGENT_DRAINED")
            .then_some(())
            .ok_or(screen)
    });
    assert!(
        clients(&h).is_empty(),
        "read-only admission attached a client"
    );
    assert_eq!(
        h.terminal_resume_sequence(),
        resume,
        "unexpected native handoff"
    );
    assert_eq!(panes(&h), before, "TUI or agent pane changed");
    assert_eq!(fs::read_to_string(receipt).unwrap(), expected);
    assert_eq!(daemon_title(&daemon, &read_only.epoch, &id).await, fresh);
}

#[tokio::test]
#[parallel]
async fn autostarted_daemon_outlives_last_tui() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("autostarted_daemon_outlives_tui");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();

    let app = app_dir_in(h.home_path());
    let pid_path = app.join("serve.pid");
    let socket = app.join("daemon/api.sock");
    assert!(
        !pid_path.exists() && !socket.exists(),
        "expected a cold TUI"
    );
    h.spawn_tui();
    h.wait_for_runtime_ready();
    let pid = fs::read_to_string(&pid_path).unwrap();
    let started = local_unix_client(&socket)
        .unwrap()
        .runtime_info()
        .await
        .unwrap();

    h.send_keys("q");
    h.wait_for("Quit Agent of Empires");
    h.send_keys_unfenced("y");
    h.wait_for_exit(TIMEOUT);

    let surviving = local_unix_client(&socket)
        .unwrap()
        .runtime_info()
        .await
        .unwrap();
    assert_eq!(surviving.epoch, started.epoch, "Daemon was replaced");
    assert_eq!(fs::read_to_string(pid_path).unwrap(), pid);
}

#[tokio::test]
#[parallel]
async fn read_only_replacement_refuses_new_handoff_without_revoking_existing_client() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("read_only_replacement_native_client");
    h.remove_env("AOE_CITYHALL_MODE");
    h.set_env("SHELL", "/bin/sh");
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.stop_daemon_on_drop();
    let receipt = h.home_path().join("native-input");
    let bin = h.install_path_command("fake-agent");
    write_executable(
        &bin.join("fake-agent"),
        &format!(
            r#"#!/bin/sh
printf 'NATIVE_HANDOFF_READY\n'
while IFS= read -r line; do
    printf '%s\n' "$line" >> {}
done
"#,
            shell_words::quote(receipt.to_str().unwrap())
        ),
    );

    let app = app_dir_in(h.home_path());
    let socket = app.join("daemon/api.sock");
    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);
    let writable = local_unix_client(&socket)
        .unwrap()
        .runtime_info()
        .await
        .unwrap();
    let pid = fs::read_to_string(app.join("serve.pid")).unwrap();
    let title = "Native Handoff";
    let id = h.add_session(&[h.project_path().to_str().unwrap(), "-t", title]);
    h.run_cli_ok(&["session", "start", &id]);
    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("NATIVE_HANDOFF_READY");

    let target = format!("={}", Session::generate_name(&id, title));
    let clients = || {
        tmux(
            &h,
            &[
                "list-clients",
                "-t",
                &target,
                "-F",
                "#{client_pid} #{client_name}",
            ],
        )
    };
    let resume = h.terminal_resume_sequence();
    h.send_keys_unfenced(ATTACH_KEY);
    let attached = wait_until(TIMEOUT, POLL, || {
        let clients = clients();
        if clients.lines().count() == 1 {
            Ok(clients)
        } else {
            Err(format!(
                "expected one native client on {target}, got {clients:?}"
            ))
        }
    });
    let send_input = |line, expected| {
        assert_eq!(clients(), attached);
        h.send_keys_unfenced(line);
        h.send_keys_unfenced("Enter");
        wait_until(TIMEOUT, POLL, || {
            let actual = fs::read_to_string(&receipt).map_err(|error| error.to_string())?;
            (actual == expected).then_some(()).ok_or(actual)
        });
    };

    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(
        stopped.contains(&format!("Stopped aoe serve daemon (PID {})", pid.trim())),
        "{stopped}"
    );
    send_input("after-stop", "after-stop\n");

    h.run_cli_ok(&["serve", "--core-only", "--read-only", "--daemon"]);
    let replacement = local_unix_client(&socket)
        .unwrap()
        .runtime_info()
        .await
        .unwrap();
    assert_ne!(replacement.epoch, writable.epoch);
    assert!(replacement.read_only && !replacement.interaction_capabilities.native_interaction);
    send_input("after-replacement", "after-stop\nafter-replacement\n");

    tmux(&h, &["detach-client", "-s", &target]);
    h.wait_for_terminal_resume(resume);
    h.wait_for("[ r Reconnect ]");
    h.send_keys("r");
    h.wait_for(title);
    let resume = h.terminal_resume_sequence();
    h.send_keys("T"); // Paired-terminal attach surfaces an explicit refusal.
    h.wait_for("Attachment failed");
    h.assert_screen_contains("Native interaction is unavailable");
    assert!(
        clients().is_empty(),
        "read-only Daemon allowed a fresh handoff"
    );
    assert_eq!(h.terminal_resume_sequence(), resume);
}
