//! e2e coverage for moving keystrokes between the agent pane and its paired terminal, with
//! the live-mode leader `t` and with a click in either half of the split. Only an e2e proves which tmux pane the
//! typed bytes land in.

use serial_test::parallel;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::harness::{require_tmux, wait_until, TuiTestHarness};
use crate::live_send_paste_e2e::{capture, write_live_send_config};

fn session_with_prefix(socket: &std::path::Path, prefix: &str) -> Option<String> {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .expect("tmux list-sessions");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find(|name| name.starts_with(prefix))
        .map(String::from)
}

fn wait_for_pane_text(socket: &std::path::Path, prefix: &str, text: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(session) = session_with_prefix(socket, prefix) {
            let pane = capture(socket, &session);
            if pane.contains(text) {
                return pane;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{text:?} never reached a {prefix}* pane"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_live_target(h: &TuiTestHarness, terminal: bool) {
    wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        let screen = h.capture_screen();
        let footer = screen.lines().last().unwrap_or_default();
        if footer.contains("LIVE")
            && footer.contains("Swappy")
            && footer.contains("(terminal)") == terminal
        {
            Ok(())
        } else {
            Err(format!(
                "waiting for the acknowledged Swappy live target (terminal={terminal}):\n{screen}"
            ))
        }
    });
}

#[test]
#[parallel]
fn test_leader_t_moves_live_keys_between_agent_and_terminal() {
    require_tmux!();
    swap_round_trip(false);
}

fn swap_round_trip(split: bool) {
    let mut h = TuiTestHarness::new(if split {
        "live_terminal_swap_split"
    } else {
        "live_terminal_swap"
    });
    write_live_send_config(&h);
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        "#!/bin/sh\nstty -echo -icanon min 1 time 0 2>/dev/null\nexec cat -v\n",
    )
    .expect("write cat stub");

    let project = h.project_path();
    let add = h.run_cli(&["add", project.to_str().unwrap(), "-t", "Swappy"]);
    assert!(
        add.status.success(),
        "aoe add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    h.spawn_tui();
    h.wait_for("Swappy");
    if split {
        h.send_keys("|");
    }
    h.send_keys("Enter");
    wait_for_live_target(&h, false);
    let socket = h.home_path().join("tmux.sock");

    h.send_keys("C-b");
    h.send_keys("t");
    wait_for_live_target(&h, true);
    h.send_keys("echo SHELL_SIDE");
    h.send_keys("Enter");
    wait_for_pane_text(&socket, "aoe_dev_term_", "SHELL_SIDE");

    h.send_keys("C-b");
    h.send_keys("t");
    wait_for_live_target(&h, false);
    h.send_keys("AGENT_SIDE");
    let agent = wait_for_pane_text(&socket, "aoe_dev_Swappy", "AGENT_SIDE");
    assert!(
        !agent.contains("SHELL_SIDE"),
        "shell keystrokes must not reach the agent pane:\n{agent}"
    );
    let terminal = wait_for_pane_text(&socket, "aoe_dev_term_", "SHELL_SIDE");
    assert!(
        !terminal.contains("AGENT_SIDE"),
        "acknowledged agent keystrokes must not reach the terminal pane:\n{terminal}"
    );
    let screen = h.capture_screen();
    let footer = screen.lines().last().unwrap_or_default();
    assert!(
        footer.contains("LIVE") && footer.contains("Swappy") && !footer.contains("(terminal)"),
        "swapping must retain the acknowledged live agent target:\n{screen}"
    );
    if split {
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            let screen = h.capture_screen();
            if screen.contains("SHELL_SIDE") && screen.contains("AGENT_SIDE") {
                Ok(())
            } else {
                Err(format!("split must show both panes:\n{screen}"))
            }
        });
    }
}

/// Each half gets only what was typed after its click, even before live mode shows, and the
/// click itself reaches a mouse app only once its pane has the keys.
#[test]
#[parallel]
fn a_click_in_either_split_half_moves_the_keys_there() {
    require_tmux!();
    let mut h = TuiTestHarness::new("split_click_focus");
    write_live_send_config(&h);
    let bin = h.install_path_command("fake-agent");
    // A full-screen app with mouse tracking, which prints every byte it gets.
    crate::harness::write_executable(
        &bin.join("fake-agent"),
        "#!/bin/sh\nstty -echo -icanon min 1 time 0\nprintf '\\033[?1049h\\033[?1000h\\033[?1006hagent-ready'\nexec cat -v\n",
    );
    let project = h.project_path();
    h.add_session(&[project.to_str().unwrap(), "-t", "Swappy", "--launch"]);
    h.spawn_tui();
    h.wait_for_runtime_ready();
    h.wait_for("agent-ready");
    let socket = h.home_path().join("tmux.sock");
    h.send_keys("|");
    h.send_keys("Enter");
    wait_for_live_target(&h, false);
    h.send_keys("C-b");
    h.send_keys("t");
    wait_for_live_target(&h, true);
    h.send_keys("C-q");
    h.wait_for_absent("LIVE \u{2192}", Duration::from_secs(10));

    let screen = h.capture_screen();
    let (divider, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(" Terminal \u{2500}"))
        .unwrap_or_else(|| panic!("no split in\n{screen}"));
    let col = line[..line.find(" Terminal ").unwrap()].chars().count() as u16 + 10;
    let (agent_row, shell_row) = (divider as u16 - 2, divider as u16 + 4);

    h.send_mouse_click(0, col, agent_row);
    h.type_text("quick AGENT_SIDE");
    wait_for_live_target(&h, false);
    h.send_keys("Escape");
    let agent = wait_for_pane_text(&socket, "aoe_dev_Swappy", "AGENT_SIDE^[");
    assert!(agent.contains("quick AGENT_SIDE"), "{agent}");
    assert!(
        !agent.contains("[<0;"),
        "the focusing click leaked:\n{agent}"
    );

    h.send_mouse_click(0, col, shell_row);
    h.type_text("echo SHELL_SIDE");
    wait_for_live_target(&h, true);
    let shell = wait_for_pane_text(&socket, "aoe_dev_term_", "echo SHELL_SIDE");
    assert!(!shell.contains("AGENT_SIDE"), "{shell}");

    h.send_mouse_click(0, col, agent_row);
    wait_for_live_target(&h, false);
    let session = session_with_prefix(&socket, "aoe_dev_Swappy").expect("agent session");
    // Clicks are forwarded once the focused pane's first capture is in.
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        h.send_mouse_click(0, col, agent_row);
        let agent = capture(&socket, &session);
        assert!(!agent.contains("SHELL_SIDE"), "{agent}");
        agent
            .contains("[<0;")
            .then_some(())
            .ok_or_else(|| format!("no click reached the focused agent:\n{agent}"))
    });

    h.send_keys("C-q");
    h.wait_for_absent("LIVE \u{2192}", Duration::from_secs(10));
}
