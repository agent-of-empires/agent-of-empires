use agent_of_empires::daemon::status::parse_positive_pid;
use serial_test::parallel;

use crate::harness::TuiTestHarness;

/// A fatal error from a one-shot CLI command exits non-zero and reaches the
/// user either way. Without a tracing subscriber the sink swallows it, so
/// `main`'s `eprintln!` fallback must carry the reason on stderr (#2896). With
/// file logging enabled (`AOE_LOG_LEVEL`) it also reaches the configured log
/// file through the tracing sink (#3150).
#[test]
#[parallel]
fn test_fatal_error_reaches_stderr_and_the_debug_log() {
    let mut h = TuiTestHarness::new("cli_fatal");

    let output = h.run_cli(&["remove", "nonexistent-session-id-12345"]);
    assert!(!output.status.success(), "a fatal error must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Error:"),
        "stderr must carry the fatal reason for interactive users; stderr was: {stderr}"
    );

    h.set_env("AOE_LOG_LEVEL", "info");
    let output = h.run_cli(&["remove", "nonexistent-session-id-12345"]);
    assert!(!output.status.success(), "a fatal error must exit non-zero");
    let debug_log = crate::harness::app_dir_in(h.home_path()).join("debug.log");
    let contents = std::fs::read_to_string(&debug_log)
        .unwrap_or_else(|e| panic!("debug.log unreadable at {}: {}", debug_log.display(), e));
    assert!(
        contents.contains("fatal:"),
        "a one-shot CLI fatal must reach the tracing sink; debug.log was:\n{contents}"
    );
}

/// One-shot commands share `debug.log` with the Daemon, so they leave out the
/// lines that only say they started (#8570).
#[test]
#[parallel]
fn a_one_shot_command_logs_its_failure_but_not_its_start() {
    const DEBUG_START_LINES: [&str; 2] = ["Current schema version", "config resolves"];
    let mut h = TuiTestHarness::new("cli_quiet_start");
    h.append_config("[logging]\ndefault_level = \"trace\"\n");
    let app_dir = crate::harness::app_dir_in(h.home_path());
    let log = || std::fs::read_to_string(app_dir.join("debug.log")).unwrap_or_default();
    let fail = |h: &TuiTestHarness| {
        h.run_cli_err(&["--no-autostart", "remove", "nonexistent-session-id-12345"]);
        log()
    };

    let quiet = fail(&h);
    assert!(quiet.contains("fatal:"), "{quiet}");
    for line in DEBUG_START_LINES {
        assert!(!quiet.contains(line), "{line:?} in:\n{quiet}");
    }

    h.set_env("AOE_LOG_LEVEL", "debug");
    let asked = fail(&h);
    for line in DEBUG_START_LINES {
        assert!(asked.contains(line), "no {line:?} in:\n{asked}");
    }
    assert!(!asked.contains("aoe started"), "{asked}");

    h.stop_daemon_on_drop();
    h.start_daemon();
    let raw_pid = std::fs::read_to_string(app_dir.join("serve.pid")).expect("read serve.pid");
    let pid = parse_positive_pid(&raw_pid).expect("valid serve.pid");
    let started = format!("pid={pid}");
    let contents = log();
    assert!(
        contents
            .lines()
            .any(|line| line.contains("aoe started") && line.ends_with(&started)),
        "no start line for {started} in:\n{contents}"
    );
}
