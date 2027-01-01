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

use anyhow::Context;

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
pub fn target_worktree_path(current_path: &Path, new_name: &str) -> Option<PathBuf> {
    let parent = current_path.parent()?;
    let new_leaf = sanitize_branch_name(&git_sanitize_branch_name(new_name));
    Some(parent.join(new_leaf))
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

/// Why a sandbox container keeps the worktree where it is.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeHold {
    #[error("sandbox container still holds the worktree; stop the session first")]
    Mounted,
    #[error(transparent)]
    OnlyCopy(#[from] super::SandboxRefusal),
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
/// Non-sandbox sessions skip the `docker inspect` subprocess entirely.
///
/// Fails closed on a transient `docker inspect` failure: a [`Probe::Unknown`]
/// answer is treated as "possibly running" and blocks the rename, rather
/// than swallowing the failure into a false negative (`unwrap_or(false)`)
/// that would let the rename proceed against a live container. This function
/// is *the* barrier that stops the failed rename, not a best-effort post-move
/// cleanup.
pub fn ensure_sandbox_container_released(instance: &super::Instance) -> Result<(), WorktreeHold> {
    if !instance.is_sandboxed() {
        return Ok(());
    }
    instance
        .sandbox_containers()
        .iter()
        .try_for_each(|container| release_stopped_container(container, &instance.id))
}

fn release_stopped_container(
    container: &DockerContainer,
    session_id: &str,
) -> Result<(), WorktreeHold> {
    match container.probe_running() {
        Probe::Running => Err(WorktreeHold::Mounted),
        Probe::NotRunning => {
            super::unmounted_store::ensure_removable(container, session_id)?;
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
                    Ok(())
                }
                Teardown::AlreadyGone => Ok(()),
                // Couldn't drop it, so assume it still holds the mount and fail the rename with a
                // real reason instead of letting git fail with a bare `Permission denied`.
                Teardown::Failed(e) => {
                    tracing::warn!(
                        target: "containers.runtime",
                        session = %session_id,
                        error = %e,
                        "failed to remove stopped sandbox container before the worktree move; reporting the worktree as held"
                    );
                    Err(WorktreeHold::Mounted)
                }
            }
        }
        Probe::Unknown(e) => {
            // Says how to go on when the runtime is off for good.
            super::unmounted_store::ensure_removable(container, session_id)?;
            tracing::warn!(
                target: "containers.runtime",
                session = %session_id,
                error = %e,
                "docker inspect failed while probing sandbox container for the worktree rename gate; failing closed and reporting the worktree as held to prevent a failed rename against a possibly-live container"
            );
            Err(WorktreeHold::Mounted)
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
pub fn discard_sandbox_container_after_move(instance: &super::Instance) {
    if !instance.is_sandboxed() {
        return;
    }
    let session_id = &instance.id;
    let containers = match instance.ensure_sandbox_removable() {
        Ok(containers) => containers,
        Err(refusal) => {
            tracing::warn!(target: "containers.runtime", session = %session_id, %refusal,
                "kept a stale sandbox container after the worktree move");
            return;
        }
    };
    match crate::containers::remove_each(&containers, DockerContainer::discard) {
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

/// Stop, but retain, every container of the session: the agent may still run in an older one.
/// Each is tried. A failure is reported when that container runs, is the one in use, or is where
/// the agent last ran, also when the program that reaches it is gone. Run outside UI threads and publication locks.
pub fn stop_sandbox_container(instance: &super::Instance) -> anyhow::Result<()> {
    use crate::containers::error::DockerError;

    if !instance.is_sandboxed() {
        return Ok(());
    }
    let session_id = &instance.id;
    let containers = instance.sandbox_containers();
    let in_use = containers
        .iter()
        .find(|container| container.runtime().is_installed())
        .unwrap_or(&containers[0]);
    let agent = instance.agent_container();
    // A container is only the agent's on the route and ID it was launched with.
    let is_agents = |container: &DockerContainer| {
        agent.is_some_and(|agent| {
            let runtime = container.runtime();
            runtime.kind == agent.runtime.runtime().kind
                && container.name == agent.id
                && runtime.recorded_route() == Some(&agent.runtime)
        })
    };
    let mut failure = None;
    for container in &containers {
        let kind = container.runtime().kind;
        let running = match container.probe_running() {
            Probe::NotRunning => continue,
            Probe::Running => true,
            Probe::Unknown(error) => {
                tracing::warn!(target: "containers.runtime", session = %session_id, ?kind,
                    "container state is unknown; attempting stop: {error}");
                false
            }
        };
        let error = match container.stop() {
            Ok(()) | Err(DockerError::ContainerNotFound(_)) => continue,
            Err(error) => error,
        };
        tracing::warn!(target: "containers.runtime", session = %session_id, ?kind, %error,
            "could not stop a sandbox container");
        let current = kind == in_use.runtime().kind
            && container.name == in_use.name
            && container.runtime().recorded_route() == in_use.runtime().recorded_route();
        if running || current || is_agents(container) {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), |error| Err(error.into()))
}

/// Stop, but retain, the containers this row pinned: the current one, and those a paired terminal
/// replaced. Each is tried. Unpinned containers are left running rather than guessed from the
/// current runtime configuration.
pub fn stop_pinned_sandbox_container(row: &super::Instance) -> anyhow::Result<()> {
    if !row.is_sandboxed() {
        return Ok(());
    }
    let current = row.current_sandbox_pin();
    if current.is_none() {
        tracing::warn!(target: "containers.runtime", session = %row.id,
            "sandbox container target is not pinned; leaving it running");
    }
    let mut stopped = Ok(());
    for pin in current.into_iter().chain(&row.older_sandbox_pins) {
        if let Err(error) = pin.runtime.stop_container(&pin.container_id) {
            tracing::warn!(target: "containers.runtime", session = %row.id, id = %pin.container_id,
                %error, "could not stop a pinned sandbox container");
            stopped = stopped.and(Err(error));
        }
    }
    stopped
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

pub fn edit_worktree_workdir_in(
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

pub fn check_worktree_edit_target(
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

#[derive(Debug, thiserror::Error)]
pub enum BranchRenameRefused {
    #[error("{0}")]
    Conflict(&'static str),
    #[error("Target branch already exists")]
    TargetExists,
    #[error("Another session or Git worktree shares this branch or checkout")]
    Shared,
    #[error("Provide an exact valid Git branch name")]
    Invalid,
    #[error("The default branch cannot be renamed as a task")]
    Protected,
    #[error("Branch-only rename requires an AoE-managed worktree")]
    NotManaged,
    #[error("--rename-branch requires an AoE-managed worktree tied to the session title")]
    NotTied,
}

#[derive(Debug, thiserror::Error)]
#[error("The result of the Git branch rename could not be verified")]
pub struct BranchRenameUnconfirmed;

pub struct ExplicitBranchEdit {
    checkout: PathBuf,
    new: String,
    old: String,
    proof: crate::git::diff::CheckoutProof,
    git: GitWorktree,
}

impl ExplicitBranchEdit {
    pub fn prepare(info: &WorktreeInfo, path: &Path, branch: String) -> anyhow::Result<Self> {
        anyhow::ensure!(info.managed_by_aoe, BranchRenameRefused::NotManaged);
        anyhow::ensure!(
            !branch.is_empty()
                && branch.trim() == branch
                && !branch.starts_with('-')
                && git2::Reference::is_valid_name(&format!("refs/heads/{branch}")),
            BranchRenameRefused::Invalid
        );
        let checkout = path.canonicalize()?;
        let proof = crate::git::diff::validate_ref(
            &checkout,
            &format!("refs/heads/{}", info.branch),
            Some(Path::new(&info.main_repo_path)),
            true,
        )
        .context(BranchRenameRefused::Conflict(
            "Worktree path or branch no longer matches session metadata",
        ))?;
        let git = GitWorktree::new(proof.common_dir().canonicalize()?)?;
        Ok(Self {
            checkout,
            new: branch,
            old: info.branch.clone(),
            proof,
            git,
        })
    }

    pub fn common_dir(&self) -> &Path {
        &self.git.repo_path
    }

    pub fn branch(&self) -> &str {
        &self.new
    }

    pub fn changes_branch(&self) -> bool {
        self.old != self.new
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        self.require_checkout_branch(&self.old)?;
        if !self.changes_branch() {
            return Ok(());
        }
        let protected = self.git.protected_default_branch_names()?;
        anyhow::ensure!(
            !["main", "master"].contains(&self.old.as_str()) && !protected.contains(&self.old),
            BranchRenameRefused::Protected
        );
        anyhow::ensure!(
            !self.git.list_worktrees()?.iter().any(|wt| {
                wt.branch.as_deref() == Some(&self.old)
                    && wt.path.canonicalize().ok().as_ref() != Some(&self.checkout)
            }),
            BranchRenameRefused::Shared
        );
        anyhow::ensure!(
            !self.git.branch_exists(&self.new)?,
            BranchRenameRefused::TargetExists
        );
        Ok(())
    }

    /// The caller holds identity and lifecycle exclusion and persists the result.
    pub fn apply(&self) -> anyhow::Result<bool> {
        self.validate()?;
        if !self.changes_branch() {
            return Ok(false);
        }
        if let Err(error) = self.git.rename_branch(&self.old, &self.new) {
            if self.require_checkout_branch(&self.old).is_ok()
                && self.git.branch_exists(&self.old).ok() == Some(true)
                && self.git.branch_exists(&self.new).ok() == Some(false)
            {
                return Err(error.into());
            }
            return Err(anyhow::Error::new(error).context(BranchRenameUnconfirmed));
        }
        self.require_checkout_branch(&self.new)
            .context(BranchRenameUnconfirmed)?;
        Ok(true)
    }

    pub fn rollback(&self) -> anyhow::Result<()> {
        self.require_checkout_branch(&self.new)?;
        self.git.rename_branch(&self.new, &self.old)?;
        Ok(())
    }

    fn require_checkout_branch(&self, branch: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.proof.same_checkout()
                && GitWorktree::get_current_branch(&self.checkout)
                    .is_ok_and(|current| current == branch),
            BranchRenameRefused::Conflict("Worktree identity or checked-out branch changed")
        );
        Ok(())
    }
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
                container_runtime: None,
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
