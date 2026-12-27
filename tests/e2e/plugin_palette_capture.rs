use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{require_node, require_tmux, TuiTestHarness};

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

#[test]
#[parallel]
fn tui_palette_screenshot_capture() {
    require_tmux!();
    require_node!();
    let mut h = TuiTestHarness::new_in_tmp("plugin_palette_capture");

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
    h.add_session(&[project.to_str().unwrap(), "-t", "palette-capture"]);
    let enabled = h.run_cli(&["plugin", "enable", "acme.palette"]);
    assert!(
        enabled.status.success(),
        "plugin enable failed: {}",
        String::from_utf8_lossy(&enabled.stderr)
    );

    h.spawn_tui();
    h.wait_for_ready();

    h.send_keys("C-k");
    h.wait_for("Commands");

    // Screenshot capture is opt-in: CI runs this test without the env var,
    // so return early instead of writing files.
    let Ok(base) = std::env::var("AOE_PALETTE_SCREEN_OUT") else {
        return;
    };
    let screen1 = h.capture_screen();
    std::fs::write(format!("{base}1"), screen1).unwrap();

    h.type_text("Refresh");
    h.wait_for_timeout("Refresh", Duration::from_secs(10));

    let screen2 = h.capture_screen();
    std::fs::write(format!("{base}2"), screen2).unwrap();

    h.send_keys("Enter");
    h.wait_for_timeout("PLUG", Duration::from_secs(30));

    let marker_path = h.home_path().join("plugin-palette-invoke-marker");
    let timeout = Duration::from_secs(30);
    let deadline = Instant::now() + timeout;
    loop {
        if std::fs::exists(&marker_path).unwrap_or(false) {
            break;
        }
        if Instant::now() > deadline {
            panic!("Timeout waiting for plugin command invoke marker");
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let screen3 = h.capture_screen();
    std::fs::write(format!("{base}3"), screen3).unwrap();
}
