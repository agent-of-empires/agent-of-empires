use std::{fs, time::Duration};

use agent_of_empires::tmux::Session;
use serial_test::parallel;

use crate::harness::{require_tmux, wait_until, write_executable, TuiTestHarness};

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

#[test]
#[parallel]
fn read_only_daemon_refuses_live_send_and_native_attach() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("read_only_native_admission");
    h.set_env("SHELL", "/bin/sh");
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.stop_daemon_on_drop();
    h.append_config(
        r#"[session]
default_attach_mode = "live_send"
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

    h.run_cli_ok(&["serve", "--core-only", "--daemon"]);
    let title = "Admission Agent";
    let project = h.project_path();
    let id = h.add_session(&[project.to_str().unwrap(), "-t", title]);
    h.run_cli_ok(&["session", "start", &id]);
    let session = format!("={}", Session::generate_name(&id, title));
    let pane = format!("{session}:^.0");
    let pane_identity = |h: &TuiTestHarness| {
        tmux(
            h,
            &[
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{pane_id} #{pane_pid}",
            ],
        )
    };
    let clients = |h: &TuiTestHarness| tmux(h, &["list-clients", "-F", "#{client_name}"]);
    let wait_for_receipt = |expected| {
        wait_until(TIMEOUT, POLL, || {
            let lines = fs::read_to_string(&receipt).map_err(|error| error.to_string())?;
            (lines == expected)
                .then_some(())
                .ok_or_else(|| format!("agent receipt: {lines:?}"))
        });
    };

    h.spawn_tui();
    h.wait_for(title);
    h.wait_for_runtime_ready();
    h.wait_for("ADMISSION_AGENT_READY");
    let identity = pane_identity(&h);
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
    assert!(clients(&h).is_empty());
    assert_eq!(pane_identity(&h), identity);

    h.kill_tui();
    h.run_cli_ok(&["serve", "--stop"]);
    h.run_cli_ok(&["serve", "--core-only", "--read-only", "--daemon"]);
    h.spawn_tui();
    h.wait_for(title);
    h.wait_for("Unavailable");
    h.send_keys("R");
    h.wait_for("Read-only");
    h.wait_for("This Daemon refuses changes");
    h.send_keys("Escape");
    h.assert_screen_contains(title);

    h.send_keys(LIVE_KEY);
    h.wait_for("Live send failed");
    h.assert_screen_contains("Native interaction is unavailable");
    h.send_keys("Escape");
    h.assert_screen_not_contains("● LIVE");

    let resume = h.terminal_resume_sequence();
    // Native attach is silent on refusal. The input fence must render in the
    // TUI, not pass through to a child tmux client.
    h.send_keys(ATTACH_KEY);
    h.assert_screen_contains(title);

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
    assert_eq!(pane_identity(&h), identity, "agent pane or PID changed");
    assert_eq!(fs::read_to_string(receipt).unwrap(), expected);
}
