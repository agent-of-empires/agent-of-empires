//! E2E coverage for the first-run intro walkthrough (issue #1564).
//!
//! The shared `TuiTestHarness` pre-seeds `app_state.has_seen_welcome = true`
//! so most tests skip onboarding. These tests undo that seed before spawning
//! so we exercise the real first-run path.

use serial_test::parallel;
use std::time::Duration;

use crate::harness::{app_dir_in, require_tmux, TuiTestHarness};

/// Rewrite the harness-seeded config so the binary starts in first-run mode
/// (no `has_seen_welcome` flag). Keeps update checks off so the only popup
/// is the intro.
fn force_first_run(h: &TuiTestHarness) {
    let cfg = app_dir_in(h.home_path()).join("config.toml");
    std::fs::write(
        &cfg,
        "[updates]\nupdate_check_mode = \"off\"\n\n[app_state]\n",
    )
    .expect("rewrite config.toml");
}

fn read_config(h: &TuiTestHarness) -> String {
    let cfg = app_dir_in(h.home_path()).join("config.toml");
    std::fs::read_to_string(&cfg).unwrap_or_default()
}

/// `app_state` (welcome/tour/tip bookkeeping) persists to `state.toml`, not
/// `config.toml`; see `session::config::update_app_state`.
fn read_state(h: &TuiTestHarness) -> String {
    let path = app_dir_in(h.home_path()).join("state.toml");
    std::fs::read_to_string(&path).unwrap_or_default()
}

/// Poll `config.toml` until it contains every `needle`, returning the
/// contents, or panic after a timeout with the last-seen config.
///
/// The theme and attach mode persist in the submit handler, but the ACP default
/// is written by the Daemon asynchronously, and the home screen's empty-list
/// placeholder ("No sessions yet") renders behind the wizard overlay, so
/// `wait_for` on it can match before either write lands. A single `read_config`
/// then races those writes. Polling closes the gap without weakening the check:
/// a value that genuinely never persists still fails the assertion.
fn wait_for_config(h: &TuiTestHarness, needles: &[&str]) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let cfg = read_config(h);
        if needles.iter().all(|n| cfg.contains(n)) {
            return cfg;
        }
        if std::time::Instant::now() >= deadline {
            panic!("config did not contain {needles:?} within timeout; got:\n{cfg}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The first run walks every page in order; keeping the default structured
/// view agent, picking Tmux attach and the `empire` theme persists all three,
/// and the opt-in reaches the Daemon, which saves it and mints the install id.
#[test]
#[parallel]
fn intro_walkthrough_persists_attach_theme_and_consent_choices() {
    require_tmux!();

    let mut h = TuiTestHarness::new("intro_walkthrough");
    h.stop_daemon_on_drop();
    h.set_env("DO_NOT_TRACK", "0");
    force_first_run(&h);
    h.spawn_tui();

    // Title bar uses the literal string from IntroDialog::render.
    h.wait_for("Welcome to Agent of Empires");
    h.assert_screen_contains("(1/7)");
    h.assert_screen_contains("[Skip]");
    h.assert_screen_contains("[Next");
    h.send_keys("Enter");
    h.wait_for("(2/7)");
    h.assert_screen_contains("Help improve aoe with anonymous usage telemetry?");
    h.send_keys("Up");
    h.wait_for("▶ Enable anonymous telemetry");
    h.send_keys("Enter");
    h.wait_for("(3/7)");
    h.assert_screen_contains("Start your first session");
    h.send_keys("Enter");
    h.wait_for("(4/7)");
    h.assert_screen_contains("Which agent should be the default?");
    // The bundled agent is always listed; which row starts selected depends on
    // what is installed, so assert that a selection marker renders at all.
    h.assert_screen_contains("aoe-agent");
    h.assert_screen_contains("▶ ");
    h.send_keys("Enter");
    h.wait_for("(5/7)");
    h.assert_screen_contains("How do you want to drive your sessions?");
    // LiveSend is pre-selected; flip to Tmux and wait for the `▶` marker so a
    // dropped keystroke cannot advance with the old selection.
    h.send_keys("Down");
    h.wait_for("▶ Tmux mode");
    h.send_keys("Enter");
    h.wait_for("(6/7)");
    h.assert_screen_contains("Pick a theme");
    // BUILTIN_THEMES is ordered `zinc, light, empire, ...`.
    h.send_keys("Down");
    h.wait_for("▶ light");
    h.send_keys("Down");
    h.wait_for("▶ empire");
    h.send_keys("Enter");
    h.wait_for("(7/7)");
    h.assert_screen_contains("You're all set");
    h.send_keys("Enter");

    h.wait_for("No sessions yet");
    h.wait_for_absent("(7/7)", Duration::from_secs(3));
    wait_for_config(
        &h,
        &[
            "name = \"empire\"",
            "default_attach_mode = \"tmux\"",
            // The chosen agent is machine-dependent, so assert the write landed
            // rather than a specific name.
            "default_agent = ",
            "[telemetry]\nenabled = true",
        ],
    );
    let telemetry = std::fs::read_to_string(app_dir_in(h.home_path()).join("telemetry.json"))
        .expect("the Daemon minted an install id");
    assert!(telemetry.contains("install_id"), "{telemetry}");
}

#[test]
#[parallel]
fn intro_esc_skips_without_changing_theme() {
    require_tmux!();

    let mut h = TuiTestHarness::new("intro_skip");
    force_first_run(&h);
    h.spawn_tui();

    h.wait_for("(1/7)");
    h.send_keys("Escape");
    h.wait_for("No sessions yet");

    // First-run flag should still flip to true (App::new sets it before
    // opening the dialog), but no theme name was written and the attach
    // mode default (Tmux) stays in place.
    let state = read_state(&h);
    assert!(
        state.contains("has_seen_welcome = true"),
        "expected has_seen_welcome=true after skip, got:\n{state}"
    );
    let cfg = read_config(&h);
    assert!(
        !cfg.contains("name = \"empire\""),
        "skip should not write a theme; got:\n{cfg}"
    );
    assert!(
        !cfg.contains("default_attach_mode = \"live_send\""),
        "skip should not write an attach mode; got:\n{cfg}"
    );
}
