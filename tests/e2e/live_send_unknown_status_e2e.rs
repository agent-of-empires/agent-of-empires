//! Live send must reach existing agent panes with an unclassified status or a
//! visible agent error. Launch before activating the row so the test cannot
//! accidentally exercise the already allowed `Starting` path.

use serial_test::parallel;
use std::{fs, time::Duration};

use crate::harness::{
    install_path_preserving_test_shell, require_tmux, wait_until, write_executable, TuiTestHarness,
};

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

const RESTORED_SHELL_TITLE: &str = "Restored Shell Fixture";

fn restored_shell_tmux(h: &TuiTestHarness, args: &[&str]) -> String {
    let output = h.tmux().args(args).output().expect("tmux command");
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn restore_shell_fixture(
    h: &mut TuiTestHarness,
    prefixed: bool,
    pane_index: &str,
) -> (String, String, String, std::path::PathBuf) {
    use self::restored_shell_tmux as tmux;
    h.stop_daemon_on_drop();
    h.remove_env("OPENCODE_DB");
    let (tool, executable) = if prefixed {
        ("restore-fixture", "opencode")
    } else {
        ("omp", "omp")
    };
    let bin = h.install_path_command(executable);
    install_path_preserving_test_shell(h, &bin);
    write_executable(
        &bin.join(executable),
        r#"#!/bin/sh
stty -echo icanon icrnl || exit 1
printf '%s|%s|%s|%s\n' "$$" "${OPENCODE_DB-}" "$#" "${1-}" >> "$HOME/launches"
printf '%s\n' ' pi > model' '╰─' 'ask anything'
exec cat -v
"#,
    );
    h.append_config("[session]\ndefault_attach_mode = \"live_send\"");
    if prefixed {
        let source = h.home_path().join("restore-plugin");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("aoe-plugin.toml"),
            r#"id = "test.restored"
name = "Restored Shell Fixture"
version = "1.0.0"
api_version = 21

[[agent_integrations]]
tool = "restore-fixture"
command = "opencode"
"#,
        )
        .unwrap();
        h.run_cli_ok(&["plugin", "install", source.to_str().unwrap(), "--yes"]);
    }
    let project = h.project_path();
    let id = h.add_session(&[
        project.to_str().unwrap(),
        "-t",
        RESTORED_SHELL_TITLE,
        "--tool",
        tool,
        "--launch",
    ]);
    let name = agent_of_empires::tmux::Session::generate_name(&id, RESTORED_SHELL_TITLE);
    let target = format!("={name}:");
    assert_eq!(
        tmux(
            h,
            &["display-message", "-p", "-t", &target, "#{pane_index}"]
        ),
        "0"
    );
    let launch_log = h.home_path().join("launches");
    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        fs::read_to_string(&launch_log).map_err(|error| error.to_string())
    });
    tmux(h, &["set-option", "-s", "exit-empty", "off"]);
    tmux(h, &["set-option", "-g", "history-limit", "200"]);
    tmux(
        h,
        &["set-window-option", "-g", "pane-base-index", pane_index],
    );
    tmux(h, &["kill-session", "-t", &target]);
    tmux(
        h,
        &["new-session", "-d", "-x", "80", "-y", "24", "-s", &name],
    );
    let pane = tmux(h, &["display-message", "-p", "-t", &target, "#{pane_id}"]);
    tmux(
        h,
        &[
            "send-keys",
            "-t",
            &pane,
            "-l",
            "printf '\\n%s %s %s\\n' Synthetic restored shell; i=0; while [ \"$i\" -lt 40 ]; do echo \"$i\"; i=$((i+1)); done; printf '%s %s\\n' Restoration complete",
        ],
    );
    tmux(h, &["send-keys", "-t", &pane, "Enter"]);
    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        tmux(h, &["capture-pane", "-p", "-t", &pane])
            .lines()
            .any(|line| line.trim() == "Restoration complete")
            .then_some(())
            .ok_or_else(|| "restored shell did not print its marker".to_owned())
    });
    assert_eq!(
        tmux(h, &["display-message", "-p", "-t", &pane, "#{pane_index}"]),
        pane_index
    );
    assert!(!tmux(h, &["capture-pane", "-p", "-t", &pane]).contains("Synthetic restored shell"));
    assert!(tmux(h, &["capture-pane", "-p", "-S", "-", "-t", &pane])
        .lines()
        .any(|line| line.trim_end() == "Synthetic restored shell"));
    if prefixed {
        // Model a stored override from before the plugin supplied the tool.
        h.run_cli_ok(&["serve", "--stop"]);
        let mut rows = h.read_sessions();
        assert_eq!(rows[0]["id"], id);
        assert_eq!(rows[0]["command"], executable);
        let db = h.home_path().join("fixture.db");
        rows[0]["command"] = format!("OPENCODE_DB={} {executable}", db.display()).into();
        rows[0]["extra_args"] = "--fixture-arg".into();
        fs::write(h.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
    }
    (id, target, pane, launch_log)
}

fn assert_restored_shell_recovery(
    name: &str,
    prefixed: bool,
    pane_index: &str,
    action: impl FnOnce(&mut TuiTestHarness, &str),
) {
    require_tmux!();
    let version = std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .unwrap();
    if !agent_of_empires::tmux::tmux_shell_move_version_supported(&String::from_utf8_lossy(
        &version.stdout,
    )) {
        eprintln!("Skipping automatic recovery: tmux 3.4 or newer required");
        return;
    }

    let mut h = TuiTestHarness::new_in_tmp(name);
    let (id, target, pane, launch_log) = restore_shell_fixture(&mut h, prefixed, pane_index);
    let identity = pane_identity(&h, &pane);
    action(&mut h, &id);
    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let screen = restored_shell_tmux(&h, &["capture-pane", "-p", "-t", &target]);
        screen
            .lines()
            .any(|line| line.trim_end() == RECOVERY_INPUT)
            .then_some(())
            .ok_or_else(|| format!("replacement agent did not receive input: {screen}"))
    });
    let launches = fs::read_to_string(&launch_log).unwrap();
    assert_eq!(launches.lines().count(), 2, "{launches}");
    if prefixed {
        let expected = format!(
            "{}|1|--fixture-arg",
            h.home_path().join("fixture.db").display()
        );
        let replacement = launches.lines().nth(1).unwrap().split_once('|').unwrap().1;
        assert_eq!(replacement, expected);
    }
    let aside = restored_shell_tmux(
        &h,
        &["display-message", "-p", "-t", &pane, "#{session_name}"],
    );
    assert!(aside.starts_with("restored-shell-"), "{aside}");
    assert_eq!(pane_identity(&h, &pane), identity);
    let preserved = restored_shell_tmux(&h, &["capture-pane", "-p", "-S", "-", "-t", &pane]);
    assert!(
        preserved.contains("Synthetic restored shell"),
        "{preserved}"
    );
    assert!(!preserved.contains(RECOVERY_INPUT), "{preserved}");
    assert_eq!(
        restored_shell_tmux(
            &h,
            &["display-message", "-p", "-t", &target, "#{pane_index}"]
        ),
        "0"
    );
    assert_ne!(pane_identity(&h, &target), identity);
}

const RECOVERY_INPUT: &str = "E2E_REPLACEMENT_AGENT_INPUT";

#[test]
#[parallel]
fn restored_tmux_shell_open_enters_live_send() {
    assert_restored_shell_recovery("restored_shell_open", true, "1", |h, _| {
        h.spawn_tui();
        h.wait_for_runtime_ready();
        h.wait_for_timeout(RESTORED_SHELL_TITLE, Duration::from_secs(10));
        h.send_keys("Enter");
        h.wait_for_timeout("LIVE", Duration::from_secs(10));
        h.type_text(RECOVERY_INPUT);
        h.send_keys("Enter");
    });
}

fn start_and_send(h: &mut TuiTestHarness, id: &str) {
    let started = h.run_cli_ok(&["session", "start", id]);
    let name = agent_of_empires::tmux::Session::generate_name(id, RESTORED_SHELL_TITLE);
    let replacement = pane_identity(h, &name);
    assert_eq!(
        restored_shell_tmux(h, &["display-message", "-p", "-t", &name, "#{@aoe_kind}"]),
        "agent",
        "{started}"
    );
    h.run_cli_ok(&["send", id, RECOVERY_INPUT]);
    assert_eq!(pane_identity(h, &name), replacement);
}

#[test]
#[parallel]
fn restored_tmux_shell_start_relaunches_once() {
    assert_restored_shell_recovery("restored_shell_start", false, "1", start_and_send);
}

#[test]
#[parallel]
fn restored_tmux_shell_prefixed_start_relaunches_pane_zero() {
    assert_restored_shell_recovery("restored_shell_prefixed_start", true, "0", start_and_send);
}

#[test]
#[parallel]
fn restored_tmux_shell_send_reaches_only_replacement_agent() {
    assert_restored_shell_recovery("restored_shell_send", true, "1", |h, id| {
        h.run_cli_ok(&["send", id, RECOVERY_INPUT]);
    });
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
default_tool = "offline-probe"
custom_agents = { offline-probe = "omp" }

[[agents.offline-probe.status_rules]]
status = "error"
contains = "Offline request failed""#,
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

    // The status comes from the first pane. Wait until the Daemon has read the other one,
    // so that the next error can only come from the agent back in front.
    wait_for_persisted_status(&h, TITLE, "unknown");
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
