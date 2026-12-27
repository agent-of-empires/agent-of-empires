//! The mouse in live mode, through the app's own event routing.

use serial_test::parallel;
use std::time::Duration;

use crate::harness::{require_tmux, write_executable, TuiTestHarness};

/// 1-indexed cell inside the leftmost `text`, as the mouse helpers take it. A title is in the
/// list and in the preview, and the list is on the left.
fn cell_of(h: &TuiTestHarness, text: &str) -> (u16, u16) {
    let screen = h.capture_screen();
    screen
        .lines()
        .enumerate()
        .filter_map(|(row, line)| {
            let col = line[..line.find(text)?].chars().count();
            Some((col as u16 + 2, row as u16 + 1))
        })
        .min()
        .unwrap_or_else(|| panic!("no {text:?} in\n{screen}"))
}

/// The Terminal row comes with the plugin pages, from another poll than the sessions, and moves
/// them down a row, so a position read before it points at another session.
fn wait_for_settled_list(h: &TuiTestHarness) {
    h.wait_for_runtime_ready();
    h.wait_for("\u{276f} Terminal");
}

#[test]
#[parallel]
fn clicks_enter_move_keep_and_leave_live_mode() {
    require_tmux!();
    const STARTUP: Duration = Duration::from_secs(30);
    let mut h = TuiTestHarness::new("live_clicks");
    let bin = h.install_path_command("fake-agent");
    write_executable(
        &bin.join("fake-agent"),
        "#!/bin/sh\necho agent-ready\nexec cat\n",
    );
    // The drag below copies, and must not reach the real clipboard.
    for command in ["wl-copy", "xclip", "xsel", "pbcopy"] {
        let bin = h.install_path_command(command);
        write_executable(&bin.join(command), "#!/bin/sh\ncat > /dev/null\n");
    }
    let project = h.project_path();
    for title in ["Alpha", "Beta"] {
        h.add_session(&[project.to_str().unwrap(), "-t", title]);
    }
    h.spawn_tui();
    wait_for_settled_list(&h);
    h.wait_for_timeout("Beta", STARTUP);

    let (col, row) = cell_of(&h, "Alpha");
    h.send_mouse_click(0, col, row);
    h.wait_for_timeout("LIVE \u{2192}  Alpha", STARTUP);
    h.wait_for_timeout("agent-ready", STARTUP);

    let (col, row) = cell_of(&h, "agent-ready");
    h.send_mouse_click(0, col, row);
    h.send_mouse_drag((col, row), (col + 6, row + 2));
    h.assert_screen_contains("LIVE \u{2192}  Alpha");
    h.send_keys("Escape");

    let (col, row) = cell_of(&h, "Beta");
    h.send_mouse_click(0, col, row);
    h.wait_for_timeout("LIVE \u{2192}  Beta", STARTUP);

    let (col, row) = cell_of(&h, " aoe ");
    h.send_mouse_click(0, col, row);
    h.wait_for_absent("LIVE \u{2192}", Duration::from_secs(10));
}

#[test]
#[parallel]
fn resting_on_a_row_previews_its_pane_until_a_key() {
    require_tmux!();
    const STARTUP: Duration = Duration::from_secs(30);
    let mut h = TuiTestHarness::new("hover_preview");
    let bin = h.install_path_command("fake-agent");
    write_executable(
        &bin.join("fake-agent"),
        "#!/bin/sh\necho \"pane-of-$(basename \"$PWD\")\"\nexec sleep 300\n",
    );
    for title in ["alpha", "beta"] {
        let dir = h.project_path().join(title);
        std::fs::create_dir_all(&dir).expect("create project");
        h.add_session(&[dir.to_str().unwrap(), "-t", title, "--launch"]);
    }
    h.spawn_tui();
    wait_for_settled_list(&h);
    h.wait_for_timeout("pane-of-", STARTUP);
    let other = if h.capture_screen().contains("pane-of-alpha") {
        "beta"
    } else {
        "alpha"
    };

    let (col, row) = cell_of(&h, other);
    h.send_mouse_move(col, row);
    h.wait_for_timeout(&format!("pane-of-{other}"), STARTUP);
    h.assert_screen_contains("pointer preview");
    h.assert_screen_not_contains("LIVE");

    let pane = cell_of(&h, &format!("pane-of-{other}"));
    h.send_keys("F9");
    h.wait_for_absent(&format!("pane-of-{other}"), Duration::from_secs(10));

    // A click on that preview brings the selected session back, but must not focus its pane:
    // the key after it is still Home's. The next click is on the pane itself.
    h.send_mouse_move(pane.0, pane.1);
    h.send_mouse_move(col, row);
    h.wait_for_timeout(&format!("pane-of-{other}"), STARTUP);
    h.send_mouse_click(0, pane.0, pane.1);
    h.assert_screen_not_contains(&format!("pane-of-{other}"));
    h.send_keys("?");
    h.wait_for("Keyboard Shortcuts");
    h.send_keys("Escape");
    h.wait_for_absent("Keyboard Shortcuts", Duration::from_secs(10));
    h.send_mouse_click(0, pane.0, pane.1);
    h.wait_for_timeout("LIVE \u{2192}", STARTUP);
}
