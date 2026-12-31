use std::process::Command;

use agent_of_empires::process::worker_registry::log_path_for;
use agent_of_empires::session::test_support::isolate_app_dir;

#[test]
#[serial_test::serial]
fn a_startup_failure_stays_in_the_active_log_when_startup_rotates_it() {
    let home = isolate_app_dir();
    let log = log_path_for("full").unwrap();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let stderr = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log)
        .unwrap();
    stderr.set_len(10 * 1024 * 1024).unwrap();

    let attempt = uuid::Uuid::new_v4().to_string();
    let status = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .args(["__acp-runner", "--session-id", "full", "--agent-name", "sh"])
        .arg("--socket")
        .arg(home.path().join("runner.sock"))
        .arg("--cwd")
        .arg(home.path())
        .args(["--establishment-attempt", &attempt])
        .args(["--establishment-producer", &attempt])
        .args(["--", "/missing-adapter"])
        .env("AOE_LOG_LEVEL", "error")
        .stderr(stderr)
        .status()
        .unwrap();

    assert!(!status.success());
    assert!(log.with_extension("log.1").exists(), "nothing rotated");
    let active = std::fs::read_to_string(&log).unwrap();
    assert!(active.contains("Error: "), "active log: {active}");
}
