//! Regression coverage for the lazy-profile-creation bug: naming an unknown
//! profile via `-p`/`--profile` on a read-path command must error instead of
//! silently birthing an empty `profiles/<name>/` directory. See
//! `session::require_known_profile`.

use serial_test::parallel;

use crate::harness::{app_dir_in, TuiTestHarness};

/// Read-path commands refuse an unknown profile with guidance and never
/// create its directory. The bare TUI (#148) must refuse before terminal
/// setup and migrations, and `aoe add` before looking at any other argument.
#[test]
#[parallel]
fn test_unknown_profile_is_refused_without_creating_dir() {
    let mut h = TuiTestHarness::new_in_tmp("profile_lazy_unknown");
    h.stop_daemon_on_drop();
    let ghost_dir = app_dir_in(h.home_path())
        .join("profiles")
        .join("ghost-profile");

    for (args, expected) in [
        (
            vec!["list", "-p", "ghost-profile"],
            &["does not exist", "aoe profile create"][..],
        ),
        (
            vec!["-p", "ghost-profile"],
            &["does not exist", "aoe profile create"][..],
        ),
        (
            vec!["add", "/nonexistent/aoe-e2e-path", "-p", "ghost-profile"],
            &["Profile 'ghost-profile' does not exist"][..],
        ),
    ] {
        let stderr = h.run_cli_err(&args);
        for needle in expected {
            assert!(stderr.contains(needle), "{args:?}: {stderr}");
        }
        assert!(
            !ghost_dir.exists(),
            "{args:?} must not create {}",
            ghost_dir.display()
        );
    }

    h.run_cli_ok(&["profile", "create", "freshly-made"]);
    assert!(app_dir_in(h.home_path())
        .join("profiles")
        .join("freshly-made")
        .exists());
    h.run_cli_ok(&["list", "-p", "freshly-made"]);
}
