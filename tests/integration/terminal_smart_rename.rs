//! Terminal smart rename with deterministic tmux context and one-shot output.

use agent_of_empires::session::{Instance, Storage};
use agent_of_empires::tmux;
use serial_test::serial;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::TempDir;

use crate::common::{disable_systemd_scopes, setup_temp_home, tmux_socket};

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Kills every named session on drop. A successful rename leaves the live
/// session under the NEW title-derived name, so tests register both the
/// pre- and post-rename names.
struct TmuxCleanup(Vec<String>);

impl Drop for TmuxCleanup {
    fn drop(&mut self) {
        for name in &self.0 {
            let _ = Command::new("tmux")
                .arg("-S")
                .arg(tmux_socket())
                .args(["kill-session", "-t", name])
                .output();
        }
    }
}

/// RAII guard for the fake-agent install: keeps the temp bin dir alive and
/// restores the original `PATH` on drop, so a later `#[serial]` test never sees
/// a `PATH` entry pointing at a deleted directory.
struct FakeAgent {
    _dir: TempDir,
    orig_path: Option<std::ffi::OsString>,
}

impl Drop for FakeAgent {
    fn drop(&mut self) {
        match &self.orig_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
    }
}

/// Write a fake `claude` onto a temp dir at the front of `PATH` so the one-shot
/// (`claude -p <prompt>`) resolves to it and prints a deterministic title.
fn install_fake_claude(title: &str) -> FakeAgent {
    let bin = TempDir::new().unwrap();
    let shim = bin.path().join("claude");
    let mut f = std::fs::File::create(&shim).unwrap();
    writeln!(
        f,
        r#"#!/bin/sh
[ "${{1-}}" = -p ] || exit 0
[ ! -e "${{0%/*}}/fail" ] || exit 1
: > "${{0%/*}}/named"
if [ -n "${{AOE_TEST_TITLE_BARRIER-}}" ]; then
    : > "$AOE_TEST_TITLE_BARRIER/entered"
    while [ ! -e "$AOE_TEST_TITLE_BARRIER/release" ]; do sleep .02; done
fi
printf '%s\n' '{title}'"#
    )
    .unwrap();
    let mut perm = std::fs::metadata(&shim).unwrap().permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(&shim, perm).unwrap();
    let orig_path = std::env::var_os("PATH");
    let joined = match &orig_path {
        Some(p) => format!("{}:{}", bin.path().display(), p.to_string_lossy()),
        None => bin.path().display().to_string(),
    };
    std::env::set_var("PATH", joined);
    FakeAgent {
        _dir: bin,
        orig_path,
    }
}

/// Seed a terminal session without depending on the host's user manager.
fn seed_instance(title: &str) -> Instance {
    let storage = Storage::new_unwatched("default").expect("storage");
    let mut inst = Instance::new(title, "/tmp");
    inst.tool = "claude".to_string();
    let seeded = inst.clone();
    storage
        .update(|instances, _| {
            instances.push(inst);
            Ok(())
        })
        .unwrap();
    seeded
}

/// Print the task under a noninteractive shell and keep the pane alive.
fn create_pane(name: &str, typed: &str) {
    let status = Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket())
        .args([
            "new-session",
            "-d",
            "-s",
            name,
            "/bin/sh",
            "-c",
            r#"printf '%s\n' "$1"; exec /bin/cat"#,
            "sh",
            typed,
        ])
        .status()
        .expect("tmux new-session");
    assert!(status.success(), "tmux new-session failed for {name}");

    let mut pane = String::new();
    let mut ready = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(tmux_socket())
            // `-J` joins soft-wrapped rows so a prompt longer than the pane width still matches.
            .args(["capture-pane", "-t", name, "-p", "-J"])
            .output()
            .expect("tmux capture-pane");
        pane = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() && pane.lines().any(|line| line.trim_end() == typed) {
            ready = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        ready,
        "typed first-turn context never reached tmux pane {name}:\n{pane}"
    );
    tmux::refresh_session_cache();
}

fn aoe(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aoe"));
    command.env_remove("AOE_DAEMON_URL").args(args);
    command
}

fn cli_ok(args: &[&str]) {
    let output = aoe(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn start_daemon() {
    disable_systemd_scopes(&agent_of_empires::session::get_app_dir().expect("app dir"));
    cli_ok(&["serve", "--core-only", "--daemon"]);
}

fn pane_id(name: &str) -> String {
    let output = Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket())
        .args(["display-message", "-pt", &format!("={name}:"), "#{pane_id}"])
        .output()
        .unwrap();
    assert!(output.status.success(), "pane missing under {name}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

fn assert_rename_skipped(output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("Auto-name skipped:"),
        "{stderr}"
    );
}

fn reload_title(id: &str) -> (String, bool) {
    let (instances, _) = Storage::new_unwatched("default")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let inst = instances.iter().find(|i| i.id == id).unwrap();
    (inst.title.clone(), inst.smart_rename_attempted)
}

#[test]
#[serial]
fn renames_civ_named_terminal_session_through_daemon() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    let home = setup_temp_home();
    let _bin = install_fake_claude("Fix login redirect");

    let inst = seed_instance("Vikings"); // civ default name
    let name = tmux::Session::generate_name(&inst.id, &inst.title);
    create_pane(&name, "implement the login redirect fix please");
    // The rename rekeys the live session, so also clean up the post-rename name.
    let renamed = tmux::Session::generate_name(&inst.id, "Fix login redirect");
    let _cleanup = TmuxCleanup(vec![name.clone(), renamed.clone()]);

    let pane = pane_id(&name);
    let offline = aoe(&["__smart-rename", "default", &inst.id])
        .output()
        .unwrap();
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("no local daemon is running"));
    assert_eq!(reload_title(&inst.id), ("Vikings".to_owned(), false));
    assert!(!home.daemon_pid_file().exists());

    start_daemon();
    cli_ok(&["__smart-rename", "default", &inst.id]);
    assert_eq!(
        reload_title(&inst.id),
        ("Fix login redirect".to_owned(), true)
    );
    assert_eq!(pane_id(&renamed), pane);
    let sessions = Command::new("tmux")
        .arg("-S")
        .arg(tmux_socket())
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .unwrap();
    assert!(sessions.status.success());
    assert!(
        !String::from_utf8_lossy(&sessions.stdout)
            .lines()
            .any(|session| session == name),
        "the old tmux session name survived the rename"
    );
}

#[test]
#[serial]
fn local_smart_rename_does_not_replace_a_concurrent_manual_title() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    let mut home = setup_temp_home();
    let _bin = install_fake_claude("Fix login redirect");
    let barrier = home.path().to_path_buf();
    home.env.set("AOE_TEST_TITLE_BARRIER", &barrier);
    let inst = seed_instance("Vikings");
    let original = tmux::Session::generate_name(&inst.id, &inst.title);
    let manual = tmux::Session::generate_name(&inst.id, "Manual title");
    let suggested = tmux::Session::generate_name(&inst.id, "Fix login redirect");
    let _cleanup = TmuxCleanup(vec![original.clone(), manual.clone(), suggested]);
    create_pane(&original, "implement the login redirect fix please");
    let pane = pane_id(&original);
    start_daemon();

    let release = ReleaseOnDrop(barrier.join("release"));
    let helper = aoe(&["__smart-rename", "--force", "default", &inst.id])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !barrier.join("entered").exists() {
        assert!(
            Instant::now() < deadline,
            "naming agent did not reach the barrier"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    cli_ok(&["session", "rename", &inst.id, "--title", "Manual title"]);
    drop(release);

    let output = helper.wait_with_output().unwrap();
    assert_rename_skipped(&output);
    let conditional = aoe(&["__smart-rename", "default", &inst.id])
        .output()
        .unwrap();
    assert_rename_skipped(&conditional);
    assert_eq!(reload_title(&inst.id), ("Manual title".to_owned(), false));
    assert_eq!(pane_id(&manual), pane);
}

#[test]
#[serial]
fn local_smart_rename_distinguishes_agent_failure_from_duplicate_title() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    let _home = setup_temp_home();
    let bin = install_fake_claude("Fix login redirect");
    let inst = seed_instance("Vikings");
    let owner = seed_instance("Fix login redirect");
    let original = tmux::Session::generate_name(&inst.id, &inst.title);
    let suggested = tmux::Session::generate_name(&inst.id, "Fix login redirect");
    let _cleanup = TmuxCleanup(vec![original.clone(), suggested]);
    create_pane(&original, "implement the login redirect fix please");
    let pane = pane_id(&original);
    start_daemon();

    let fail = bin._dir.path().join("fail");
    std::fs::write(&fail, "").unwrap();
    let output = aoe(&["__smart-rename", "default", &inst.id])
        .output()
        .unwrap();
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("The naming agent failed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(reload_title(&inst.id), ("Vikings".to_owned(), false));
    std::fs::remove_file(fail).unwrap();

    let output = aoe(&["__smart-rename", "default", &inst.id])
        .output()
        .unwrap();
    assert!(
        bin._dir.path().join("named").is_file(),
        "naming agent did not run"
    );
    assert_rename_skipped(&output);
    assert_eq!(reload_title(&inst.id), ("Vikings".to_owned(), true));
    assert_eq!(reload_title(&owner.id).0, "Fix login redirect");
    assert_eq!(pane_id(&original), pane);
}
