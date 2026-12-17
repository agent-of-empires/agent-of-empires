//! Live send must reach existing agent panes with an unclassified status or a
//! visible agent error. Launch before activating the row so the test cannot
//! accidentally exercise the already allowed `Starting` path.

use serial_test::parallel;
use std::{fs, time::Duration};

use crate::harness::{
    app_dir_in, install_path_preserving_test_shell, require_tmux, wait_until, write_executable,
    TuiTestHarness,
};

/// Route activation into live-send and make `quiet` the only launchable agent,
/// so the created session takes the unclassified-status path.
fn write_unclassified_config(h: &TuiTestHarness, agent: &std::path::Path) {
    let config_dir = app_dir_in(h.home_path());
    let config_content = format!(
        r#"[updates]
update_check_mode = "off"

[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
last_seen_version = "{version}"
has_acknowledged_agent_hooks = true

[session]
default_attach_mode = "live_send"
default_tool = "quiet"
custom_agents = {{ quiet = {agent:?} }}

{systemd_off}"#,
        version = env!("CARGO_PKG_VERSION"),
        agent = agent.to_str().expect("agent stub path"),
        systemd_off = crate::harness::SYSTEMD_OFF,
    );
    std::fs::write(config_dir.join("config.toml"), config_content).expect("write config");
}

fn wait_for_persisted_status(h: &TuiTestHarness, title: &str, expected: &str) {
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let sessions = h.try_read_sessions();
        let status = sessions
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["title"].as_str() == Some(title)))
            .and_then(|row| row["status"].as_str());
        (status == Some(expected))
            .then_some(())
            .ok_or_else(|| format!("{title:?} has persisted status {status:?}, want {expected:?}"))
    });
}

/// An unclassified pane must still take live input, and must take it exactly
/// once: a retry that duplicated the keystrokes would show up as a doubled
/// marker in the pane, which is the failure mode that makes a "works on my
/// machine" fix dangerous.
#[test]
#[parallel]
fn live_send_attaches_a_pane_whose_status_is_unclassified() {
    require_tmux!();

    // `new_in_tmp` keeps the home under `/tmp`: this test lets the CLI autostart
    // a daemon, and its unix socket path overflows Darwin's 104-byte `sun_path`
    // when the home sits under `/var/folders/.../TmpDir`.
    let mut h = TuiTestHarness::new_in_tmp("live_send_unknown_status");

    // Stand in for an agent whose TUI the detector cannot read yet: it echoes
    // what it receives and never enables bracketed paste, so the marker text
    // lands verbatim and can be counted. The file name shares no word with the
    // tool name, so echoing the marker cannot make the pane look like the agent
    // and flip the status away from `Unknown`.
    let agent = h.home_path().join("agent-stub.sh");
    crate::harness::write_executable(
        &agent,
        "#!/bin/sh\nstty -echo -icanon min 1 time 0 2>/dev/null\nexec cat -v\n",
    );
    write_unclassified_config(&h, &agent);

    let project = h.project_path();
    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "Unclassified",
        "--tool",
        "quiet",
        "--launch",
    ]);
    assert!(
        add.status.success(),
        "aoe add failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr),
    );

    wait_for_persisted_status(&h, "Unclassified", "unknown");

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("Unclassified");
    h.send_keys("Enter");

    // Entry only completes once the receipt's snapshot satisfies the gate; a
    // refusal paints "Live send failed" over the home view instead.
    h.wait_for_timeout("LIVE", Duration::from_secs(10));
    h.assert_screen_not_contains("Live send failed");
    h.assert_screen_not_contains("no longer matches");

    let socket = h.home_path().join("tmux.sock");
    let session = crate::live_send_paste_e2e::agent_session_on(&socket);

    h.type_text("LIVE_SEND_OK");
    h.send_keys("Enter");

    let pane = wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let pane = crate::live_send_paste_e2e::capture(&socket, &session);
        if pane.contains("LIVE_SEND_OK") {
            Ok(pane)
        } else {
            Err(format!("marker never reached the agent pane:\n{pane}"))
        }
    });
    assert_eq!(
        pane.matches("LIVE_SEND_OK").count(),
        1,
        "live input must reach an unclassified pane exactly once:\n{pane}"
    );
}

fn pane_identity(h: &TuiTestHarness, session: &str) -> String {
    let output = h
        .tmux()
        .args([
            "display-message",
            "-p",
            "-t",
            session,
            "#{pane_id} #{pane_pid}",
        ])
        .output()
        .expect("query agent pane identity");
    assert!(
        output.status.success(),
        "could not query the agent pane: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("agent pane identity")
}

#[test]
#[parallel]
fn live_send_attaches_to_live_error_pane() {
    require_tmux!();

    const TITLE: &str = "Offline probe";
    const BANNER: &str = "Offline request failed";
    const MARKER: &str = "E2E_AGENT_INPUT_OK";
    const FENCE: &str = "E2E_AGENT_INPUT_END";
    const OTHER: &str = "OTHER_PANE_NOT_THE_AGENT";

    let mut h = TuiTestHarness::new_in_tmp("live_error_pane");
    let bin = h.install_path_command("omp");
    install_path_preserving_test_shell(&mut h, &bin);
    // Disable tty echo so only the agent process can acknowledge input. The
    // exec preserves the recorded launch PID and leaves a non-shell reader.
    write_executable(
        &bin.join("omp"),
        &format!(
            r#"#!/bin/sh
stty -echo icanon icrnl || exit 1
printf '%s\n' "$$" >> "$HOME/omp-launches"
printf '%s\n' '--------------------' ' {BANNER}' \
    ' Dismissed when you send your next message.' '--------------------' '' ' pi > model' '╰─'
exec cat -v
"#
        ),
    );
    h.append_config(
        r#"[session]
default_attach_mode = "live_send"
default_tool = "offline-probe"
custom_agents = { offline-probe = "omp" }
agent_detect_as = { offline-probe = "omp" }"#,
    );
    let project = h.project_path();
    let id = h.add_session(&[project.to_str().unwrap(), "-t", TITLE, "--launch"]);
    let session = agent_of_empires::tmux::Session::generate_name(&id, TITLE);
    wait_for_persisted_status(&h, TITLE, "error");
    let original_pane = pane_identity(&h, &session);
    let agent = original_pane.split_whitespace().next().unwrap();
    let launch_log = h.home_path().join("omp-launches");
    let launch = fs::read_to_string(&launch_log).expect("read agent launch PID");
    assert_eq!(
        launch.lines().count(),
        1,
        "expected one pre-launch: {launch}"
    );

    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for_timeout(&format!("✕ {TITLE}"), Duration::from_secs(10));
    h.wait_for_timeout(BANNER, Duration::from_secs(10));
    h.send_keys("Enter");
    h.wait_for_timeout("LIVE", Duration::from_secs(10));

    // Both panes remain alive. The new first pane would win a capture by session name.
    let split = h
        .tmux()
        .args([
            "split-window",
            "-b",
            "-h",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            agent,
        ])
        .arg(format!("printf '%s\\n' '{OTHER}'; exec cat"))
        .output()
        .expect("split the agent window");
    assert!(
        split.status.success(),
        "{}",
        String::from_utf8_lossy(&split.stderr)
    );
    let other = String::from_utf8(split.stdout).unwrap();
    let other = other.trim();
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        h.capture_session_screen(other)
            .contains(OTHER)
            .then_some(())
            .ok_or_else(|| "the other pane has not printed its marker".to_owned())
    });

    h.type_text(MARKER);
    h.send_keys("Enter");
    // The following line crosses the same ordered input path, so capture
    // after it rather than counting on the first echo of the marker.
    h.type_text(FENCE);
    h.send_keys("Enter");
    let pane = wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let pane = h.capture_session_screen(agent);
        if pane.lines().any(|line| line.trim_end() == FENCE) {
            Ok(pane)
        } else {
            Err(format!("agent did not echo the input fence:\n{pane}"))
        }
    });
    assert!(pane.lines().any(|line| line.trim_end() == MARKER), "{pane}");
    assert_eq!(pane.matches(MARKER).count(), 1, "{pane}");
    assert!(pane.contains(BANNER), "agent error disappeared:\n{pane}");
    h.wait_for_timeout(FENCE, Duration::from_secs(10));
    let preview = h.capture_screen();
    assert!(
        preview.contains(BANNER) && !preview.contains(OTHER),
        "{preview}"
    );
    let other_screen = h.capture_session_screen(other);
    assert!(other_screen.contains(OTHER) && !other_screen.contains(MARKER));
    assert_eq!(pane_identity(&h, agent), original_pane);
    assert_eq!(
        fs::read_to_string(launch_log).expect("read agent launch PID"),
        launch,
        "live input must not relaunch the agent"
    );

    // Move the agent away from the first window, which passive preview can resize on exit.
    let tmux_ok = |args: &[&str]| {
        let output = h.tmux().args(args).output().expect("tmux command");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let policy = |pane| tmux_ok(&["show-options", "-wv", "-t", pane, "window-size"]);
    let manual_size = |pane| {
        tmux_ok(&["resize-window", "-t", pane, "-x", "90", "-y", "30"]);
        assert_eq!(policy(pane), "manual");
    };
    let target = format!("={session}:");
    tmux_ok(&["break-pane", "-d", "-s", agent, "-t", &target]);
    let unrelated = tmux_ok(&[
        "new-window",
        "-t",
        &target,
        "-P",
        "-F",
        "#{pane_id}",
        "exec cat",
    ]);
    manual_size(&unrelated);
    let width = tmux_ok(&["display-message", "-p", "-t", agent, "#{window_width}"]);
    h.resize_window(160, 42);
    wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let observed = tmux_ok(&["display-message", "-p", "-t", agent, "#{window_width}"]);
        (observed != width && policy(agent) == "manual")
            .then_some(())
            .ok_or_else(|| format!("Live Send did not resize the moved agent: {observed}"))
    });
    h.send_keys("C-q");
    h.wait_for_absent("LIVE", Duration::from_secs(10));
    wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        let observed = policy(agent);
        (observed == "latest")
            .then_some(())
            .ok_or_else(|| format!("exited Live Send with agent sizing still {observed}"))
    });
    assert_eq!(
        policy(&unrelated),
        "manual",
        "exit touched the unrelated window"
    );

    // The status comes from the first pane. Wait until the other pane's is published, so
    // that the next error can only come from the agent back in front.
    h.wait_for_absent(&format!("✕ {TITLE}"), Duration::from_secs(10));
    tmux_ok(&["swap-window", "-d", "-s", agent, "-t", other]);
    tmux_ok(&["select-window", "-t", agent]);
    wait_for_persisted_status(&h, TITLE, "error");
    h.wait_for_timeout(&format!("✕ {TITLE}"), Duration::from_secs(10));
    manual_size(agent);
    let resume = h.terminal_resume_sequence();
    h.send_keys_unfenced("Tab");
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        let clients = tmux_ok(&["list-clients", "-F", "#{client_session} #{pane_id}"]);
        clients
            .lines()
            .any(|line| line.split_once(' ') == Some((session.as_str(), agent)))
            .then_some(())
            .ok_or_else(|| format!("no client attached to agent {agent}: {clients:?}"))
    });
    assert_eq!(
        policy(agent),
        "latest",
        "native attach left the agent cramped"
    );
    assert_eq!(
        policy(&unrelated),
        "manual",
        "attach touched the unrelated window"
    );
    h.send_keys_unfenced("C-b");
    h.send_keys_unfenced("d");
    h.wait_for_terminal_resume(resume);
    h.send_keys("Enter");
    h.wait_for_timeout("Pinned", Duration::from_secs(10));

    // Same pane ID, same live session, but no agent. Live mode must end without
    // requiring the user to type a probe into what is now a shell.
    let respawn = h
        .tmux()
        .args(["respawn-pane", "-k", "-t", agent, "sh"])
        .output()
        .expect("replace the pinned agent with a shell");
    assert!(
        respawn.status.success(),
        "{}",
        String::from_utf8_lossy(&respawn.stderr)
    );
    h.wait_for_timeout("Live mode ended", Duration::from_secs(10));
    let screen = h.capture_screen();
    assert!(
        screen.contains("original pane") && !screen.contains("LIVE"),
        "{screen}"
    );
    assert!(h.capture_session_screen(other).contains(OTHER));
}
