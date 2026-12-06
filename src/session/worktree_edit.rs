//! Post-create editing of a managed worktree session's workdir name.
//!
//! A session created in worktree mode bakes its directory name (and,
//! optionally, its branch) at creation time. This module performs the
//! in-place edit the user asks for later: move the worktree directory to a
//! new leaf name and, when opted in, rename the underlying git branch.
//!
//! Design notes (see #1723):
//!   - The new directory is a *sibling-leaf* rename: we keep the existing
//!     parent directory and only swap the final path component. We do NOT
//!     recompute the path from the current config template, because the
//!     random session-id seed used at creation is unrecoverable and the
//!     template may have drifted since, either of which would silently
//!     relocate the session somewhere unexpected.
//!   - Branch rename is opt-in. A session may have already done meaningful
//!     work on its branch (commits, an upstream), so renaming the branch is
//!     a separate, explicit choice from renaming the workdir directory.
//!   - Ordering is branch-rename first, then `git worktree move`. The
//!     filesystem move is the more failure-prone step (open handles, locks),
//!     so it goes last where a best-effort rollback of the branch rename is
//!     a cheap ref operation.

use std::path::{Path, PathBuf};

use crate::containers::{DockerContainer, Probe, Teardown};
use crate::git::error::GitError;
use crate::git::template::sanitize_branch_name;
use crate::git::GitWorktree;
use crate::session::builder::git_sanitize_branch_name;
use crate::session::WorktreeInfo;

/// Derive the worktree directory leaf for a tied session from its title.
///
/// Reuses the creation-time title slugger (`branch_name_from_title`) so a tied
/// rename produces the same leaf the session would have been created with: an
/// accent-folded, lowercased, dash-collapsed single path component. The title
/// slugger preserves '/' as a git namespace separator, so the result is run
/// through `sanitize_branch_name` to fold slashes to dashes, exactly as
/// `resolve_template` does when deriving a leaf from a branch at creation. It
/// never yields an empty string, a path separator, or `.`/`..` (it falls back
/// to `"session"`), so the result is always a safe sibling-leaf name. Feeding
/// it back through [`edit_worktree_workdir`]'s internal sanitizer is idempotent.
pub fn worktree_leaf_from_title(title: &str) -> String {
    sanitize_branch_name(&crate::session::builder::branch_name_from_title(title))
}

/// The path [`edit_worktree_workdir`] would relocate the worktree to for
/// `new_name`, or `None` when `current_path` has no parent to rename within.
///
/// The single source of truth for the sanitizer chain (git-ref sanitizer, then
/// the path-safe one) so [`worktree_move_required`] cannot drift from the
/// operation it gates.
pub(crate) fn target_worktree_path(current_path: &Path, new_name: &str) -> Option<PathBuf> {
    let parent = current_path.parent()?;
    let new_leaf = sanitize_branch_name(&git_sanitize_branch_name(new_name));
    Some(parent.join(new_leaf))
}

/// The tied-rename destination directory for `title`, as a string: the path
/// [`edit_worktree_workdir`] would move `current_path` to, or `current_path`
/// unchanged when it has no parent to rename within.
///
/// Single source for the destination the duplicate-identity check keys on
/// across the CLI, server, and TUI rename paths: it slugs `title` to a
/// sibling leaf ([`worktree_leaf_from_title`]) and resolves the move target
/// ([`target_worktree_path`]), so the uniqueness gate always tests the exact
/// path the directory would land on rather than the row's current path.
pub(crate) fn derived_worktree_path(current_path: &Path, title: &str) -> String {
    let leaf = worktree_leaf_from_title(title);
    target_worktree_path(current_path, &leaf)
        .unwrap_or_else(|| current_path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Whether a workdir edit for `new_name` would actually move the worktree
/// directory.
///
/// Callers must gate [`ensure_sandbox_container_released`] on this. That helper
/// removes a stopped sandbox container to free the bind mount, which is only
/// worth doing when the rename is going to `rename(2)` the directory. Three
/// cases reach these endpoints without moving anything, and each one would
/// otherwise destroy a container for no reason:
///
///   - a name that sanitizes to the leaf the worktree already has,
///   - a no-op edit submitting the current name unchanged,
///   - a branch-only edit (`rename_branch` with the title or name unchanged),
///     which [`edit_worktree_workdir`] handles without touching the path.
///
/// The post-move `discard_sandbox_container_after_move` call already gates on
/// `path != current_path` for the same reason; this is the pre-move half of
/// that rule. See #3171 review.
///
/// An empty name is reported as "no move": `edit_worktree_workdir` rejects it
/// with `EmptyName` before doing anything.
pub fn worktree_move_required(current_path: &Path, new_name: &str) -> bool {
    if new_name.trim().is_empty() {
        return false;
    }
    target_worktree_path(current_path, new_name).is_some_and(|p| p != current_path)
}

/// Whether a workdir edit for `new_name` would actually rename the git branch.
///
/// The single source of truth for the branch-change predicate, mirroring
/// [`worktree_move_required`] for the directory-move half. Callers that need to
/// predict "will this edit rename the branch?" (to gate a running-session
/// check, or to decide whether a structured-view worker must be quiesced) route
/// through this so they cannot drift from [`edit_worktree_workdir`]'s own
/// `branch_changes` decision.
///
/// Applies the same git-ref sanitizer (`git_sanitize_branch_name`) the edit
/// applies to `new_name`, so a raw name that sanitizes to the branch the
/// worktree already has is correctly reported as "no rename". A raw leaf
/// comparison would miss that and over-report a rename.
pub fn worktree_branch_rename_required(
    worktree_info: &WorktreeInfo,
    new_name: &str,
    rename_branch: bool,
) -> bool {
    rename_branch && git_sanitize_branch_name(new_name) != worktree_info.branch
}

/// Release a sandbox session's hold on its worktree directory ahead of a
/// `git worktree move`, and report whether the worktree is *still* held.
///
/// `true` means the caller must refuse the move.
///
/// A sandbox container bind-mounts the worktree dir. `git worktree move`
/// `rename(2)`s that dir, and the mount holder makes the rename fail: as
/// `EBUSY` on Linux, and as `EACCES` ("Permission denied") on Docker
/// Desktop for macOS, where the bind is re-exported through the VM's
/// file-sharing layer. Either way git surfaces `fatal: failed to move`.
///
/// Two cases, and the distinction is the whole point of this function:
///
///   - **Running.** The agent is live in there; we can't yank its mount out
///     from under it. Report held and let the caller tell the user to stop
///     the session first.
///   - **Stopped but still present.** `docker stop` does *not* release the
///     bind on Docker Desktop, so the rename fails exactly as it would
///     against a live container, but there is nothing to protect. Discard
///     the container here, which drops the mount, and report not-held. The
///     container is recreated with the new path on next start (see
///     [`discard_sandbox_container_after_move`], which the caller still
///     invokes post-move and which no-ops as `AlreadyGone` when we got here
///     first).
///
/// Before this, the gate tested `probe_running()` alone, so a session the
/// user had just stopped sailed past it and hit the rename failure the gate
/// exists to prevent: trashing a stopped sandboxed session logged
/// `trash worktree relocation skipped: ... Permission denied` and left the
/// worktree in place until a later daemon reconcile happened to remove the
/// container first. See #1927 follow-up, #2596, and #3171.
///
/// `is_sandboxed` is taken so non-sandbox sessions skip the `docker inspect`
/// subprocess entirely.
///
/// Fails closed on a transient `docker inspect` failure: a [`Probe::Unknown`]
/// answer is treated as "possibly running" and blocks the rename, rather
/// than swallowing the failure into a false negative (`unwrap_or(false)`)
/// that would let the rename proceed against a live container. This function
/// is *the* barrier that stops the failed rename, not a best-effort post-move
/// cleanup.
pub fn ensure_sandbox_container_released(session_id: &str, is_sandboxed: bool) -> bool {
    if !is_sandboxed {
        return false;
    }
    let container = DockerContainer::from_session_id(session_id);
    match container.probe_running() {
        Probe::Running => true,
        Probe::NotRunning => {
            // Stopped, but a surviving container still pins the bind mount.
            // Dropping it now is what makes the rename succeed. Non-force, so a
            // container that came back up between the probe above and here is
            // refused rather than force-killed: only the two server callers hold
            // `instance_lock`, and the CLI, TUI, and trash paths race a daemon
            // reconcile or a Start from the dashboard.
            match container.discard_if_stopped() {
                Teardown::Removed => {
                    tracing::info!(
                        target: "containers.runtime",
                        session = %session_id,
                        "removed stopped sandbox container to release its bind mount before the worktree move"
                    );
                    false
                }
                Teardown::AlreadyGone => false,
                // Couldn't drop it, so assume it still holds the mount and fail the rename with a
                // real reason instead of letting git fail with a bare `Permission denied`.
                Teardown::Failed(e) => {
                    tracing::warn!(
                        target: "containers.runtime",
                        session = %session_id,
                        error = %e,
                        "failed to remove stopped sandbox container before the worktree move; reporting the worktree as held"
                    );
                    true
                }
            }
        }
        Probe::Unknown(e) => {
            tracing::warn!(
                target: "containers.runtime",
                session = %session_id,
                error = %e,
                "docker inspect failed while probing sandbox container for the worktree rename gate; failing closed and reporting the worktree as held to prevent a failed rename against a possibly-live container"
            );
            true
        }
    }
}

/// Drop a sandbox session's container after its worktree directory has been
/// moved by a rename.
///
/// A container's bind mounts and working dir are baked in at creation time
/// (`src/containers/runtime_base.rs`); they do NOT follow a host-side
/// `git worktree move`. `get_container_for_instance` reuses an existing
/// stopped container as-is, so without this the restarted container would
/// still mount (and `cd` into) the old path. [`DockerContainer::discard`]
/// forces a fresh `create` with the new path on next start while preserving
/// the session's named ignore volumes (`target/`, `node_modules/`), so the
/// recreated container re-attaches every cache the move did not move; see
/// [`DockerContainer::remove_stranded_named_ignore_volumes`] for the ones it did.
///
/// No-op for non-sandbox sessions, and commonly a no-op
/// ([`Teardown::AlreadyGone`]) on the sandbox path too: the rename gate
/// ([`ensure_sandbox_container_released`]) already discards a stopped
/// container to free the bind mount, so this call is what covers the
/// remaining case of a container that reappeared, plus callers that reach a
/// rename without passing the gate. Best-effort: a failure is logged, not
/// surfaced, since the
/// rename itself has already succeeded. See #1927 follow-up and #2596.
pub fn discard_sandbox_container_after_move(session_id: &str, is_sandboxed: bool) {
    if !is_sandboxed {
        return;
    }
    let container = DockerContainer::from_session_id(session_id);
    match container.discard() {
        Teardown::Removed => tracing::info!(
            target: "containers.runtime",
            session = %session_id,
            "removed stale sandbox container after worktree move; it will be recreated with the new path on next start"
        ),
        Teardown::AlreadyGone => {}
        Teardown::Failed(e) => tracing::warn!(
            target: "containers.runtime",
            session = %session_id,
            "failed to remove stale sandbox container after worktree move: {e}"
        ),
    }
}

/// Stop, but retain, the container. Run outside UI threads and publication locks.
pub fn stop_sandbox_container(session_id: &str, is_sandboxed: bool) -> anyhow::Result<()> {
    if !is_sandboxed {
        return Ok(());
    }
    let container = DockerContainer::from_session_id(session_id);
    match container.probe_running() {
        Probe::NotRunning => return Ok(()),
        Probe::Running => {}
        Probe::Unknown(error) => {
            tracing::warn!(target: "containers.runtime", session = %session_id,
                "container state is unknown; attempting stop: {error}");
        }
    }
    match container.stop() {
        Ok(()) | Err(crate::containers::error::DockerError::ContainerNotFound(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Stop, but retain, the container this row pinned. Unpinned or replaced containers are
/// left running rather than guessed from the current runtime configuration.
pub(crate) fn stop_pinned_sandbox_container(row: &super::Instance) -> anyhow::Result<()> {
    if !row.is_sandboxed() {
        return Ok(());
    }
    let recorded = row
        .sandbox_info
        .as_ref()
        .and_then(|s| s.container_id.as_deref());
    match &row.sandbox_pin {
        Some(pin) if recorded == Some(pin.container_id.as_str()) => {
            pin.runtime.stop_container(&pin.container_id)
        }
        _ => {
            tracing::warn!(target: "containers.runtime", session = %row.id,
                "sandbox container target is not pinned; leaving it running");
            Ok(())
        }
    }
}

/// Inputs for an in-place worktree workdir edit.
pub struct WorktreeEditRequest<'a> {
    /// The session's current worktree metadata.
    pub worktree_info: &'a WorktreeInfo,
    /// The session's current `project_path` (the worktree directory).
    pub current_path: &'a Path,
    /// User-supplied new workdir name (raw; sanitized here).
    pub new_name: &'a str,
    /// Whether to also rename the git branch to match the new name.
    pub rename_branch: bool,
}

/// Result of a successful edit: the values the caller must persist.
#[derive(Debug)]
pub struct WorktreeEditOutcome {
    /// New worktree directory; assign to `Instance.project_path`.
    pub new_path: PathBuf,
    /// `Some(new_branch)` when the branch was renamed; assign to
    /// `worktree_info.branch`. `None` means the branch was left untouched.
    pub new_branch: Option<String>,
    /// Set when the directory moved but git is degraded there; says how to repair it.
    pub warning: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorktreeEditError {
    #[error("this worktree is not managed by aoe; its workdir name cannot be edited")]
    NotManaged,
    #[error("the new workdir name is empty")]
    EmptyName,
    #[error("the workdir name is unchanged")]
    Unchanged,
    #[error("cannot determine the parent directory of {}", .0.display())]
    NoParent(PathBuf),
    #[error("the current worktree directory {} does not exist", .0.display())]
    SourceMissing(PathBuf),
    #[error("a directory already exists at {}", .0.display())]
    TargetExists(PathBuf),
    #[error("branch '{0}' already exists")]
    BranchExists(String),
    #[error(
        "worktree move failed ({move_err}), and rolling the branch rename back to '{branch}' also failed ({rollback_err}); the repo may be left on the new branch"
    )]
    RollbackFailed {
        move_err: String,
        rollback_err: String,
        branch: String,
    },
    #[error(transparent)]
    Git(#[from] GitError),
}

/// Validate and apply an in-place worktree workdir edit.
///
/// On success the git side effects (optional branch rename, directory move)
/// have already been applied; the returned [`WorktreeEditOutcome`] carries
/// the values the caller must persist to storage and in-memory state. On
/// error nothing is left partially applied: a failed directory move rolls
/// back any branch rename performed in the same call.
pub fn edit_worktree_workdir(
    req: WorktreeEditRequest,
) -> Result<WorktreeEditOutcome, WorktreeEditError> {
    edit_worktree_workdir_in(req, None)
}

pub(crate) fn edit_worktree_workdir_in(
    req: WorktreeEditRequest,
    verified_repo: Option<&GitWorktree>,
) -> Result<WorktreeEditOutcome, WorktreeEditError> {
    if !req.worktree_info.managed_by_aoe {
        return Err(WorktreeEditError::NotManaged);
    }
    if req.new_name.trim().is_empty() {
        return Err(WorktreeEditError::EmptyName);
    }

    // The new branch name uses the same git-ref sanitizer as creation; the directory leaf uses the
    // path-safe sanitizer (slashes become dashes), mirroring how `resolve_template` derives a leaf
    // from a branch.
    let new_branch = git_sanitize_branch_name(req.new_name);

    let new_path = target_worktree_path(req.current_path, req.new_name)
        .ok_or_else(|| WorktreeEditError::NoParent(req.current_path.to_path_buf()))?;

    let branch_changes =
        worktree_branch_rename_required(req.worktree_info, req.new_name, req.rename_branch);
    let path_changes = new_path != req.current_path;
    if !branch_changes && !path_changes {
        return Err(WorktreeEditError::Unchanged);
    }

    let recorded_repo;
    let git = match verified_repo {
        Some(git) => git,
        None => {
            recorded_repo = GitWorktree::new(PathBuf::from(&req.worktree_info.main_repo_path))?;
            &recorded_repo
        }
    };
    check_worktree_edit_target(
        git,
        req.current_path,
        &new_path,
        branch_changes.then_some(new_branch.as_str()),
    )?;

    // Branch first: a ref rename is cheap to undo if the directory move
    // (the riskier step) then fails.
    let mut renamed_branch = false;
    if branch_changes {
        git.rename_branch(&req.worktree_info.branch, &new_branch)?;
        renamed_branch = true;
    }

    let mut warning = None;
    if path_changes {
        match git.move_worktree(req.current_path, &new_path) {
            Ok(moved) => {
                warning = moved.into_warning();
                if let Some(warning) = &warning {
                    tracing::warn!(target: "git.worktree", to = %new_path.display(), "worktree edit left git degraded: {warning}");
                }
            }
            Err(e) => {
                if renamed_branch {
                    if let Err(rollback) = git.rename_branch(&new_branch, &req.worktree_info.branch)
                    {
                        tracing::error!(
                            target: "git.worktree",
                            new = %new_branch,
                            old = %req.worktree_info.branch,
                            "worktree edit: branch-rename rollback failed after move error: {rollback}"
                        );
                        // The repo is now on `new_branch` with the directory still at its old path.
                        return Err(WorktreeEditError::RollbackFailed {
                            move_err: e.to_string(),
                            rollback_err: rollback.to_string(),
                            branch: new_branch.clone(),
                        });
                    }
                }
                return Err(e.into());
            }
        }
    }

    Ok(WorktreeEditOutcome {
        new_path,
        new_branch: renamed_branch.then_some(new_branch),
        warning,
    })
}

pub(crate) fn check_worktree_edit_target(
    git: &GitWorktree,
    current: &Path,
    target: &Path,
    new_branch: Option<&str>,
) -> Result<(), WorktreeEditError> {
    if !current.exists() {
        return Err(WorktreeEditError::SourceMissing(current.to_owned()));
    }
    if let Some(branch) = new_branch {
        if git.branch_exists(branch)? {
            return Err(WorktreeEditError::BranchExists(branch.to_owned()));
        }
    }
    if target != current && target.exists() {
        return Err(WorktreeEditError::TargetExists(target.to_owned()));
    }
    Ok(())
}

/// Rename a managed branch without moving its directory or touching its files.
/// The caller holds the session identity and lifecycle locks and persists the result.
pub fn rename_worktree_branch(
    info: &WorktreeInfo,
    path: &Path,
    branch: &str,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        info.managed_by_aoe,
        "Branch-only rename requires a managed worktree"
    );
    anyhow::ensure!(
        !branch.is_empty() && branch.trim() == branch && !branch.starts_with('-'),
        "Provide an exact Git branch name"
    );
    anyhow::ensure!(
        git2::Reference::is_valid_name(&format!("refs/heads/{branch}")),
        "Provide an exact valid Git branch name"
    );
    let git = GitWorktree::new(PathBuf::from(&info.main_repo_path))?;
    let canonical = path.canonicalize()?;
    anyhow::ensure!(
        Path::new(&info.main_repo_path).canonicalize()? != canonical,
        "The main checkout cannot be renamed as a task"
    );
    let worktrees = git.list_worktrees()?;
    anyhow::ensure!(
        worktrees.iter().any(
            |wt| wt.path.canonicalize().ok().as_ref() == Some(&canonical)
                && wt.branch.as_deref() == Some(&info.branch)
        ),
        "Worktree path or branch no longer matches session metadata"
    );
    anyhow::ensure!(
        GitWorktree::get_current_branch(path)? == info.branch,
        "Worktree branch changed; refresh session metadata before renaming"
    );
    if branch == info.branch {
        return Ok(false);
    }
    let protected = git.protected_default_branch_names()?;
    anyhow::ensure!(
        !["main", "master"].contains(&info.branch.as_str()) && !protected.contains(&info.branch),
        "The default branch cannot be renamed as a task"
    );
    anyhow::ensure!(
        !worktrees.iter().any(|wt| {
            wt.branch.as_deref() == Some(&info.branch)
                && wt.path.canonicalize().ok().as_ref() != Some(&canonical)
        }),
        "Source branch is shared by another Git worktree"
    );
    anyhow::ensure!(
        !git.branch_exists(branch)?,
        "Target branch already exists: {branch}"
    );
    git.rename_branch(&info.branch, branch)?;
    Ok(true)
}

/// Roll back a branch rename only while the worktree still uses the renamed branch.
pub fn rollback_worktree_branch(
    info: &WorktreeInfo,
    path: &Path,
    renamed_branch: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        GitWorktree::get_current_branch(path)? == renamed_branch,
        "Worktree branch changed concurrently; refusing branch rollback"
    );
    GitWorktree::new(PathBuf::from(&info.main_repo_path))?
        .rename_branch(renamed_branch, &info.branch)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Timestamp;

    #[test]
    fn pinned_stop_targets_only_the_recorded_container() {
        // (sandboxed, pin id, recorded id, runtime exit, runtime stderr, expect call, expect ok)
        let cases = [
            (true, Some("c1"), Some("c1"), 0, "", true, true),
            (
                true,
                Some("c1"),
                Some("c1"),
                1,
                "Error: No such container: c1",
                true,
                true,
            ),
            (
                true,
                Some("c1"),
                Some("c1"),
                1,
                "permission denied",
                true,
                false,
            ),
            (true, None, Some("c1"), 0, "", false, true),
            (true, Some("c1"), Some("c2"), 0, "", false, true),
            (false, Some("c1"), Some("c1"), 0, "", false, true),
        ];
        for (sandboxed, pinned, recorded, code, stderr, called, ok) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (pin, calls) = crate::session::test_support::fake_sandbox_pin(
                dir.path(),
                pinned.unwrap_or("c1"),
                code,
                stderr,
            );
            let mut row = crate::session::Instance::new("pinned stop", "/tmp/p");
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: sandboxed,
                container_id: recorded.map(Into::into),
                image: "img".into(),
                container_name: "aoe-pinned".into(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            row.sandbox_pin = pinned.map(|_| pin);
            let result = stop_pinned_sandbox_container(&row);
            let label = format!("{sandboxed} {pinned:?} {recorded:?} {code} {stderr}");
            assert_eq!(result.is_ok(), ok, "{label}");
            let log = std::fs::read_to_string(&calls).unwrap_or_default();
            assert_eq!(
                log.trim(),
                if called {
                    "inspect --format {{json .Config.Entrypoint}}|{{json .HostConfig.Init}}|{{json .Config.StopTimeout}}|{{json .State.Pid}} c1\nstop c1"
                } else {
                    ""
                },
                "{label}"
            );
        }
    }

    fn wt_info(branch: &str, main_repo: &str, managed: bool) -> WorktreeInfo {
        WorktreeInfo {
            branch: branch.to_string(),
            main_repo_path: main_repo.to_string(),
            managed_by_aoe: managed,
            created_at: Timestamp::now(),
            base_branch: None,
        }
    }

    /// The gate that keeps `ensure_sandbox_container_released` (which discards a
    /// stopped container) from firing for a rename that never moves the
    /// directory. Before this, a no-op or branch-only edit destroyed a stopped
    /// sandbox container while leaving the worktree exactly where it was, on all
    /// five gates. Flagged by CodeRabbit on #3171.
    #[test]
    fn worktree_move_required_only_when_the_leaf_changes() {
        let cur = Path::new("/repos/wt/feature-login");

        // A genuinely different name relocates the directory.
        assert!(worktree_move_required(cur, "feature-logout"));

        // The name the worktree already has: no move, so no container discard.
        // This is also the branch-only shape, which reaches these endpoints with
        // the name unchanged and `rename_branch` set; `edit_worktree_workdir`
        // renames the ref without touching the path.
        assert!(!worktree_move_required(cur, "feature-login"));

        // Sanitizes to the current leaf, so still no move. This is the case a
        // raw string comparison against the leaf would miss: the path-safe
        // sanitizer folds '/' to '-', landing back on the leaf already on disk.
        assert!(!worktree_move_required(cur, "feature/login"));

        // Neither sanitizer lowercases (verified against the chain, not
        // assumed), so a case change is a real relocation and must NOT be
        // treated as a no-op.
        assert!(worktree_move_required(cur, "Feature Login"));

        // Empty is rejected upstream with `EmptyName`; nothing moves.
        assert!(!worktree_move_required(cur, ""));
        assert!(!worktree_move_required(cur, "   "));

        // No parent to rename within.
        assert!(!worktree_move_required(Path::new("/"), "anything"));
    }

    /// `worktree_move_required` must agree with `edit_worktree_workdir`'s own
    /// `path_changes` decision, since it exists purely to predict it. Both now
    /// route through `target_worktree_path`, and this pins that they stay
    /// routed through it: a drift here silently re-opens the bug above.
    #[test]
    fn worktree_move_required_agrees_with_the_target_path_it_gates() {
        let cur = Path::new("/repos/wt/feature-login");
        for name in [
            "feature-logout",
            "feature-login",
            "feature/login",
            "Feature Login",
            "wild  name",
        ] {
            let target = target_worktree_path(cur, name).expect("has a parent");
            assert_eq!(
                worktree_move_required(cur, name),
                target != cur,
                "disagreement for {name:?}: target resolved to {}",
                target.display()
            );
        }
    }

    /// `worktree_branch_rename_required` is the branch-half counterpart of
    /// `worktree_move_required`, and must agree with the `branch_changes`
    /// decision `edit_worktree_workdir` actually makes: `rename_branch` armed
    /// AND the git-ref-sanitized name differing from the current branch. The
    /// sanitizer step is the point a raw leaf comparison would get wrong.
    #[test]
    fn worktree_branch_rename_required_matches_the_sanitized_branch_change() {
        let info = wt_info("feature/login", "/tmp/repo", true);
        let cases = [
            // rename_branch off: never a rename, whatever the name.
            ("feature/logout", false, false),
            // A genuinely different name with the toggle on renames the branch.
            ("feature/logout", true, true),
            // Sanitizes back to the current branch: git_sanitize_branch_name is
            // idempotent on an already-valid ref, so this is NOT a rename even
            // with the toggle on. A raw comparison would agree here.
            ("feature/login", true, false),
            // The case a raw string comparison gets WRONG: a forbidden ref
            // char ('~') the git-ref sanitizer folds to '-' and then strips as
            // a trailing dash lands back on the current branch, so the
            // sanitized comparison must report no rename where a raw one would
            // over-report one.
            ("feature/login~", true, false),
        ];
        for (name, rename_branch, expected) in cases {
            assert_eq!(
                worktree_branch_rename_required(&info, name, rename_branch),
                expected,
                "name={name:?} rename_branch={rename_branch}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn discard_after_move_short_circuits_without_sandbox() {
        use std::os::unix::fs::PermissionsExt;
        let home = crate::session::test_support::isolate_app_dir();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = home.path().join("runtime-calls");
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_TEST_RUNTIME_CALLS", &marker)]);
        for binary in ["docker", "podman", "container"] {
            let script = bin.join(binary);
            std::fs::write(
                &script,
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$AOE_TEST_RUNTIME_CALLS\"\nexit 0\n",
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        discard_sandbox_container_after_move("worktree-discard-probe", false);
        assert!(
            !marker.exists(),
            "non-sandbox move invoked the native runtime"
        );
        discard_sandbox_container_after_move("worktree-discard-probe", true);
        let calls = std::fs::read_to_string(marker).unwrap();
        assert!(
            calls.lines().any(|line| line.starts_with("rm ")),
            "sandbox control must reach the runtime removal command: {calls}"
        );
    }

    #[test]
    fn leaf_from_title_is_one_safe_non_empty_component() {
        for (title, leaf) in [
            ("Auth refactor", "auth-refactor"),
            ("Fix: the/thing (v2)", "fix-the-thing-v2"),
            ("jacob/feature-1", "jacob-feature-1"),
            ("...", "session"),
            ("   ", "session"),
            ("../escape", "escape"),
        ] {
            assert_eq!(worktree_leaf_from_title(title), leaf, "{title:?}");
        }
    }

    #[test]
    fn edit_worktree_workdir_rejects_invalid_requests() {
        let cases = [
            (false, "new", WorktreeEditError::NotManaged),
            (true, "   ", WorktreeEditError::EmptyName),
            (true, "old", WorktreeEditError::Unchanged),
        ];
        for (managed, new_name, want) in cases {
            let info = wt_info("old", "/tmp/repo", managed);
            let err = edit_worktree_workdir(WorktreeEditRequest {
                worktree_info: &info,
                current_path: Path::new("/tmp/wt/old"),
                new_name,
                rename_branch: false,
            })
            .unwrap_err();
            assert_eq!(
                std::mem::discriminant(&err),
                std::mem::discriminant(&want),
                "{new_name:?}"
            );
        }
    }

    /// A degraded move must reach the caller as `warning` while the new path
    /// is still reported.
    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn edit_workdir_surfaces_a_degraded_move_warning() {
        use crate::git::test_support::repo_with_nested_submodules;
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: root ignores directory permissions");
            return;
        }
        let home_dir = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home_dir.path());

        let dirs = repo_with_nested_submodules("feature", Path::new(".claude"));
        let repo_path = dirs[0].path().to_path_buf();
        let git = GitWorktree::new(repo_path.clone())
            .unwrap()
            .allow_submodule_file_transport();
        let parent = tempfile::TempDir::new().unwrap();
        let from = parent.path().join("source");
        git.create_worktree("feature", &from, false, None).unwrap();

        let gitdir = std::fs::read_to_string(from.join(".claude/.git")).unwrap();
        let gitdir = from
            .join(".claude")
            .join(gitdir.trim().strip_prefix("gitdir: ").unwrap())
            .canonicalize()
            .unwrap();
        std::fs::set_permissions(&gitdir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let info = wt_info("feature", repo_path.to_str().unwrap(), true);
        let result = edit_worktree_workdir(WorktreeEditRequest {
            worktree_info: &info,
            current_path: &from,
            new_name: "renamed",
            rename_branch: false,
        });
        std::fs::set_permissions(&gitdir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let outcome = result.unwrap();
        assert_eq!(outcome.new_path, parent.path().join("renamed"));
        assert!(outcome.new_path.is_dir());
        let warning = outcome.warning.expect("degraded move must carry a warning");
        assert!(
            warning.contains("git submodule update --init --recursive"),
            "{warning}"
        );
    }
}
