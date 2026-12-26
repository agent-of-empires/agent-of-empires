//! The Home command palette lists an action-less plugin command and runs it in
//! the selected session through the daemon's invoke route.

use std::path::Path;
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{require_node, require_tmux, TuiTestHarness};

/// Pushes a row badge on every session (so the TUI has applied a plugin UI
/// snapshot, which also carries the command list) and writes a marker when
/// `plugin.command.invoke` arrives.
const WORKER_JS: &str = r#"
const readline = require('readline');
const fs = require('fs');
const path = require('path');
let nextId = 0;
const send = (method, params) => {
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: ++nextId, method, params }) + '\n');
};
const marker = path.join(process.env.HOME || '.', 'plugin-palette-invoke-marker');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let m;
  try { m = JSON.parse(line); } catch { return; }
  if (m.method === 'plugin.command.invoke') {
    fs.writeFileSync(marker, JSON.stringify(m.params || {}));
    return;
  }
  if (m.id !== undefined && m.result && Array.isArray(m.result.sessions)) {
    for (const s of m.result.sessions) {
      send('ui.state.set', {
        slot: 'row-badge',
        id: 'palette',
        session_id: s.id,
        payload: { text: 'PLUG' },
      });
    }
  }
});
setInterval(() => send('sessions.list', {}), 300);
"#;

fn manifest(worker_rel: &str) -> String {
    format!(
        r#"
id = "acme.palette"
name = "Palette Test"
version = "0.1.0"
api_version = 8
capabilities = ["runtime.worker", "session.read"]

[[commands]]
id = "refresh"
title = "Refresh"

[[ui]]
slot = "row-badge"
id = "palette"

[runtime]
kind = "command"
system = true
command = ["node", "{worker_rel}"]
"#
    )
}

fn wait_until_file_contains(file: &Path, needle: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if std::fs::read_to_string(file).is_ok_and(|c| c.contains(needle)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{} never contained {needle:?}. current: {:?}",
            file.display(),
            std::fs::read_to_string(file).ok(),
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[parallel]
fn tui_palette_runs_a_plugin_command_in_the_selected_session() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_in_tmp("plugin_palette");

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

    h.start_daemon();
    let project = h.project_path();
    let session_id = h.add_session(&[project.to_str().unwrap(), "-t", "palette-target"]);
    let enabled = h.run_cli(&["plugin", "enable", "acme.palette"]);
    assert!(
        enabled.status.success(),
        "plugin enable failed: {}",
        String::from_utf8_lossy(&enabled.stderr)
    );

    h.spawn_tui();
    h.wait_for_ready();
    h.wait_for_timeout("PLUG", Duration::from_secs(30));
    h.send_keys("C-k");
    h.wait_for("Commands");
    h.type_text("Refresh");
    h.wait_for("Refresh");
    h.send_keys("Enter");

    let marker = h.home_path().join("plugin-palette-invoke-marker");
    wait_until_file_contains(
        &marker,
        "plugin.acme.palette.refresh",
        Duration::from_secs(20),
    );
    let params: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&marker).unwrap()).unwrap();
    assert_eq!(params["command"], "plugin.acme.palette.refresh");
    assert_eq!(params["session_id"], session_id);
}
