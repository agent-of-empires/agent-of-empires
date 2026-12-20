//! `aoe session add-project` (#3103) against real git repos, asserting on the
//! worktrees on disk and the persisted `sessions.json`. No agent runs.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use serial_test::parallel;

use crate::harness::{session_by_title, wait_until, TuiTestHarness};

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Worktrees refuse the host-only `fake-agent`, so these tests run a PATH-stubbed `codex`.
fn use_codex_agent(h: &mut TuiTestHarness) {
    h.install_path_command("codex");
    h.append_config("[session]\ndefault_tool = \"codex\"");
}

/// A git repo with one commit, so branches and worktrees can be created.
fn init_repo(path: &Path) {
    std::fs::create_dir_all(path).expect("create repo dir");
    git(path, &["init", "-q"]);
    git(path, &["config", "user.email", "test@example.com"]);
    git(path, &["config", "user.name", "Test"]);
    std::fs::write(path.join("README.md"), "x").expect("seed file");
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "init"]);
}

#[test]
#[parallel]
fn add_project_keeps_local_dirty_checkout_diagnostics_multiline() {
    if which::which("git").is_err() {
        agent_of_empires::test_require::skip_or_fail("git not available");
        return;
    }
    let mut h = TuiTestHarness::new("add_project_dirty_diagnostic");
    use_codex_agent(&mut h);
    let backend = h.home_path().join("backend");
    let frontend = h.home_path().join("frontend");
    init_repo(&backend);
    init_repo(&frontend);
    h.run_cli_ok(&[
        "add",
        backend.to_str().unwrap(),
        "--cmd",
        "codex",
        "-t",
        "Dirty",
    ]);
    std::fs::write(backend.join("README.md"), "work in progress").unwrap();
    std::fs::write(backend.join("plan\x07.txt"), "untracked").unwrap();

    let stderr = h.run_cli_err(&[
        "session",
        "add-project",
        "Dirty",
        frontend.to_str().unwrap(),
    ]);
    assert!(
        stderr.contains("leave them behind.\n\nCommit or stash them first, then attach.\n\n"),
        "{stderr}"
    );
    for line in ["  modified README.md", "  untracked plan.txt"] {
        assert!(stderr.lines().any(|actual| actual == line), "{stderr}");
    }
    assert!(!stderr.contains('\x07'));
}

#[test]
#[parallel]
fn failed_worktree_checkout_releases_branch_and_restores_agent() {
    crate::harness::require_tmux!();
    if which::which("git").is_err() {
        agent_of_empires::test_require::skip_or_fail("git not available");
        return;
    }
    let mut h = TuiTestHarness::new("add_project_checkout_failure");
    use_codex_agent(&mut h);
    let backend = h.home_path().join("backend");
    let frontend = h.home_path().join("frontend");
    init_repo(&backend);
    init_repo(&frontend);
    std::fs::write(frontend.join(".gitattributes"), "*.md filter=broken\n").unwrap();
    git(&frontend, &["add", ".gitattributes"]);
    git(&frontend, &["commit", "-qm", "require checkout filter"]);
    git(&frontend, &["config", "filter.broken.smudge", "false"]);
    git(&frontend, &["config", "filter.broken.required", "true"]);

    h.run_cli_ok(&["hooks", "approve"]);
    let id = h.add_session(&[
        backend.to_str().unwrap(),
        "-t",
        "Live",
        "-w",
        "feat/recovery",
        "-b",
        "--no-workspace",
        "--cmd-override",
        "sleep 600",
    ]);
    h.run_cli_ok(&["session", "start", &id]);
    let tmux = agent_of_empires::tmux::Session::generate_name(&id, "Live");
    assert!(h.tmux_has_session(&tmux));
    wait_until(Duration::from_secs(8), Duration::from_millis(100), || {
        let row: serde_json::Value =
            serde_json::from_str(&h.run_cli_ok(&["session", "show", "--json", &id])).unwrap();
        let status = row["status"].as_str().unwrap();
        matches!(status, "idle" | "unknown")
            .then_some(())
            .ok_or_else(|| format!("agent status is {status}"))
    });
    let before = h.read_sessions();
    let old = session_by_title(&before, "Live")["project_path"]
        .as_str()
        .unwrap();
    std::fs::write(Path::new(old).join("uncommitted"), "keep").unwrap();
    let stderr = h.run_cli_err(&["session", "add-project", &id, frontend.to_str().unwrap()]);
    let branch_left = agent_of_empires::git::GitWorktree::new(frontend.clone())
        .unwrap()
        .branch_exists("feat/recovery")
        .unwrap();
    let pane_restored = h.tmux_has_session(&tmux);
    assert!(
        !branch_left && pane_restored,
        "branch left: {branch_left}; agent restored: {pane_restored}; {stderr}"
    );
    assert!(stderr.contains("smudge filter broken failed"), "{stderr}");
    let after = h.read_sessions();
    let session = session_by_title(&after, "Live");
    assert_eq!(session["project_path"], old);
    assert!(session["workspace_info"].is_null());
    assert_eq!(
        std::fs::read_to_string(Path::new(old).join("uncommitted")).unwrap(),
        "keep"
    );
}

/// A branch that already exists in the repo being attached is refused, because
/// it can hold unrelated commits. `--attach-existing-branch` opts in and records
/// that aoe does not own the branch.
///
/// Runs against a worktree session, which is the shape whose existing worktree
/// is moved into the new workspace rather than recreated.
#[test]
#[parallel]
fn add_project_gates_an_existing_branch_behind_the_opt_in() {
    let mut h = TuiTestHarness::new("add_project_branch");
    use_codex_agent(&mut h);
    let backend = h.home_path().join("backend");
    let frontend = h.home_path().join("frontend");
    init_repo(&backend);
    init_repo(&frontend);

    // A worktree session carries a branch name to mirror; give the added repo
    // that same branch with its own unrelated history.
    h.run_cli_ok(&[
        "add",
        backend.to_str().unwrap(),
        "--cmd",
        "codex",
        "-t",
        "Branchy",
        "-w",
        "feat/shared",
        "-b",
    ]);
    git(&frontend, &["branch", "feat/shared"]);

    let stderr = h.run_cli_err(&[
        "session",
        "add-project",
        "Branchy",
        frontend.to_str().unwrap(),
    ]);
    assert!(stderr.contains("already exists"), "{stderr}");
    let sessions = h.read_sessions();
    assert!(
        session_by_title(&sessions, "Branchy")["workspace_info"].is_null(),
        "a refusal must not half-convert the session"
    );

    let attached = h
        .cli_command(&[
            "session",
            "add-project",
            "Branchy",
            "./frontend",
            "--attach-existing-branch",
        ])
        .current_dir(h.home_path())
        .output()
        .unwrap();
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stderr)
    );

    let sessions = h.read_sessions();
    let session = session_by_title(&sessions, "Branchy");
    let repos = session["workspace_info"]["repos"]
        .as_array()
        .expect("workspace_info.repos recorded")
        .clone();
    assert_eq!(repos.len(), 2);
    let frontend_repo = repos
        .iter()
        .find(|r| r["name"].as_str() == Some("frontend"))
        .expect("the added repo is recorded");
    assert_eq!(frontend_repo["branch"].as_str(), Some("feat/shared"));
    assert_eq!(
        frontend_repo["branch_preexisting"].as_bool(),
        Some(true),
        "a reused branch is not aoe's to delete when the session goes away"
    );

    // The session's original worktree was moved into the workspace, so its old
    // path is gone and its new one holds the same branch.
    let backend_repo = repos
        .iter()
        .find(|r| r["name"].as_str() == Some("backend"))
        .expect("the session's own repo is recorded");
    let moved_to = backend_repo["worktree_path"].as_str().unwrap();
    assert!(
        Path::new(moved_to).join(".git").exists(),
        "the moved worktree should exist at {moved_to}"
    );
    assert_eq!(
        session["worktree_info"],
        serde_json::Value::Null,
        "the single-repo worktree record is superseded by the workspace entry"
    );
}

#[test]
#[parallel]
fn add_project_accepts_path_shaped_registry_names() {
    if which::which("git").is_err() {
        agent_of_empires::test_require::skip_or_fail("git not available");
        return;
    }
    let mut h = TuiTestHarness::new("add_project_path_shaped_names");
    use_codex_agent(&mut h);
    let backend = h.home_path().join("backend");
    init_repo(&backend);
    h.run_cli_ok(&[
        "add",
        backend.to_str().unwrap(),
        "--cmd",
        "codex",
        "-t",
        "Registered",
    ]);
    for (name, dir) in [("~frontend", "frontend"), ("team/tools", "tools")] {
        let path = h.home_path().join(dir);
        init_repo(&path);
        h.run_cli_ok(&["project", "add", path.to_str().unwrap(), "--name", name]);
        h.run_cli_ok(&["session", "add-project", "Registered", name]);
    }
    let sessions = h.read_sessions();
    let attached = session_by_title(&sessions, "Registered")["workspace_info"]["repos"]
        .as_array()
        .unwrap();
    let names: Vec<_> = attached
        .iter()
        .map(|repo| repo["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["backend", "frontend", "tools"]);
}

/// `worktree.workspace_by_default` is resolved by the Daemon, and only worktree
/// sessions that did not pass `--no-workspace` follow it.
#[test]
#[parallel]
fn workspace_by_default_applies_on_the_daemon() {
    let mut h = TuiTestHarness::new("add_workspace_by_default");
    use_codex_agent(&mut h);
    h.append_config("[worktree]\nworkspace_by_default = true");
    let repo = h.home_path().join("backend");
    init_repo(&repo);
    let add = |title: &str, branch: &str, extra: &[&str]| {
        let mut args = vec![
            "add",
            repo.to_str().unwrap(),
            "--cmd",
            "codex",
            "-t",
            title,
            "-w",
            branch,
            "-b",
        ];
        args.extend_from_slice(extra);
        h.run_cli_ok(&args);
    };
    add("Default", "feat/default", &[]);
    add("Opted", "feat/opted", &["--no-workspace"]);
    let sessions = h.read_sessions();
    assert!(!session_by_title(&sessions, "Default")["workspace_info"].is_null());
    let opted = session_by_title(&sessions, "Opted");
    assert!(opted["workspace_info"].is_null());
    assert!(!opted["worktree_info"].is_null());

    // Attaching a branch checked out in a worktree reuses that directory.
    let checkout = h.home_path().join("existing-checkout");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/existing",
            checkout.to_str().unwrap(),
        ],
    );
    h.run_cli_ok(&[
        "add",
        repo.to_str().unwrap(),
        "--cmd",
        "codex",
        "-t",
        "Attached",
        "-w",
        "feat/existing",
    ]);
    let sessions = h.read_sessions();
    let attached = session_by_title(&sessions, "Attached");
    assert!(attached["workspace_info"].is_null());
    assert_eq!(
        Path::new(attached["project_path"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        checkout.canonicalize().unwrap()
    );
}

/// A workspace directory holds no repo config, so repo hooks come from and run in the
/// launch repo's checkout, even after another project is added. Global hooks stay in
/// the workspace directory.
#[test]
#[parallel]
fn workspace_repo_hooks_run_in_the_launch_repo_checkout() {
    crate::harness::require_tmux!();
    let h = TuiTestHarness::new("workspace_repo_hooks");
    let agent = h.home_path().join("held-agent");
    std::fs::write(&agent, "#!/bin/sh\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = h.home_path().join("hooks.log");
    let record = |kind: &str| format!("echo {kind} $PWD $AOE_PROJECT_PATH >> {}", log.display());
    h.append_config(&format!(
        "[session]\ndefault_tool = \"held-agent\"\ncustom_agents = {{ held-agent = {:?} }}\n\
         [hooks]\non_destroy = [{:?}]",
        agent.to_str().unwrap(),
        record("destroy"),
    ));
    let backend = h.home_path().join("backend");
    let frontend = h.home_path().join("frontend");
    init_repo(&backend);
    init_repo(&frontend);
    std::fs::create_dir(backend.join(".agent-of-empires")).unwrap();
    std::fs::write(
        backend.join(".agent-of-empires/config.toml"),
        format!(
            "[hooks]\non_create = [{:?}]\non_launch = [{:?}]\n",
            record("create"),
            record("launch"),
        ),
    )
    .unwrap();

    h.run_cli_ok(&[
        "add",
        backend.to_str().unwrap(),
        "-t",
        "Solo",
        "-w",
        "feat/solo",
        "-b",
        "--workspace",
        "--trust-hooks",
        "--launch",
    ]);
    let sessions = h.read_sessions();
    let workspace = &session_by_title(&sessions, "Solo")["workspace_info"];
    let workspace_dir = workspace["workspace_dir"].as_str().unwrap().to_string();
    let checkout = workspace["repos"][0]["worktree_path"]
        .as_str()
        .unwrap()
        .to_string();
    let lines = |kinds: &[&str]| {
        kinds
            .iter()
            .map(|kind| format!("{kind} {checkout} {workspace_dir}\n"))
            .collect::<String>()
    };
    let take_log = || {
        let content = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_file(&log).unwrap();
        content
    };
    assert_eq!(take_log(), lines(&["create", "launch"]));

    h.run_cli_ok(&["session", "restart", "Solo"]);
    assert_eq!(take_log(), lines(&["launch"]));

    h.run_cli_ok(&["session", "stop", "Solo"]);
    h.run_cli_ok(&["session", "add-project", "Solo", frontend.to_str().unwrap()]);
    h.run_cli_ok(&["session", "start", "Solo"]);
    assert_eq!(take_log(), lines(&["launch"]));

    h.run_cli_ok(&["remove", "Solo", "--purge", "--force"]);
    assert_eq!(
        take_log(),
        format!("destroy {workspace_dir} {workspace_dir}\n")
    );
}
