//! Revoking Daemon authority must stop terminal input, including without a VT channel.

use std::io::Write;
use std::time::Duration;

use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, wait_until, TuiTestHarness};

fn tmux_supports_pipe_output() -> bool {
    let output = std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .unwrap();
    output.status.success()
        && agent_of_empires::tmux::tmux_pipe_version_supported(&String::from_utf8_lossy(
            &output.stdout,
        ))
}

fn tmux_field(h: &TuiTestHarness, target: &str, field: &str) -> Result<String, String> {
    let output = h
        .tmux()
        .args(["display-message", "-p", "-t", target, "-F", field])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn arm_result(gate: &std::path::Path, attempt: u64) -> Result<String, String> {
    std::fs::read_to_string(gate.join(format!("attempt-{attempt}-result")))
        .map_err(|error| error.to_string())
}

fn wait_for_received(path: &std::path::Path, byte: u8) -> Vec<u8> {
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let bytes = std::fs::read(path).map_err(|error| format!("{path:?}: {error}"))?;
        if bytes.contains(&byte) {
            Ok(bytes)
        } else {
            Err(format!("{path:?} has not received {byte:#04x}: {bytes:?}"))
        }
    })
}

#[test]
#[parallel]
fn offline_live_input_does_not_reach_same_pane_replacement() {
    require_tmux!();

    let mut h = TuiTestHarness::new_in_tmp("offline_live_input");
    h.stop_daemon_on_drop();
    h.append_config("[tmux]\nvt_live = false\nclipboard = \"disabled\"");
    let bin = h.install_path_command("fake-agent");
    let receiver = bin.join("fake-agent");
    std::fs::write(
        &receiver,
        r#"#!/bin/sh
set -eu
role=${1:-original}
log="${0%/*}/$role.input"
stty raw -echo
: > "$log"
printf 'Receiver ready: %s\n' "$role"
exec tee -a "$log"
"#,
    )
    .unwrap();

    h.run_cli_ok(&["serve", "--core-only"]);
    let id = h.add_session(&[h.project_path().to_str().unwrap(), "-t", "Input Fence"]);
    let session = agent_of_empires::tmux::Session::generate_name(&id, "Input Fence");
    let target = format!("={session}:^.0");
    let timeout = Duration::from_secs(10);
    h.spawn(&["--no-autostart"]);
    h.wait_for_runtime_ready();
    h.wait_for("Input Fence");
    h.send_keys("Enter");
    h.wait_for("LIVE");
    h.wait_for("Receiver ready: original");
    let pane = tmux_field(&h, &target, "#{pane_id}").unwrap();
    let original_pid = tmux_field(&h, &pane, "#{pane_pid}").unwrap();
    assert_eq!(tmux_field(&h, &pane, "#{pane_pipe}").unwrap(), "0");
    h.send_keys("a");
    assert_eq!(wait_for_received(&bin.join("original.input"), b'a'), b"a");

    // Entering LIVE stamps the Session's access time through the Daemon.
    h.wait_for_processed_mutations();
    h.run_cli_ok(&["serve", "--stop"]);
    h.wait_for("[ r Reconnect ]");
    let tmux_ok = |args: &[&str]| {
        let out = h.tmux().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let replacement = format!(
        "exec {} replacement",
        shell_words::quote(receiver.to_str().unwrap())
    );
    tmux_ok(&["respawn-pane", "-k", "-t", &pane, &replacement]);
    wait_until(timeout, Duration::from_millis(20), || {
        tmux_ok(&["capture-pane", "-p", "-t", &pane])
            .contains("Receiver ready: replacement")
            .then_some(())
            .ok_or("replacement receiver is not ready".into())
    });
    let replacement_pid = tmux_field(&h, &pane, "#{pane_pid}").unwrap();
    assert_ne!(replacement_pid, original_pid);
    assert_eq!(tmux_field(&h, &target, "#{pane_id}").unwrap(), pane);

    // send_keys waits for the TUI to acknowledge the following F12.
    h.send_keys("x");
    h.assert_screen_contains("[ r Reconnect ]");
    let log = bin.join("replacement.input");
    tmux_ok(&["send-keys", "-t", &pane, "-l", "."]);
    assert_eq!(wait_for_received(&log, b'.'), b".", "offline input leaked");

    h.run_cli_ok(&["serve", "--core-only"]);
    h.send_keys("r");
    h.wait_for_runtime_ready();
    h.wait_for("Input Fence");
    h.send_keys("Enter");
    h.wait_for("LIVE");
    h.send_keys("v");
    assert_eq!(
        wait_for_received(&log, b'v'),
        b".v",
        "expected only the probe and fresh post-reconnect input"
    );
    assert_eq!(tmux_field(&h, &target, "#{pane_id}").unwrap(), pane);
    assert_eq!(
        tmux_field(&h, &pane, "#{pane_pid}").unwrap(),
        replacement_pid
    );

    // A final direct PTY probe closes the observation window after TUI exit.
    h.send_keys("C-q");
    h.wait_for_absent("LIVE", timeout);
    h.send_keys_unfenced("C-c");
    h.wait_for_exit(timeout);
    tmux_ok(&["send-keys", "-t", &pane, "-l", "!"]);
    assert_eq!(
        wait_for_received(&log, b'!'),
        b".v!",
        "unexpected bytes reached the receiver before the final probe"
    );
}

#[test]
#[parallel]
fn fullscreen_preview_arms_vt_after_publishing_a_cached_capture() {
    require_tmux!();
    if !tmux_supports_pipe_output() {
        eprintln!("Skipping test: tmux 3.4+ required for an output-capable pipe");
        return;
    }

    let mut h = TuiTestHarness::new_in_tmp("fullscreen_cached_preview");
    h.stop_daemon_on_drop();
    h.append_config("[tmux]\nvt_live = false\nclipboard = \"disabled\"");
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        "#!/bin/sh\nprintf '\\033[?1049hFULLSCREEN_READY\\n'\nIFS= read -r line\nprintf 'CACHE_READY\\n'\nexec cat\n",
    )
    .unwrap();
    let project = h.project_path();
    let id = h.add_session(&[project.to_str().unwrap(), "-t", "Fullscreen"]);
    let session = agent_of_empires::tmux::Session::generate_name(&id, "Fullscreen");
    let target = format!("={session}:^.0");
    h.run_cli_ok(&["session", "start", &id]);
    let pane = wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
        if tmux_field(&h, &target, "#{alternate_on}")? != "1" {
            return Err("agent has not entered the alternate screen".into());
        }
        tmux_field(&h, &target, "#{pane_id}")
    });

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("FULLSCREEN_READY");
    let sent = h
        .tmux()
        .args(["send-keys", "-t", &pane, "Enter"])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{:?}", sent.stderr);
    h.wait_for("CACHE_READY");
    assert_eq!(tmux_field(&h, &pane, "#{pane_pipe}").unwrap(), "0");

    h.append_config("[tmux]\nvt_live = true");
    wait_until(Duration::from_secs(12), Duration::from_millis(25), || {
        if tmux_field(&h, &pane, "#{pane_pipe}")? != "1" {
            return Err("VT did not arm on the cached fullscreen pane".into());
        }
        let owner = tmux_field(&h, &target, "#{@aoe_vt_owner}")?;
        if owner.is_empty() {
            return Err("the fullscreen VT pipe has no recorded owner".into());
        }
        Ok(())
    });
    assert_eq!(tmux_field(&h, &target, "#{pane_id}").unwrap(), pane);
    assert_eq!(tmux_field(&h, &pane, "#{alternate_on}").unwrap(), "1");
}

#[test]
#[parallel]
fn stale_pending_vt_arm_is_fenced_after_disconnect() {
    require_tmux!();
    if !tmux_supports_pipe_output() {
        eprintln!("Skipping test: tmux 3.4+ required for an output-capable pipe");
        return;
    }

    let mut h = TuiTestHarness::new_in_tmp("stale_pending_vt_arm");
    // The output-only clipboard observer also sets pane_pipe.
    h.append_config("[tmux]\nclipboard = \"disabled\"");
    let gate = h.home_path().join("vt-arm-gate");
    std::fs::create_dir(&gate).unwrap();
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        "#!/bin/sh\nprintf 'VT-ORIGINAL\\n'\nexec sleep 120\n",
    )
    .unwrap();

    let project = h.project_path();
    h.run_cli_ok(&["add", project.to_str().unwrap(), "-t", "VT Fence"]);
    let app = app_dir_in(h.home_path());
    let rows: Vec<agent_of_empires::session::Instance> =
        serde_json::from_slice(&std::fs::read(app.join("profiles/default/sessions.json")).unwrap())
            .unwrap();
    let row = rows.iter().find(|row| row.title == "VT Fence").unwrap();
    let session = agent_of_empires::tmux::Session::generate_name(&row.id, &row.title);
    let target = format!("={session}:^.0");

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("VT Fence");
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", Duration::from_secs(10));
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        gate.join("attempt-1-held")
            .exists()
            .then_some(())
            .ok_or("first VT arm is not held".into())
    });
    assert_eq!(
        std::fs::read_to_string(gate.join("attempt-1-target")).unwrap(),
        session,
        "the gate held an unrelated preview target"
    );
    assert_eq!(tmux_field(&h, &target, "#{pane_pipe}").unwrap(), "0");
    let pane_id = tmux_field(&h, &target, "#{pane_id}").unwrap();
    let original_pid = tmux_field(&h, &target, "#{pane_pid}").unwrap();

    h.run_cli_ok(&["serve", "--stop"]);
    h.wait_for_timeout("Not responding", Duration::from_secs(10));
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        (std::fs::read_to_string(h.home_path().join("runtime-state"))
            .ok()
            .as_deref()
            == Some("busy"))
        .then_some(())
        .ok_or("runtime authority is not revoked".into())
    });

    let replacement = "/bin/sh -c 'printf \"VT-REPLACED\\n\"; exec sleep 120'";
    let output = h
        .tmux()
        .args(["respawn-pane", "-k", "-t", &pane_id, replacement])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "respawn-pane failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let current_id = tmux_field(&h, &target, "#{pane_id}")?;
        let current_pid = tmux_field(&h, &target, "#{pane_pid}")?;
        let content =
            crate::live_send_paste_e2e::capture(&h.home_path().join("tmux.sock"), &session);
        (current_id == pane_id && current_pid != original_pid && content.contains("VT-REPLACED"))
            .then_some(())
            .ok_or("replacement process is not established in the original pane".into())
    });

    std::fs::write(gate.join("attempt-1-release"), b"release").unwrap();
    let first = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        arm_result(&gate, 1)
    });
    assert_eq!(
        first, "none",
        "revoked pending arm installed a VT output channel"
    );
    assert_eq!(tmux_field(&h, &target, "#{pane_pipe}").unwrap(), "0");
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        gate.join("attempt-1-settled")
            .exists()
            .then_some(())
            .ok_or("revoked pending arm did not settle".into())
    });
    assert!(
        !gate.join("attempt-2-target").exists(),
        "VT rearmed before explicit reconnect"
    );

    h.send_keys("r");
    h.wait_for_runtime_ready();
    h.wait_for_absent("Not responding", Duration::from_secs(10));
    let second = wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        arm_result(&gate, 2)
    });
    let owner = second
        .strip_prefix("output ")
        .unwrap_or_else(|| panic!("explicit reconnect did not acquire output: {second}"));
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let pipe = tmux_field(&h, &target, "#{pane_pipe}")?;
        let installed_owner = tmux_field(&h, &target, "#{@aoe_vt_pipe_owner}")?;
        let adopted = std::fs::read_to_string(gate.join("adopted-owner")).ok();
        (adopted.as_deref() == Some(owner) && pipe != "0" && installed_owner == owner)
            .then_some(())
            .ok_or("reconnected VT output pipe is not installed and adopted".into())
    });
    assert_eq!(tmux_field(&h, &target, "#{pane_id}").unwrap(), pane_id);
    assert_ne!(
        tmux_field(&h, &target, "#{pane_pid}").unwrap(),
        original_pid
    );

    h.run_cli_ok(&["serve", "--stop"]);
    h.wait_for_timeout("Not responding", Duration::from_secs(10));
    let tty = tmux_field(&h, &target, "#{pane_tty}").unwrap();
    let mut output = std::fs::OpenOptions::new().write(true).open(tty).unwrap();
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        if tmux_field(&h, &target, "#{pane_pipe}")? == "0" {
            return Ok(());
        }
        // Older tmux notices that the output forwarder exited on subsequent pane output.
        output
            .write_all(b"VT-TEARDOWN-PROBE\n")
            .map_err(|error| error.to_string())?;
        Err("active VT output pipe survived revocation".into())
    });
}
