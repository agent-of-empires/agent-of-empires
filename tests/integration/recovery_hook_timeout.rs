//! Regression coverage for #1265 (hung on_launch hook held the recovery lock).

use std::time::{Duration, Instant};

use agent_of_empires::session::{execute_hooks, HookTimeout, HookTimeoutScope};
use serial_test::serial;
use tempfile::TempDir;

/// A hung hook under a recovery scope is killed at the deadline and reported
/// as a typed `HookTimeout` carrying the command and deadline.
#[test]
#[serial]
fn hung_on_launch_hook_times_out_with_typed_error() {
    let _scope = HookTimeoutScope::new(Duration::from_secs(1));

    let project = TempDir::new().expect("tempdir");
    let started = Instant::now();
    let result = execute_hooks(&["sleep 60".to_string()], project.path(), &[]);
    let elapsed = started.elapsed();

    let err = result.expect_err("sleep 60 must time out under a 1s scope");
    assert!(format!("{err:#}").contains("timed out"), "got: {err:#}");
    let typed = err
        .chain()
        .find_map(|c| c.downcast_ref::<HookTimeout>())
        .unwrap_or_else(|| panic!("expected HookTimeout in chain, got: {err:#}"));
    assert_eq!(typed.cmd, "sleep 60");
    assert_eq!(typed.timeout_secs, 1);
    assert!(
        elapsed < Duration::from_secs(4),
        "timeout must fire near the 1s deadline (plus kill grace and CI cushion), took {elapsed:?}"
    );
}
