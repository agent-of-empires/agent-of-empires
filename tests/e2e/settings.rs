//! E2E coverage for the Settings TUI.

use serial_test::parallel;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

/// Save each sidebar position through Settings and verify it in a fresh TUI process.
#[test]
#[parallel]
fn settings_changes_sidebar_position_and_persists_it() {
    require_tmux!();

    let mut h = TuiTestHarness::new("settings_sidebar_position");
    h.spawn_tui();
    h.wait_for_ready();
    let title_column = |screen: &str| {
        let top = screen.lines().next().expect("home title row");
        top.find(" aoe ").expect("list title")
    };
    let left_column = title_column(&h.capture_screen());

    for (value, on_right) in [("right", true), ("left", false)] {
        h.send_keys("s");
        h.wait_for("Settings");
        h.send_keys("/");
        h.type_text("Sidebar position");
        h.wait_for("Sidebar position");
        h.send_keys("Enter");
        h.send_keys("Enter");
        h.send_keys("C-s");
        let config = std::fs::read_to_string(app_dir_in(h.home_path()).join("config.toml"))
            .expect("saved config");
        let config: toml::Value = toml::from_str(&config).unwrap();
        assert_eq!(config["session"]["sidebar_position"].as_str(), Some(value));
        h.send_keys("Escape");
        h.send_keys("Escape");
        h.wait_for_ready();
        let column = title_column(&h.capture_screen());
        assert_eq!(column > left_column, on_right);
        if !on_right {
            assert_eq!(column, left_column);
        }

        h.send_keys("q");
        h.wait_for("Quit Agent of Empires");
        h.send_keys("y");
        h.wait_for_exit(std::time::Duration::from_secs(10));
        h.spawn_tui();
        h.wait_for_ready();
        assert_eq!(title_column(&h.capture_screen()), column);
    }
}

/// `aoe settings explain` answers from `config.toml`, so it has to see the
/// migrated file. Asked first on a pre-v009 install it used to read the
/// pre-migration one and report the schema default for a value the user did
/// set, with the legacy key listed as unrecognized.
#[test]
#[parallel]
fn settings_explain_runs_pending_migrations_before_reporting_a_value() {
    use std::fs;

    let h = TuiTestHarness::new("settings_explain_migrates");
    let app = app_dir_in(h.home_path());
    fs::write(
        app.join("config.toml"),
        "[updates]\ncheck_enabled = false\n",
    )
    .unwrap();
    fs::write(app.join(".schema_version"), "8").unwrap();

    let output = h.run_cli(&["settings", "explain", "updates.update_check_mode"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "exit={:?}\n{stdout}\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("updates.update_check_mode = \"off\""),
        "expected the persisted value v009 migrates `check_enabled = false` into, got:\n{stdout}"
    );
    assert!(
        stdout.contains("source: user value"),
        "the value must be attributed to config.toml, not to the schema, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("source: schema default"),
        "the schema default is what this command used to answer with:\n{stdout}"
    );
}
