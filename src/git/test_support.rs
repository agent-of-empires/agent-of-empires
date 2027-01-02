//! Git repository fixtures shared by in-crate tests.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use git2::{Oid, Repository, Signature, Time};
use tempfile::TempDir;

const GIT_ENV_SET: &[(&str, &str)] = &[
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_SYSTEM", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_ATTR_NOSYSTEM", "1"),
    ("GIT_TEMPLATE_DIR", ""),
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@t"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@t"),
];

const GIT_ENV_UNSET: &[&str] = &[
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_EXEC_PATH",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_DATE",
    "GIT_ALLOW_PROTOCOL",
    "GIT_PROTOCOL_FROM_USER",
    "GIT_ATTR_SOURCE",
    "GIT_NO_REPLACE_OBJECTS",
];

/// Runs Git without inherited repository state or user configuration, asserting success.
pub fn run_git(path: &Path, args: &[&str]) -> String {
    run_git_os(path, args)
}

/// [`run_git`] for arguments that need not be UTF-8.
pub(crate) fn run_git_os<I, S>(path: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let mut command = std::process::Command::new("git");
    command
        .args(&args)
        .current_dir(path)
        .envs(GIT_ENV_SET.iter().copied());
    for &key in GIT_ENV_UNSET {
        command.env_remove(key);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} in {} failed:\nstdout: {}\nstderr: {}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Re-executes one test with private teardown paths so changing libgit2's process-wide search
/// paths cannot race other tests. Returns false after the parent verifies the child's result.
/// In the child, call `isolate_git_in_test_child` before doing fixture or product Git work.
pub fn in_git_test_child(module: &str, test: &str) -> bool {
    const CHILD: &str = "AOE_ISOLATED_GIT_TEST_CHILD";
    let module = module.split_once("::").unwrap().1;
    let name = format!("{module}::{test}");
    if std::env::var_os(CHILD).as_deref() == Some(OsStr::new(&name)) {
        return true;
    }
    // Set these before startup so the child cannot cache the inherited tmux socket.
    let runtime = tempfile::tempdir_in("/tmp").expect("create isolated Git test runtime directory");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(CHILD, &name)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env(
            crate::tmux::TMUX_SOCKET_ENV,
            runtime.path().join("tmux.sock"),
        )
        .env("AOE_HOOK_BASE", runtime.path().join("hooks"));
    let output = crate::process::run_with_timeout_process_group(
        &mut command,
        std::time::Duration::from_secs(30),
    )
    .unwrap()
    .expect("isolated Git test child timed out");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.lines().any(|line| line == "running 1 test"),
        "isolated Git test {name} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Keep the returned guard and the private config directory alive through all the Git work.
pub fn isolate_git_in_test_child(config_dir: &Path) -> crate::session::test_support::EnvGuard {
    use git2::ConfigLevel;

    let env = crate::session::test_support::EnvGuard::set(GIT_ENV_SET).and_unset(GIT_ENV_UNSET);
    // SAFETY: the exact-test child calls this before starting Git work or spawning any
    // workers that use libgit2. The search paths last for the lifetime of that child.
    // Explicit-path opens (including GitWorktree's) need these, not just GIT_CONFIG_*.
    unsafe {
        for level in [ConfigLevel::System, ConfigLevel::Global, ConfigLevel::XDG] {
            git2::opts::set_search_path(level, config_dir).unwrap();
        }
    }
    env
}

/// Commits `files` (path, content) on top of `parents` to `refname`, at
/// `time` seconds when given so tests can order commits deterministically.
pub fn commit(
    repo: &Repository,
    refname: Option<&str>,
    files: &[(&str, &[u8])],
    parents: &[Oid],
    time: Option<i64>,
) -> Oid {
    let sig = match time {
        Some(t) => Signature::new("Test", "test@example.com", &Time::new(t, 0)).unwrap(),
        None => Signature::now("Test", "test@example.com").unwrap(),
    };
    let base = parents
        .first()
        .map(|p| repo.find_commit(*p).unwrap().tree().unwrap());
    let mut builder = repo.treebuilder(base.as_ref()).unwrap();
    for (name, content) in files {
        let blob = repo.blob(content).unwrap();
        builder.insert(name, blob, 0o100644).unwrap();
    }
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let parents: Vec<_> = parents
        .iter()
        .map(|p| repo.find_commit(*p).unwrap())
        .collect();
    let parents: Vec<_> = parents.iter().collect();
    repo.commit(refname, &sig, &sig, "commit", &tree, &parents)
        .unwrap()
}

/// A non-bare repository with one empty commit on `HEAD`.
pub fn init_repo() -> (TempDir, Repository) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    commit(&repo, Some("HEAD"), &[], &[], None);
    (dir, repo)
}

/// `main -> .claude -> .claude/nested`, each served from a bare `file://`
/// clone, with `branch` on the main repo's HEAD. Two levels, since the
/// moved pointers sit at different depths.
#[cfg(test)]
pub(crate) fn repo_with_nested_submodules(branch: &str, outer_path: &Path) -> Vec<TempDir> {
    fn commit_all(dir: &Path, message: &str) {
        run_git(dir, &["add", "-A"]);
        run_git(
            dir,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "-qm",
                message,
            ],
        );
    }
    fn seed(name: &str) -> TempDir {
        let dir = TempDir::new().unwrap();
        run_git(dir.path(), &["init", "-q", "."]);
        std::fs::write(dir.path().join(format!("{name}.md")), format!("{name}\n")).unwrap();
        commit_all(dir.path(), "init");
        dir
    }
    fn bare_url(src: &Path, dirs: &mut Vec<TempDir>) -> String {
        let parent = TempDir::new().unwrap();
        let bare = parent.path().join("repo.git");
        run_git(
            parent.path(),
            &[
                "clone",
                "--bare",
                "-q",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        dirs.push(parent);
        format!("file://{}", bare.display())
    }
    fn add_submodule(repo: &Path, url: &str, path: &Path) {
        run_git_os(
            repo,
            [
                OsStr::new("-c"),
                OsStr::new("protocol.file.allow=always"),
                OsStr::new("submodule"),
                OsStr::new("add"),
                OsStr::new("-q"),
                OsStr::new("--name"),
                OsStr::new("fixture"),
                OsStr::new(url),
                path.as_os_str(),
            ],
        );
        commit_all(repo, "add submodule");
    }

    let mut dirs = Vec::new();
    let inner = seed("inner");
    let inner_url = bare_url(inner.path(), &mut dirs);
    let mid = seed("mid");
    add_submodule(mid.path(), &inner_url, Path::new("nested"));
    let mid_url = bare_url(mid.path(), &mut dirs);
    let repo = seed("README");
    add_submodule(repo.path(), &mid_url, outer_path);
    run_git(repo.path(), &["branch", branch]);
    dirs.insert(0, repo);
    dirs.extend([inner, mid]);
    dirs
}
