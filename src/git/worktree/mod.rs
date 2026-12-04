//! `GitWorktree`: repository discovery and the worktree lifecycle. Creation,
//! branch operations and relocation live in the submodules.

mod branch;
mod create;
mod relocate;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use super::error::{GitError, Result};
use super::open_repo_at;
use super::template::{resolve_template, TemplateVars};

/// Remote assumed when no candidate remote can be picked from local refs.
const FETCH_REMOTE: &str = "origin";

/// Bound for local metadata mutations that normally take milliseconds but can
/// hang on a stalled filesystem.
const WORKTREE_MUTATION_TIMEOUT: Duration = Duration::from_secs(30);
const MUTATION_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Reason on every aoe-created worktree lock. The lock keeps a `git worktree
/// prune` run from a context that cannot see this checkout (a sibling sandbox,
/// or the host) from reaping its admin entry (#2414); aoe unlocks before every
/// intentional remove or move.
const WORKTREE_LOCK_REASON: &str = "aoe-managed worktree (prevents cross-boundary prune)";

/// File in a worktree's admin directory marking a purge in progress. Listings skip a marked
/// worktree so no session can adopt it; its lock and git's dirty refusal are untouched.
const PURGE_MARKER: &str = "aoe-purge";
const PURGE_CLAIM: &str = "aoe-purge.claim";

/// An `flock` on a marked worktree's claim file, held by whoever is finishing its purge. A marked
/// worktree whose claim is free was abandoned.
pub struct PurgeClaim {
    _lock: std::fs::File,
}

#[derive(Default)]
pub(crate) struct WorktreeCreation {
    pub branch_created: bool,
    pub checkout_created: bool,
}
#[derive(Clone)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub is_detached: bool,
}

pub struct GitWorktree {
    pub repo_path: PathBuf,
    /// Whether `create_worktree` runs `git submodule update --init --recursive`.
    init_submodules: bool,
    /// `-c key=value` flags for that command. Fixtures use it to allow the
    /// `file://` transport per command instead of mutating process env (#2863).
    #[cfg(test)]
    submodule_config: Vec<String>,
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid path").into())
}

fn command_failed(output: &Output) -> GitError {
    GitError::WorktreeCommandFailed(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

/// Runs a bounded git command in `cwd`, turning a timeout or non-zero exit
/// into `WorktreeCommandFailed`.
fn run_bounded<const N: usize, S: AsRef<OsStr>>(
    cwd: &Path,
    args: [S; N],
    what: &str,
) -> Result<Output> {
    let Some(output) = super::command::run_git_with_timeout(cwd, args, WORKTREE_MUTATION_TIMEOUT)?
    else {
        return Err(GitError::WorktreeCommandFailed(format!(
            "`{what}` timed out after {}s",
            WORKTREE_MUTATION_TIMEOUT.as_secs()
        )));
    };
    if !output.status.success() {
        return Err(command_failed(&output));
    }
    Ok(output)
}

impl GitWorktree {
    pub fn new(repo_path: PathBuf) -> Result<Self> {
        if !Self::is_git_repo(&repo_path) {
            return Err(GitError::NotAGitRepo);
        }
        Ok(Self {
            repo_path,
            init_submodules: true,
            #[cfg(test)]
            submodule_config: Vec::new(),
        })
    }

    pub fn with_init_submodules(mut self, init_submodules: bool) -> Self {
        self.init_submodules = init_submodules;
        self
    }

    /// Lets this instance's submodule update use `file://` URLs, which git
    /// blocks by default (CVE-2022-39253).
    #[cfg(test)]
    pub(crate) fn allow_submodule_file_transport(mut self) -> Self {
        self.submodule_config
            .push("protocol.file.allow=always".to_string());
        self
    }

    pub fn is_git_repo(path: &Path) -> bool {
        open_repo_at(path).is_ok()
            || Self::find_main_repo_from_linked_worktree_gitfile(path).is_some()
    }

    pub fn is_bare_repo(path: &Path) -> bool {
        open_repo_at(path).is_ok_and(|repo| repo.is_bare())
    }

    pub fn find_main_repo(path: &Path) -> Result<PathBuf> {
        // Opening a linked worktree parses the shared repo config, which is costly in a repo
        // with many worktrees, so read the gitdir file first.
        if let Some(main_repo) = Self::find_main_repo_from_linked_worktree_gitfile(path) {
            return Ok(main_repo);
        }
        let repo = open_repo_at(path).map_err(|_| GitError::NotAGitRepo)?;
        // libgit2 takes the workdir from the admin dir, so check against the path opened,
        // and keep that path when the link is rejected.
        if let Some(main_repo) = Self::find_main_repo_from_worktree_gitdir(repo.path()) {
            return Ok(if Self::admin_points_back_to(repo.path(), path) {
                main_repo
            } else {
                path.to_path_buf()
            });
        }
        if let Some(workdir) = repo.workdir() {
            return Ok(workdir.to_path_buf());
        }
        let bare_repo_path = repo.path().to_path_buf();
        let parent_dir = bare_repo_path.parent().ok_or(GitError::NotAGitRepo)?;
        // A bare repo named `.git`, or a `.git` file (`gitdir: ./.bare`) beside
        // it, marks the parent as the project root. `is_file`, because tools
        // such as opencode create stray `.git/` directories wherever they run.
        if bare_repo_path.file_name() == Some(OsStr::new(".git"))
            || parent_dir.join(".git").is_file()
        {
            return Ok(parent_dir.to_path_buf());
        }
        Ok(bare_repo_path)
    }

    /// Resolves `<path>/.git` (a `gitdir:` file) pointing into
    /// `.../worktrees/<name>` to its repository root, without walking up.
    fn find_main_repo_from_linked_worktree_gitfile(path: &Path) -> Option<PathBuf> {
        let dir = if path.is_file() { path.parent()? } else { path };
        let git_file = dir.join(".git");
        if !git_file.is_file() {
            return None;
        }
        let content = std::fs::read_to_string(&git_file).ok()?;
        Self::find_main_repo_from_worktree_gitdir(&Self::gitfile_target(dir, &content)?)
    }

    /// The canonical gitdir a `.git` file at `dir` with `content` points to.
    pub(crate) fn gitfile_target(dir: &Path, content: &str) -> Option<PathBuf> {
        let gitdir = content
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:").map(str::trim))?;
        let gitdir = dir.join(gitdir).canonicalize().ok()?;
        let linked = gitdir.parent().and_then(Path::file_name) == Some(OsStr::new("worktrees"));
        (!linked || Self::admin_points_back_to(&gitdir, dir)).then_some(gitdir)
    }

    /// Whether the admin dir's `gitdir` file names `<workdir>/.git`. A worktree is
    /// mounted read-write into a sandbox, so its own `gitdir:` line proves nothing:
    /// only the admin dir, outside that mount, can vouch that the link is real.
    pub(super) fn admin_points_back_to(admin: &Path, workdir: &Path) -> bool {
        let Ok(raw) = std::fs::read_to_string(admin.join("gitdir")) else {
            return false;
        };
        let back = Path::new(raw.trim());
        let back = if back.is_absolute() {
            back.to_path_buf()
        } else {
            admin.join(back)
        };
        let git_file = workdir.join(".git");
        matches!(
            (Self::without_final_link(&back), Self::without_final_link(&git_file)),
            (Some(a), Some(b)) if a == b
        )
    }

    /// `path` with its parent canonicalized and its last component left alone, so a
    /// `.git` symlink to another worktree's gitfile does not borrow that file's identity.
    fn without_final_link(path: &Path) -> Option<PathBuf> {
        Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
    }

    /// The main repo of a linked worktree's canonical `gitdir`, or `None` if it is not one.
    pub(crate) fn find_main_repo_from_worktree_gitdir(gitdir: &Path) -> Option<PathBuf> {
        let worktrees_dir = gitdir.parent()?;
        if worktrees_dir.file_name() != Some(OsStr::new("worktrees")) {
            return None;
        }
        let git_or_bare_dir = worktrees_dir.parent()?;
        let parent_dir = git_or_bare_dir.parent()?;
        if git_or_bare_dir.file_name() == Some(OsStr::new(".git"))
            || parent_dir.join(".git").is_file()
        {
            return Some(parent_dir.to_path_buf());
        }
        Some(git_or_bare_dir.to_path_buf())
    }

    /// Prune stale worktree entries whose directories no longer exist on disk.
    pub fn prune_worktrees(&self) -> Result<()> {
        let output = super::command::run_git(&self.repo_path, ["worktree", "prune"])?;
        if !output.status.success() {
            return Err(command_failed(&output));
        }
        Ok(())
    }

    /// Lock `path`'s admin entry (see `WORKTREE_LOCK_REASON`). A failure only
    /// forfeits prune protection, so callers surface it as a warning.
    pub fn lock_worktree(&self, path: &Path) -> Result<()> {
        run_bounded(
            &self.repo_path,
            [
                "worktree",
                "lock",
                "--reason",
                WORKTREE_LOCK_REASON,
                path_str(path)?,
            ],
            "git worktree lock",
        )
        .map(drop)
    }

    fn purge_marker(path: &Path) -> Result<PathBuf> {
        crate::git::cleanup::read_linked_worktree_gitdir(path)
            .map(|admin| admin.join(PURGE_MARKER))
            .ok_or_else(|| GitError::WorktreeNotFound(path.to_path_buf()))
    }

    /// Hide `path` from `list_worktrees` while its purge runs, owned by the returned claim.
    pub fn mark_purging(path: &Path) -> Result<PurgeClaim> {
        let claim = Self::claim_purge(path)?;
        std::fs::write(Self::purge_marker(path)?, "")?;
        Ok(claim)
    }

    fn claim_purge(path: &Path) -> Result<PurgeClaim> {
        use fs2::FileExt;
        let claim_path = Self::purge_marker(path)?.with_file_name(PURGE_CLAIM);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(claim_path)?;
        lock.try_lock_exclusive().map_err(|_| {
            GitError::WorktreeCommandFailed(format!(
                "{} is being purged by another process",
                path.display()
            ))
        })?;
        Ok(PurgeClaim { _lock: lock })
    }

    /// A child forked by a concurrent test can hold a dropped claim's descriptor until it execs.
    #[cfg(test)]
    pub(crate) fn await_purge_released(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while Self::claim_purge(path).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "purge claim never released"
            );
            std::thread::yield_now();
        }
    }

    /// Claims a marked worktree whose purge was abandoned, or `None` if its purge is live or it is
    /// no longer marked.
    pub fn claim_abandoned_purge(path: &Path) -> Option<PurgeClaim> {
        let claim = Self::claim_purge(path).ok()?;
        Self::is_purging(path).then_some(claim)
    }

    pub fn unmark_purging(path: &Path) -> Result<()> {
        match std::fs::remove_file(Self::purge_marker(path)?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Whether `path` is in or under a checkout marked for purging, including through a nested repo.
    pub(crate) fn is_within_purging(path: &Path) -> bool {
        path.ancestors().any(Self::is_purging)
    }

    pub(crate) fn is_purging(path: &Path) -> bool {
        Self::purge_marker(path).is_ok_and(|marker| marker.exists())
    }

    /// Unlock `path`'s admin entry, best-effort and idempotent. Must precede
    /// `git worktree remove`/`move` (both refuse a locked tree) and any prune
    /// meant to reap the entry. Works from the admin side even when the
    /// checkout is gone; a non-zero exit is expected and logged at DEBUG.
    pub fn unlock_worktree(&self, path: &Path) {
        let Some(path_str) = path.to_str() else {
            return;
        };
        let _ = super::command::run_git_quiet_with_timeout(
            &self.repo_path,
            ["worktree", "unlock", path_str],
            WORKTREE_MUTATION_TIMEOUT,
        );
    }

    /// Rewrite a worktree's absolute `gitdir:` pointer as a relative one, so
    /// the checkout still resolves when mounted elsewhere (e.g. in a container).
    fn convert_git_file_to_relative(worktree_path: &Path) -> Result<()> {
        let git_file = worktree_path.join(".git");
        if !git_file.is_file() {
            return Ok(());
        }
        let content = std::fs::read_to_string(&git_file)?;
        let Some(gitdir_line) = content.lines().find(|l| l.starts_with("gitdir:")) else {
            return Ok(());
        };
        let absolute_path = Path::new(gitdir_line.trim_start_matches("gitdir:").trim());
        if absolute_path.is_relative() {
            return Ok(());
        }
        let worktree_canonical = worktree_path.canonicalize()?;
        let gitdir_canonical = absolute_path.canonicalize()?;
        if let Some(relative) = Self::diff_paths(&gitdir_canonical, &worktree_canonical) {
            std::fs::write(&git_file, format!("gitdir: {}\n", relative.display()))?;
        }
        Ok(())
    }

    /// Rewrite a relative `gitdir:` pointer as an absolute one, for git versions
    /// whose `worktree move` validation cannot follow a relative pointer.
    /// Returns the original file bytes when it rewrote, so a failed move can
    /// restore them. A pointer that does not resolve is left for git to report.
    fn convert_git_file_to_absolute(worktree_path: &Path) -> Result<Option<Vec<u8>>> {
        let git_file = worktree_path.join(".git");
        if !git_file.is_file() {
            return Ok(None);
        }
        let Some(gitdir) = crate::git::cleanup::read_linked_worktree_gitdir(worktree_path) else {
            return Ok(None);
        };
        let Ok(absolute) = gitdir.canonicalize() else {
            return Ok(None);
        };
        let original = std::fs::read(&git_file)?;
        let mut pointer = b"gitdir: ".to_vec();
        pointer.extend_from_slice(absolute.as_os_str().as_encoded_bytes());
        pointer.push(b'\n');
        if pointer == original {
            return Ok(None);
        }
        // An exclusive, uniquely named temp file renamed into place keeps `.git`
        // whole if the write fails, and never touches a file already in the checkout.
        let mut tmp = tempfile::NamedTempFile::new_in(worktree_path)?;
        std::io::Write::write_all(&mut tmp, &pointer)?;
        tmp.persist(&git_file).map_err(|e| e.error)?;
        Ok(Some(original))
    }

    /// Relative path from `base` to `target`.
    pub(crate) fn diff_paths(target: &Path, base: &Path) -> Option<PathBuf> {
        let mut target_components = target.components().peekable();
        let mut base_components = base.components().peekable();
        while let (Some(t), Some(b)) = (target_components.peek(), base_components.peek()) {
            if t != b {
                break;
            }
            target_components.next();
            base_components.next();
        }
        let mut result: PathBuf = base_components.map(|_| "..").collect();
        result.extend(target_components);
        Some(result)
    }

    pub fn list_worktrees(&self) -> Result<Vec<WorktreeEntry>> {
        self.worktree_entries(false)
    }

    /// Also lists marked worktrees whose purge was abandoned, for cleanup to finish.
    pub fn list_worktrees_with_abandoned_purges(&self) -> Result<Vec<WorktreeEntry>> {
        self.worktree_entries(true)
    }

    fn worktree_entries(&self, include_abandoned: bool) -> Result<Vec<WorktreeEntry>> {
        let repo = open_repo_at(&self.repo_path)?;
        let mut entries = vec![];
        // Bare repos have no main worktree, only linked ones.
        if !repo.is_bare() {
            entries.push(WorktreeEntry {
                path: self.repo_path.clone(),
                branch: Self::get_current_branch(&self.repo_path).ok(),
                is_detached: repo.head_detached()?,
            });
        }
        for name in repo.worktrees()?.iter().filter_map(|r| r.ok().flatten()) {
            let Ok(wt) = repo.find_worktree(name) else {
                continue;
            };
            let Ok(path) = wt.path().canonicalize() else {
                continue;
            };
            if Self::is_purging(&path) && !(include_abandoned && Self::claim_purge(&path).is_ok()) {
                continue;
            }
            entries.push(WorktreeEntry {
                branch: Self::get_current_branch(&path).ok(),
                path,
                is_detached: false,
            });
        }
        Ok(entries)
    }

    /// Worktrees of the repo containing `path` that have a branch checked
    /// out, the main checkout included. Detached ones cannot be attached by branch.
    pub fn list_branch_worktrees_at(path: &Path) -> Result<Vec<WorktreeEntry>> {
        let worktrees = Self::new(Self::find_main_repo(path)?)?.list_worktrees()?;
        Ok(worktrees
            .into_iter()
            .filter(|wt| !wt.is_detached && wt.branch.as_deref().is_some_and(|b| b != "HEAD"))
            .collect())
    }

    pub fn remove_worktree(&self, path: &Path, force: bool) -> Result<()> {
        if !path.exists() {
            return Err(GitError::WorktreeNotFound(path.to_path_buf()));
        }
        // A single `--force` does not override a lock.
        self.unlock_worktree(path);
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(path_str(path)?);
        let output = super::command::run_git_throttled(&self.repo_path, &args)?;
        if !output.status.success() {
            return Err(command_failed(&output));
        }
        Ok(())
    }

    pub fn compute_path(&self, branch: &str, template: &str, session_id: &str) -> Result<PathBuf> {
        let vars = TemplateVars {
            repo_name: self
                .repo_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("repo")
                .to_string(),
            branch: branch.to_string(),
            session_id: session_id.to_string(),
            base_path: self.repo_path.clone(),
        };
        resolve_template(template, &vars)
    }

    pub fn get_current_branch(path: &Path) -> Result<String> {
        let repo = open_repo_at(path)?;
        let head = repo.head()?;
        head.shorthand()
            .map(str::to_string)
            .map_err(|_| GitError::NotAGitRepo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_support::{init_repo, run_git};
    use tempfile::TempDir;

    /// `.bare/` with `.git` containing `gitdir: ./.bare` and a `main` worktree.
    fn linked_bare_layout() -> TempDir {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join(".bare");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        crate::git::test_support::commit(&repo, Some("HEAD"), &[], &[], None);
        std::fs::write(dir.path().join(".git"), "gitdir: ./.bare\n").unwrap();
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                dir.path().join("main").to_str().unwrap(),
                "HEAD",
            ],
        );
        dir
    }

    /// Bare repo stored directly as `<tmp>/.git` with a `main` worktree.
    fn dot_git_bare_layout() -> TempDir {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join(".git");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        crate::git::test_support::commit(&repo, Some("HEAD"), &[], &[], None);
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                dir.path().join("main").to_str().unwrap(),
                "HEAD",
            ],
        );
        dir
    }

    /// `fe/foo.git` bare repo with a `fe/master` worktree on `main`.
    fn sibling_bare_layout() -> (TempDir, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("fe/foo.git");
        std::fs::create_dir_all(&bare).unwrap();
        let repo = git2::Repository::init_bare(&bare).unwrap();
        crate::git::test_support::commit(
            &repo,
            Some("refs/heads/main"),
            &[("README.md", b"hello\n")],
            &[],
            None,
        );
        let worktree = dir.path().join("fe/master");
        run_git(
            &bare,
            &["worktree", "add", worktree.to_str().unwrap(), "main"],
        );
        (dir, bare, worktree)
    }

    /// A bare repo under a parent holding a stray `.git/` directory, as
    /// opencode leaves behind.
    fn bare_under_spurious_git_dir() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/opencode"), "some-sha\n").unwrap();
        let bare = dir.path().join("bare");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        crate::git::test_support::commit(&repo, Some("HEAD"), &[], &[], None);
        run_git(
            &bare,
            &[
                "worktree",
                "add",
                bare.join("main").to_str().unwrap(),
                "HEAD",
            ],
        );
        (dir, bare)
    }

    /// A sandbox mounts its worktree read-write and can rewrite `<worktree>/.git`.
    /// A `gitdir:` line aimed at another host repo's `worktrees/<name>` admin dir
    /// must not make that repo the main repo, whichever way it is read.
    #[cfg(unix)]
    #[test]
    fn rewritten_gitdir_cannot_redirect_the_main_repo() {
        let (real, _repo) = init_repo();
        let real_main = real.path().canonicalize().unwrap();
        let worktree = real.path().join("wt");
        run_git(
            real.path(),
            &["worktree", "add", "-b", "wt", worktree.to_str().unwrap()],
        );
        assert_eq!(GitWorktree::find_main_repo(&worktree).unwrap(), real_main);

        let (victim, _repo) = init_repo();
        let victim_wt = victim.path().join("vwt");
        run_git(
            victim.path(),
            &["worktree", "add", "-b", "vwt", victim_wt.to_str().unwrap()],
        );
        let admin = victim
            .path()
            .canonicalize()
            .unwrap()
            .join(".git/worktrees/vwt");
        assert!(admin.is_dir());

        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        let victim_main = victim.path().canonicalize().unwrap();
        let resolved = GitWorktree::find_main_repo(&worktree).unwrap();
        let victim_wt = victim_wt.canonicalize().unwrap();
        let foreign = |resolved: &Path| resolved == victim_main || resolved == victim_wt;
        assert!(!foreign(&resolved), "redirected to another host repo");
        assert!(GitWorktree::gitfile_target(
            &worktree,
            &std::fs::read_to_string(worktree.join(".git")).unwrap()
        )
        .and_then(|g| GitWorktree::find_main_repo_from_worktree_gitdir(&g))
        .is_none_or(|m| !foreign(&m)));

        // A `.git` that is a symlink to the other worktree's gitfile carries its back-pointer.
        std::fs::remove_file(worktree.join(".git")).unwrap();
        std::os::unix::fs::symlink(victim_wt.join(".git"), worktree.join(".git")).unwrap();
        let resolved = GitWorktree::find_main_repo(&worktree).unwrap();
        assert!(
            !foreign(&resolved),
            "symlinked .git redirected: {resolved:?}"
        );
    }

    #[test]
    fn find_main_repo_resolves_each_layout_without_walking_up() {
        let plain = TempDir::new().unwrap();
        assert!(!GitWorktree::is_git_repo(plain.path()));
        assert!(GitWorktree::find_main_repo(plain.path()).is_err());

        let (regular, _repo) = init_repo();
        let linked = linked_bare_layout();
        let linked_main = linked.path().join("main");
        // Relative pointer, as `create_worktree` leaves it.
        GitWorktree::convert_git_file_to_relative(&linked_main).unwrap();
        let (_sibling, sibling_bare, sibling_wt) = sibling_bare_layout();
        let (_spurious, spurious_bare) = bare_under_spurious_git_dir();
        let dot_git = dot_git_bare_layout();

        let canonical = |p: &Path| p.canonicalize().unwrap();
        let cases: [(&str, PathBuf, PathBuf, bool); 9] = [
            (
                "regular",
                regular.path().to_path_buf(),
                canonical(regular.path()),
                false,
            ),
            (
                "linked bare root",
                linked.path().to_path_buf(),
                canonical(linked.path()),
                true,
            ),
            (
                "linked bare worktree",
                linked_main.clone(),
                canonical(linked.path()),
                true,
            ),
            (
                "dot-git bare root",
                dot_git.path().to_path_buf(),
                canonical(dot_git.path()),
                true,
            ),
            (
                "dot-git bare worktree",
                dot_git.path().join("main"),
                canonical(dot_git.path()),
                true,
            ),
            (
                "sibling bare",
                sibling_bare.clone(),
                canonical(&sibling_bare),
                true,
            ),
            (
                "sibling bare worktree",
                sibling_wt.clone(),
                canonical(&sibling_bare),
                true,
            ),
            (
                "bare under stray .git",
                spurious_bare.clone(),
                canonical(&spurious_bare),
                true,
            ),
            (
                "its worktree",
                spurious_bare.join("main"),
                canonical(&spurious_bare),
                true,
            ),
        ];
        for (label, start, want, bare) in cases {
            assert!(GitWorktree::is_git_repo(&start), "{label}");
            let main = GitWorktree::find_main_repo(&start).unwrap();
            assert_eq!(canonical(&main), want, "{label}");
            assert_eq!(GitWorktree::is_bare_repo(&main), bare, "{label}");
            let git_wt = GitWorktree::new(main).unwrap();
            assert!(!git_wt.list_worktrees().unwrap().is_empty(), "{label}");

            let nested = start.join("nested");
            std::fs::create_dir_all(&nested).unwrap();
            if label.contains("worktree") {
                assert!(!GitWorktree::is_git_repo(&nested), "{label}");
                assert!(GitWorktree::find_main_repo(&nested).is_err(), "{label}");
            }
        }
    }

    #[test]
    fn branch_worktrees_skip_detached_and_resolve_from_linked_path() {
        let (dir, _repo) = init_repo();
        let main = dir.path();
        let feature = TempDir::new().unwrap();
        let detached = TempDir::new().unwrap();
        let feature_path = feature.path().join("wt");
        let detached_path = detached.path().join("wt");
        run_git(
            main,
            &[
                "worktree",
                "add",
                "-b",
                "feat/x",
                feature_path.to_str().unwrap(),
            ],
        );
        run_git(
            main,
            &[
                "worktree",
                "add",
                "--detach",
                detached_path.to_str().unwrap(),
            ],
        );

        let branches = |start: &Path| {
            let mut b: Vec<String> = GitWorktree::list_branch_worktrees_at(start)
                .unwrap()
                .into_iter()
                .filter_map(|wt| wt.branch)
                .collect();
            b.sort();
            b
        };
        let main_branch = GitWorktree::get_current_branch(main).unwrap();
        let mut want = vec![main_branch, "feat/x".to_string()];
        want.sort();
        assert_eq!(branches(main), want);
        assert_eq!(branches(&feature_path), want);
        assert!(GitWorktree::list_branch_worktrees_at(&main.join("missing")).is_err());
    }

    #[test]
    fn create_worktree_in_each_layout() {
        let (regular, _repo) = init_repo();
        let linked = linked_bare_layout();
        let (_sibling, sibling_bare, sibling_wt) = sibling_bare_layout();
        let (_spurious, spurious_bare) = bare_under_spurious_git_dir();

        for (i, (label, start)) in [
            ("regular", regular.path().to_path_buf()),
            ("linked bare root", linked.path().to_path_buf()),
            ("linked bare worktree", linked.path().join("main")),
            ("sibling bare", sibling_bare),
            ("sibling bare worktree", sibling_wt),
            ("bare under stray .git", spurious_bare),
        ]
        .into_iter()
        .enumerate()
        {
            let main = GitWorktree::find_main_repo(&start).unwrap();
            let git_wt = GitWorktree::new(main.clone()).unwrap();
            let template = if GitWorktree::is_bare_repo(&main) {
                "./{branch}"
            } else {
                "./{repo-name}-worktrees/{branch}"
            };
            let new_branch = format!("feat/new-{i}");
            let new_path = git_wt.compute_path(&new_branch, template, "abc").unwrap();
            assert!(
                new_path
                    .to_string_lossy()
                    .contains(&format!("feat-new-{i}")),
                "{label}"
            );
            git_wt
                .create_worktree(&new_branch, &new_path, true, None)
                .unwrap();
            assert!(new_path.join(".git").is_file(), "{label}");

            let repo = open_repo_at(&main).unwrap();
            let tip = repo
                .branches(Some(git2::BranchType::Local))
                .unwrap()
                .find_map(|b| b.ok()?.0.get().target())
                .unwrap();
            let existing = format!("existing-{i}");
            repo.branch(&existing, &repo.find_commit(tip).unwrap(), false)
                .unwrap();
            let existing_path = git_wt.compute_path(&existing, template, "abc").unwrap();
            git_wt
                .create_worktree(&existing, &existing_path, false, None)
                .unwrap();
            assert!(existing_path.join(".git").is_file(), "{label}");
            if label == "linked bare root" {
                assert_eq!(
                    new_path.parent().unwrap().canonicalize().unwrap(),
                    linked.path().canonicalize().unwrap(),
                    "bare layouts keep worktrees inside the project dir"
                );
            }
        }
    }

    /// #2414: the lock keeps a prune that cannot see the checkout from reaping
    /// its admin entry; a checkout deleted out of band is still recreatable.
    #[test]
    fn worktree_lock_survives_prune_and_remove_unlocks() {
        let (dir, repo) = init_repo();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("locked", &head, false).unwrap();
        let git_wt = GitWorktree::new(dir.path().to_path_buf()).unwrap();
        let parent = TempDir::new().unwrap();
        let wt_path = parent.path().join("locked-worktree");
        git_wt
            .create_worktree("locked", &wt_path, false, None)
            .unwrap();

        let admin_dir = dir.path().join(".git/worktrees/locked-worktree");
        assert!(admin_dir.join("locked").exists());
        let hidden = parent.path().join("hidden");
        std::fs::rename(&wt_path, &hidden).unwrap();
        git_wt.prune_worktrees().unwrap();
        assert!(admin_dir.exists());
        std::fs::rename(&hidden, &wt_path).unwrap();

        git_wt.remove_worktree(&wt_path, true).unwrap();
        assert!(!wt_path.exists());
        assert!(!admin_dir.exists());
        assert!(matches!(
            git_wt.remove_worktree(&wt_path, false),
            Err(GitError::WorktreeNotFound(_))
        ));

        git_wt
            .create_worktree("locked", &wt_path, false, None)
            .unwrap();
        std::fs::remove_dir_all(&wt_path).unwrap();
        git_wt
            .create_worktree("locked", &wt_path, false, None)
            .unwrap();
        assert!(wt_path.join(".git").is_file());
    }

    #[test]
    fn only_cleanup_lists_an_abandoned_purge() {
        let (dir, _repo) = init_repo();
        let git_wt = GitWorktree::new(dir.path().to_path_buf()).unwrap();
        let parent = TempDir::new().unwrap();
        let wt_path = parent.path().join("purging");
        git_wt
            .create_worktree("purging", &wt_path, true, None)
            .unwrap();
        let live = GitWorktree::mark_purging(&wt_path).unwrap();
        let listed = |abandoned: bool| {
            let entries = match abandoned {
                true => git_wt.list_worktrees_with_abandoned_purges(),
                false => git_wt.list_worktrees(),
            };
            entries
                .unwrap()
                .iter()
                .any(|entry| entry.branch.as_deref() == Some("purging"))
        };
        assert!(!listed(false) && !listed(true), "a live purge was listed");
        assert!(GitWorktree::claim_abandoned_purge(&wt_path).is_none());

        drop(live);
        GitWorktree::await_purge_released(&wt_path);
        assert!(
            !listed(false) && listed(true),
            "an abandoned purge was not listed"
        );
        let claimed = GitWorktree::claim_abandoned_purge(&wt_path);
        assert!(claimed.is_some());
        assert!(!listed(true), "a claimed purge was listed");
        drop(claimed);

        GitWorktree::unmark_purging(&wt_path).unwrap();
        assert!(GitWorktree::claim_abandoned_purge(&wt_path).is_none());
    }

    /// Every git subprocess reachable from a worktree move or edit is bounded:
    /// the profile-move transaction runs them under app-global locks, so one
    /// hang pins every `aoe` process. Source-level, since a git hang on
    /// metadata is not reproducible in a unit test.
    #[test]
    fn every_worktree_mutation_subprocess_is_bounded() {
        let flat = [
            include_str!("mod.rs"),
            include_str!("branch.rs"),
            include_str!("relocate.rs"),
        ]
        .map(|source| source.split_once("\n#[cfg(test)]\nmod tests").unwrap().0)
        .concat()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
        for (needle, label) in [
            ("\"worktree\", \"lock\"", "git worktree lock"),
            ("\"worktree\", \"unlock\"", "git worktree unlock"),
            ("\"show-ref\", \"--verify\"", "git show-ref --verify"),
            ("\"worktree\", \"move\"", "git worktree move"),
            ("\"branch\", \"-m\"", "git branch -m"),
        ] {
            let at = flat
                .find(needle)
                .unwrap_or_else(|| panic!("{label} not found"));
            let call = flat[..at]
                .rfind("run_")
                .map(|i| &flat[i..])
                .unwrap_or_default();
            assert!(
                call.starts_with("run_git_with_timeout")
                    || call.starts_with("run_git_quiet_with_timeout")
                    || call.starts_with("run_bounded"),
                "{label} must go through a bounded helper, found `{}`",
                call.split('(').next().unwrap_or(call)
            );
        }
    }
}
