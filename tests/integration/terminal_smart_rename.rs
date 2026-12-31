//! Terminal smart rename with deterministic tmux context and one-shot output.

use agent_of_empires::session::{Instance, Storage};
use agent_of_empires::tmux;
use serial_test::serial;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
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
        "#!/bin/sh\n[ \"${{1-}}\" = -p ] || exit 0\nprintf '%s\\n' '{title}'"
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

fn start_daemon() {
    disable_systemd_scopes(&agent_of_empires::session::get_app_dir().expect("app dir"));
    let output = Command::new(env!("CARGO_BIN_EXE_aoe"))
        .env_remove("AOE_DAEMON_URL")
        .args(["serve", "--core-only", "--daemon"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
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

fn reload_title(id: &str) -> (String, bool) {
    let (instances, _) = Storage::new_unwatched("default")
        .unwrap()
        .load_with_groups()
        .unwrap();
    let inst = instances.iter().find(|i| i.id == id).unwrap();
    (inst.title.clone(), inst.smart_rename_attempted)
}

#[tokio::test]
#[serial]
async fn renames_civ_named_terminal_session_through_daemon() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    let _home = setup_temp_home();
    let _bin = install_fake_claude("Fix login redirect");
    let inst = seed_instance("Vikings");
    let old_name = tmux::Session::generate_name(&inst.id, &inst.title);
    let new_name = tmux::Session::generate_name(&inst.id, "Fix login redirect");
    let _cleanup = TmuxCleanup(vec![old_name.clone(), new_name.clone()]);
    create_pane(&old_name, "implement the login redirect fix please");
    let pane = pane_id(&old_name);

    start_daemon();
    let client = agent_of_empires::acp::client::discovery::discover_local()
        .unwrap()
        .daemon_client()
        .unwrap();
    let (_, cursor) = client.runtime_info_with_cursor().await.unwrap();
    client
        .smart_rename_session(&inst.id, &cursor.epoch)
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let sessions = Command::new("tmux")
            .arg("-S")
            .arg(tmux_socket())
            .args(["list-sessions", "-F", "#{session_name}"])
            .output()
            .unwrap();
        assert!(sessions.status.success());
        let names = String::from_utf8_lossy(&sessions.stdout);
        if names.lines().any(|name| name == new_name) {
            assert!(!names.lines().any(|name| name == old_name));
            assert_eq!(
                reload_title(&inst.id),
                ("Fix login redirect".to_owned(), true)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Daemon did not rekey the tmux session"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pane_id(&new_name), pane);
}
