//! E2E coverage for the first-run welcome screen.
//!
//! The shared `TuiTestHarness` pre-seeds `app_state.has_seen_welcome = true`
//! so most tests skip onboarding. These tests undo that seed before spawning
//! so we exercise the real first-run path.

use serial_test::parallel;
use std::path::PathBuf;
use std::time::Duration;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

/// Rewrite the harness-seeded config so the binary starts in first-run mode
/// (no `has_seen_welcome` flag). Keeps update checks off so the only popup
/// is the welcome.
fn force_first_run(h: &TuiTestHarness) {
    let cfg = app_dir_in(h.home_path()).join("config.toml");
    std::fs::write(
        &cfg,
        "[updates]\nupdate_check_mode = \"off\"\n\n[app_state]\n",
    )
    .expect("rewrite config.toml");
}

fn app_file(h: &TuiTestHarness, name: &str) -> PathBuf {
    app_dir_in(h.home_path()).join(name)
}

/// Poll `path` until it contains every needle. The answers are written by the
/// submit handler and, for the setup record, by the Daemon after a request the
/// TUI sends without waiting, so a single read can race them.
fn wait_for_file(path: &PathBuf, needles: &[&str]) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if needles.iter().all(|n| text.contains(n)) {
            return text;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "{} did not contain {needles:?}; got:\n{text}",
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start in the terminal: the new-session form opens with the goal as its
/// prompt, and first run ends on both surfaces through the setup record.
#[test]
#[parallel]
fn welcome_start_opens_the_form_with_the_goal_and_ends_first_run() {
    require_tmux!();

    let mut h = TuiTestHarness::new("welcome_start");
    h.stop_daemon_on_drop();
    force_first_run(&h);
    h.spawn_tui();

    h.wait_for("Welcome to Agent of Empires");
    h.assert_screen_contains("What do you want to get done first?");
    h.assert_screen_contains("Here in the terminal");
    h.type_text("fix the flaky test");
    h.wait_for("fix the flaky test");
    h.send_keys("Enter");

    h.wait_for("New Session");
    h.wait_for("Prompt: fix the flaky test");
    wait_for_file(
        &app_file(&h, "state.toml"),
        &[
            "has_seen_welcome = true",
            "setup_finished = true",
            "setup_goal = \"fix the flaky test\"",
        ],
    );
    wait_for_file(
        &app_file(&h, "config.toml"),
        &["default_attach_mode = \"live_send\""],
    );
    // Hook approval is opt-in; Start with the box unticked grants nothing.
    let state = std::fs::read_to_string(app_file(&h, "state.toml")).unwrap();
    assert!(
        !state.contains("has_acknowledged_agent_hooks = true"),
        "{state}"
    );
}

/// Esc skips: first run ends on both surfaces, and nothing else changes.
#[test]
#[parallel]
fn welcome_esc_skips_without_changing_settings() {
    require_tmux!();

    let mut h = TuiTestHarness::new("welcome_skip");
    h.stop_daemon_on_drop();
    force_first_run(&h);
    h.spawn_tui();

    h.wait_for("Welcome to Agent of Empires");
    h.send_keys("Escape");
    h.wait_for("No sessions yet");
    h.wait_for_absent("Welcome to Agent of Empires", Duration::from_secs(3));

    wait_for_file(
        &app_file(&h, "state.toml"),
        &["has_seen_welcome = true", "setup_deferred = true"],
    );
    let cfg = std::fs::read_to_string(app_file(&h, "config.toml")).unwrap_or_default();
    assert!(
        !cfg.contains("default_attach_mode = \"live_send\""),
        "skip should not write an attach mode; got:\n{cfg}"
    );
}
