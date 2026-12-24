//! The TUI plugin manager: it names a refused daemon change once, and it
//! re-approves and uninstalls a local plugin.
//!
//! Compiled only under `web`: the sole bundled plugin is the `web`-gated
//! `aoe.web`.
#![cfg(feature = "web")]

use serial_test::parallel;

use crate::harness::{require_tmux, TuiTestHarness};

/// Open the plugin manager through the palette (palette-only, no chord).
fn open_manager(h: &TuiTestHarness) {
    h.wait_for(" aoe ");
    h.send_keys("C-k");
    h.wait_for("Commands");
    h.type_text("plugins");
    h.wait_for("Manage plugins");
    h.send_keys("Enter");
    h.wait_for(" Plugins ");
}

#[test]
#[parallel]
fn test_tui_web_toggle_does_not_replay_daemon_rejection() {
    require_tmux!();
    if !crate::serve::isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("web_toggle_no_replay");
    h.stop_daemon_on_drop();
    h.start_daemon_with(&["--read-only"]);
    h.spawn_tui();
    open_manager(&h);
    let config = crate::harness::app_dir_in(h.home_path()).join("config.toml");
    let before = std::fs::read(&config).unwrap();
    let error = h.run_cli_err(&["plugin", "disable", "aoe.web"]);
    assert!(error.contains("read-only"), "{error}");
    assert!(!error.contains("aoe serve --stop"), "{error}");
    assert_eq!(std::fs::read(&config).unwrap(), before);
    h.send_keys("Space");
    h.wait_for("read-only");
    h.assert_screen_not_contains("aoe serve --stop");
    assert_eq!(std::fs::read(config).unwrap(), before);
}

/// The full external-plugin loop the manager now owns: a locally installed
/// plugin whose manifest changed shows "needs approval"; `a` opens the
/// re-approval consent popup disclosing its capabilities, `y` re-grants; `x`
/// then uninstalls it behind a confirmation.
#[test]
#[parallel]
fn test_tui_manager_reapprove_and_uninstall_local_plugin() {
    require_tmux!();

    let mut h = TuiTestHarness::new("plugin_manager_lifecycle");

    // Install a local plugin, then grow its on-disk capability set so the
    // recorded grant no longer covers the manifest (needs re-approval).
    let src = h.home_path().join("src-plugin");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("aoe-plugin.toml"),
        r#"
id = "acme.tui"
name = "Tui Test"
version = "0.1.0"
api_version = 2
capabilities = ["net"]
"#,
    )
    .unwrap();
    let installed = h.run_cli(&["plugin", "install", src.to_str().unwrap(), "--yes"]);
    assert!(
        installed.status.success(),
        "local install failed: {}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let manifest = crate::harness::app_dir_in(h.home_path())
        .join("plugins")
        .join("acme.tui")
        .join("aoe-plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "capabilities = [\"net\"]",
        "capabilities = [\"net\", \"notifications\"]",
    );
    std::fs::write(&manifest, text).unwrap();

    h.stop_daemon_on_drop();
    h.start_daemon_with(&[]);
    h.spawn_tui();
    open_manager(&h);
    h.wait_for("Tui Test v0.1.0");
    h.assert_screen_contains("needs approval");

    // Row order is builtins first, then externals: step down to acme.tui.
    h.send_keys("j");
    h.send_keys("a");
    h.wait_for(" Approve plugin ");
    h.assert_screen_contains("notifications");
    // The decision keys are a pinned footer: they must be visible no matter
    // how tall the disclosure body is.
    h.assert_screen_contains("y approve");
    h.send_keys("y");
    h.wait_for("daemon refreshed.");
    h.wait_for_absent("needs approval", std::time::Duration::from_secs(5));

    // Uninstall the same row behind the confirmation popup.
    h.send_keys("x");
    h.wait_for(" Uninstall plugin ");
    h.assert_screen_contains("y uninstall");
    h.send_keys("y");
    h.wait_for("Uninstalled acme.tui");
    h.wait_for_absent("Tui Test", std::time::Duration::from_secs(5));
}
