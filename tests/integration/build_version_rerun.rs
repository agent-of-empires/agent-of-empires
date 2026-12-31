//! Release build-version watches must ignore index churn; debug builds must not
//! watch git at all.

#[path = "../../build_git_watch.rs"]
mod build_git_watch;

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_PREFIX")
        .env("GIT_TEMPLATE_DIR", "")
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The watch set has to fire on a revision change and stay quiet through the
/// `git status` churn that made watching `index` unusable. Assertions compare
/// file *contents* rather than mtimes so the test does not depend on
/// filesystem timestamp granularity; a rewrite is what moves the mtime cargo
/// actually compares.
#[test]
#[serial_test::parallel]
fn watched_paths_move_on_a_commit_but_not_on_a_plain_status() {
    if !git_available() {
        eprintln!("skipping: git not available");
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).expect("create repo dir");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("tracked.txt"), "one\n").expect("write tracked file");
    git(&repo, &["add", "tracked.txt"]);
    git(&repo, &["commit", "-qm", "init"]);

    let snapshot = |repo: &Path| -> Vec<(String, Vec<u8>)> {
        build_git_watch::git_watch_paths(repo)
            .into_iter()
            .map(|p| {
                let resolved = if Path::new(&p).is_absolute() {
                    PathBuf::from(&p)
                } else {
                    repo.join(&p)
                };
                let bytes = std::fs::read(&resolved).unwrap_or_else(|e| panic!("read {p}: {e}"));
                (p, bytes)
            })
            .collect()
    };
    let before = snapshot(&repo);
    assert!(!before.is_empty(), "expected at least one watched path");

    // Stat-only churn plus a prompt-style `git status`: git revalidates the
    // racily-clean entry and rewrites `index`. Nothing cargo watches may move.
    let index = repo.join(".git/index");
    let index_before = std::fs::read(&index).expect("read index");
    std::fs::File::options()
        .write(true)
        .open(repo.join("tracked.txt"))
        .expect("open tracked file")
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
        )
        .expect("backdate tracked file");
    git(&repo, &["status", "--porcelain"]);
    assert_ne!(
        index_before,
        std::fs::read(&index).expect("read index"),
        "expected `git status` to rewrite the index stat cache"
    );
    assert_eq!(
        before,
        snapshot(&repo),
        "a plain `git status` must not disturb a watched path"
    );

    // A commit advances the branch ref; `HEAD` itself never changes, so the
    // reflog is what keeps the embedded version from going stale.
    git(&repo, &["commit", "-qm", "second", "--allow-empty"]);
    assert_ne!(
        before,
        snapshot(&repo),
        "a commit must disturb a watched path so the build version recomputes"
    );
}

#[test]
#[serial_test::parallel]
fn only_release_based_profiles_stamp_git() {
    for (profile, stamps) in [("debug", false), ("release", true)] {
        assert_eq!(build_git_watch::stamps_git(profile), stamps, "{profile}");
    }
}
