//! The TUI runs plugin commands against a live daemon's plugin worker (#2528):
//! an `open-ui-link` chord opens the badge href (via `AOE_OPEN_URL_TO`), and
//! an action-less chord reaches the worker as `plugin.command.invoke`. A
//! plugin-supplied relative href (#4089) resolves against the daemon's own base
//! URL since the TUI has no browser origin of its own.

use std::path::Path;
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{require_node, require_tmux, TuiTestHarness};

/// Pushes an absolute- and a relative-href `detail-badge` per session and
/// writes a marker on `plugin.command.invoke`.
const WORKER_JS: &str = r#"
const readline = require('readline');
const fs = require('fs');
const path = require('path');
let nextId = 0;
const send = (method, params) => {
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: ++nextId, method, params }) + '\n');
};
const marker = path.join(process.env.HOME || '.', 'plugin-invoke-marker');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let m;
  try { m = JSON.parse(line); } catch { return; }
  if (m.method === 'plugin.command.invoke') {
    fs.writeFileSync(marker, JSON.stringify(m.params || {}));
    return;
  }
  // A sessions.list response: push PR badges for each session.
  if (m.result && Array.isArray(m.result.sessions)) {
    for (const s of m.result.sessions) {
      send('ui.state.set', {
        slot: 'detail-badge',
        id: 'pr',
        session_id: s.id,
        payload: { text: 'PR', href: 'https://example.com/pr/open' },
      });
      send('ui.state.set', {
        slot: 'detail-badge',
        id: 'pr-relative',
        session_id: s.id,
        payload: { text: 'PR (relative)', href: '/session/' + s.id },
      });
    }
  }
});
setInterval(() => send('sessions.list', {}), 300);
"#;

fn manifest(worker_rel: &str) -> String {
    format!(
        r#"
id = "acme.gh"
name = "GH Test"
version = "0.1.0"
api_version = 8
capabilities = ["runtime.worker", "session.read", "browser_open"]

[[commands]]
id = "open_pr"
title = "Open PR"
[commands.action]
kind = "open-ui-link"
slot = "detail-badge"
id = "pr"

[[commands]]
id = "open_pr_relative"
title = "Open PR (relative)"
[commands.action]
kind = "open-ui-link"
slot = "detail-badge"
id = "pr-relative"

[[commands]]
id = "refresh"
title = "Refresh"

[[keybinds]]
command = "open_pr"
key = "Ctrl+G"

[[keybinds]]
command = "open_pr_relative"
key = "Ctrl+Y"

[[keybinds]]
command = "refresh"
key = "Ctrl+B"

[[ui]]
slot = "detail-badge"
id = "pr"

[[ui]]
slot = "detail-badge"
id = "pr-relative"

[runtime]
kind = "command"
system = true
command = ["node", "{worker_rel}"]
"#
    )
}

/// Resend `chord` until `file` contains `needle`; the plugin UI snapshot may
/// not have reached the TUI on the first press.
fn resend_until_file_contains(h: &TuiTestHarness, chord: &str, file: &Path, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        h.send_keys(chord);
        std::thread::sleep(Duration::from_millis(500));
        if std::fs::read_to_string(file).is_ok_and(|c| c.contains(needle)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "after resending {chord}, {} never contained {needle:?}. current: {:?}",
            file.display(),
            std::fs::read_to_string(file).ok(),
        );
    }
}

#[test]
#[parallel]
fn tui_home_executes_plugin_commands_with_live_daemon() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_in_tmp("plugin_command_executor");

    let src = h.home_path().join("src-plugin");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("worker.js"), WORKER_JS).unwrap();
    std::fs::write(src.join("aoe-plugin.toml"), manifest("worker.js")).unwrap();
    let installed = h.run_cli(&["plugin", "install", src.to_str().unwrap(), "--yes"]);
    assert!(
        installed.status.success(),
        "plugin install failed: {}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let opened = h.home_path().join("opened-urls.txt");
    h.set_env("AOE_OPEN_URL_TO", opened.to_str().unwrap());
    let port = h.start_daemon();
    let project = h.project_path();
    let session_id = h.add_session(&[project.to_str().unwrap(), "-t", "plugin-exec"]);
    let enabled = h.run_cli(&["plugin", "enable", "acme.gh"]);
    assert!(
        enabled.status.success(),
        "plugin enable failed: {}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    h.spawn_tui();
    h.wait_for_ready();
    h.wait_for("plugin-exec");

    resend_until_file_contains(&h, "C-g", &opened, "https://example.com/pr/open");

    // A relative href has no meaning to a browser launcher on its own (#4089):
    // it must resolve against the daemon's own base URL before it reaches
    // `open_url`.
    resend_until_file_contains(
        &h,
        "C-y",
        &opened,
        &format!("http://127.0.0.1:{port}/session/{session_id}\n"),
    );

    // `refresh` (C-b) reaches the worker as `plugin.command.invoke`.
    resend_until_file_contains(
        &h,
        "C-b",
        &h.home_path().join("plugin-invoke-marker"),
        "plugin.acme.gh.refresh",
    );
}
