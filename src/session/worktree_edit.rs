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

use crate::containers::{error::DockerError, DockerContainer, Probe, RECORDED_STOP_BUDGET};
use crate::git::error::GitError;
use crate::git::template::sanitize_branch_name;
use crate::git::GitWorktree;
use crate::session::builder::git_sanitize_branch_name;
use crate::session::rename_transaction::RenameRefusal;
use crate::session::{SandboxPin, WorktreeInfo};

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
/// Callers must gate [`release_sandbox_container`] on this: an edit that moves nothing (a name
/// that sanitizes to the current leaf, or a branch-only edit) must leave the container alone.
/// See #3171 review.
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

/// A session's sandbox container, out of the way of a move of its worktree. Dropping this
/// without [`Self::moved`] gives the container back, as long as its worktree is still there.
#[must_use]
pub struct ReleasedContainer {
    container: Option<DockerContainer>,
    set_aside: bool,
    worktree: PathBuf,
}

impl ReleasedContainer {
    /// The worktree has moved. A container's mounts do not follow it, so the next start creates
    /// one, and the one set aside stays until that one runs. See #1927 follow-up and #2596.
    pub fn moved(mut self) {
        self.set_aside = false;
        let Some(mut container) = self.container.take() else {
            return;
        };
        // One that appeared since the release was created on the old path.
        let removed = match container.remove(true) {
            Err(DockerError::ContainerNotFound(_)) => Ok(()),
            result => result,
        };
        if let Err(error) = removed.and_then(|()| container.retire()) {
            tracing::warn!(target: "containers.runtime", name = %container.name, %error,
                "could not put the outdated sandbox container out of use after the worktree move");
        }
    }

    /// See [`DockerContainer::still_holds_folder`].
    pub fn still_holds(&self, error: &str) -> Option<String> {
        self.container.as_ref()?.still_holds_folder(error)
    }
}

impl Drop for ReleasedContainer {
    fn drop(&mut self) {
        let Some(container) = self.container.as_ref().filter(|_| self.set_aside) else {
            return;
        };
        if !self.worktree.is_dir() {
            return;
        }
        if let Err(error) = container.restore_after_failed_change() {
            tracing::warn!(target: "containers.runtime", name = %container.name, %error,
                "could not take the sandbox container back after a failed worktree move");
        }
    }
}

/// Public notice for a confirmed recorded aside loss, without asserting what happened to the pin.
pub const RECORDED_ASIDE_REMOVED_NOTICE: &str = "A sandbox container that had been set aside was removed, including files it held outside its mounted folders";

#[derive(Default)]
pub struct SandboxReleaseRemoval {
    /// A container was removed, even if another removal failed afterwards.
    pub container_removed: bool,
    /// An aside was removed on the recorded runtime, without proof of pin removal.
    pub recorded_aside_removed: bool,
    /// The recorded binding may be forgotten. Removing another container is not enough.
    pub pin_removed: bool,
}

/// Release a sandbox session's hold on its worktree directory ahead of a `git worktree move`.
///
/// A sandbox container bind-mounts the worktree, and one that runs makes the move fail. A
/// stopped one is set aside: it must not start again on the old path, and with it goes what it
/// holds outside its mounts, so it is only removed once a new one runs. On Docker Desktop a
/// stopped container may hold the folder too (#3171); the move then fails and the container
/// comes back. With `remove`, which only the user's own consent sets, the stopped container is
/// deleted before the move instead.
///
/// Fails closed when the container's state cannot be read, and does not touch a container that
/// came up meanwhile: the CLI, TUI and trash paths do not hold `instance_lock`.
pub fn release_sandbox_container(
    session_id: &str,
    is_sandboxed: bool,
    pin: Option<&SandboxPin>,
    worktree: &Path,
    remove: bool,
    removal: &mut SandboxReleaseRemoval,
) -> Result<ReleasedContainer, RenameRefusal> {
    let mut released = ReleasedContainer {
        container: None,
        set_aside: false,
        worktree: worktree.to_path_buf(),
    };
    if !is_sandboxed {
        return Ok(released);
    }
    let mut container = DockerContainer::from_session_id(session_id);
    match container.probe_running() {
        Probe::Running => return Err(RenameRefusal::ContainerHoldsWorktree),
        Probe::NotRunning => {}
        Probe::Unknown(error) => return Err(release_refusal(session_id, error)),
    }
    // First, so a refusal there loses nothing here. Never set aside, since no launch would find
    // it: deleted on consent, or refused.
    let recorded = pin.map(SandboxPin::resolve);
    if let (Some(pin), Some((true, route))) = (pin, &recorded) {
        let removed = route.release_stopped_slot(
            &container.name,
            &pin.container_id,
            true,
            remove,
            &mut removal.recorded_aside_removed,
        );
        removal.container_removed |= removal.recorded_aside_removed;
        let removed = removed.map_err(|error| match error.downcast::<DockerError>() {
            Ok(error) => release_refusal(session_id, error),
            Err(error) => {
                tracing::warn!(target: "containers.runtime", session = %session_id, %error,
                    "could not release the pinned sandbox container");
                RenameRefusal::ContainerHoldsWorktree
            }
        })?;
        removal.pin_removed |= removed;
        removal.container_removed |= removed;
    }
    let set_aside = container.set_aside_for_new_mounts(remove, &mut removal.container_removed);
    if let (true, Some(pin), Some((false, route))) = (remove, pin, &recorded) {
        // Removing the configured names does not remove a guest renamed outside AoE.
        removal.pin_removed |= if pin.has_immutable_id() {
            let deadline = std::time::Instant::now() + RECORDED_STOP_BUDGET;
            matches!(
                pin.exact_container_exists_before(route, deadline),
                Ok(false)
            )
        } else {
            // Preserve the name-only runtime's existing release behavior.
            set_aside.is_ok() || confirmed_gone(&container, &pin.container_id)
        };
    }
    released.set_aside = set_aside.map_err(|error| release_refusal(session_id, error))?;
    released.container = Some(container);
    Ok(released)
}

/// Stops, and with `remove` deletes, the container on the pinned endpoint for a purge. It never
/// fails the purge: what it returns is for the user, and says where a container may remain.
pub(crate) fn purge_pinned_sandbox_container(
    row: &super::Instance,
    remove: bool,
    pin_removed: &mut bool,
) -> Option<String> {
    let pin = pinned_elsewhere(row.sandbox_pin.as_ref()).filter(|_| row.is_sandboxed())?;
    let name = DockerContainer::generate_name(&row.id);
    let deadline = std::time::Instant::now() + RECORDED_STOP_BUDGET;
    let route = &pin.runtime;
    let mut aside_removed = false;
    let removed = route
        .stop_container_elsewhere(&pin.container_id, deadline)
        .and_then(|_| {
            if !remove {
                return Ok(false);
            }
            route.release_stopped_slot(&name, &pin.container_id, true, true, &mut aside_removed)
        });
    match removed {
        Ok(removed) => {
            *pin_removed |= removed;
            if removed {
                Some("Container removed".to_string())
            } else {
                aside_removed.then(|| RECORDED_ASIDE_REMOVED_NOTICE.to_string())
            }
        }
        Err(error) => {
            tracing::warn!(target: "containers.runtime", session = %row.id, %error,
                "could not stop or remove the pinned sandbox container");
            let mut warning = format!(
                "AoE could not remove this session's sandbox container from {}, so it may still \
                 be there. Remove the container {name} there.",
                pin.runtime.place()
            );
            if aside_removed {
                warning.push(' ');
                warning.push_str(RECORDED_ASIDE_REMOVED_NOTICE);
                warning.push('.');
            }
            Some(warning)
        }
    }
}

/// What `leave_container` and a restore do: drops an unreachable pin from `row`, so the change does not
/// consult it, and returns what to tell the user. It never lets a container be deleted: one the
/// endpoint answers for again is refused with the removal question, even alongside
/// `remove_container`. The saved row still has to forget the pin.
pub fn leave_unreachable_pin(row: &mut super::Instance) -> Result<Option<String>, RenameRefusal> {
    let Some(pin) = pinned_elsewhere(row.sandbox_pin.as_ref()).filter(|_| row.is_sandboxed())
    else {
        return Ok(None);
    };
    let name = DockerContainer::generate_name(&row.id);
    match pin.runtime.exists_under_any_name(&name) {
        Err(DockerError::PinnedUnreachable(_)) => {}
        Ok(true) => {
            return Err(RenameRefusal::ContainerRemovalRequired(
                crate::containers::aside::needs_new_container().to_string(),
            ))
        }
        _ => return Ok(None),
    }
    let left_behind = format!(
        "AoE left this session's sandbox container on {}, which it could not reach. It may still \
         be running on the session's folder. Remove the container {name} there.",
        pin.runtime.place()
    );
    row.forget_sandbox_pin();
    Ok(Some(left_behind))
}

/// [`super::Instance::forget_sandbox_pin`] on the saved row, once the change went through.
pub fn forget_saved_pin(store: &dyn super::SessionStore, session_id: &str) {
    let saved = store.update(|rows, _| {
        if let Some(row) = rows.iter_mut().find(|row| row.id == session_id) {
            row.forget_sandbox_pin();
        }
        Ok(())
    });
    if let Err(error) = saved {
        tracing::warn!(target: "containers.runtime", session = %session_id, %error,
            "could not forget the sandbox pin that was left behind");
    }
}

/// Forgets the saved pin of a container that was deleted, whatever became of the rest of the
/// change. A pin for another container stays.
pub fn forget_deleted_pin(store: &dyn super::SessionStore, session_id: &str, container_id: &str) {
    let saved = store.update(|rows, _| {
        if let Some(row) = rows.iter_mut().find(|row| {
            row.id == session_id
                && row
                    .sandbox_pin
                    .as_ref()
                    .is_some_and(|pin| pin.container_id == container_id)
        }) {
            row.forget_sandbox_pin();
        }
        Ok(())
    });
    if let Err(error) = saved {
        tracing::warn!(target: "containers.runtime", session = %session_id, %error,
            "could not forget the pin of a deleted sandbox container");
    }
}

/// The pin, when the configured runtime does not reach its container, with the runtime that
/// does. A session whose container was built there can only be asked about it through this.
pub(crate) fn pinned_elsewhere(pin: Option<&SandboxPin>) -> Option<SandboxPin> {
    pin.and_then(|pin| {
        let (elsewhere, runtime) = pin.resolve();
        elsewhere.then(|| SandboxPin {
            runtime,
            ..pin.clone()
        })
    })
}

/// Whether a sandboxed session has a container under any of its names, on the configured runtime
/// or on the endpoint its pin records.
pub fn has_sandbox_container(
    session_id: &str,
    is_sandboxed: bool,
    pin: Option<&SandboxPin>,
) -> crate::containers::error::Result<bool> {
    if !is_sandboxed {
        return Ok(false);
    }
    let container = DockerContainer::from_session_id(session_id);
    Ok(container.exists_under_any_name()?
        || match pinned_elsewhere(pin) {
            Some(pin) => pin.runtime.exists_under_any_name(&container.name)?,
            None => false,
        })
}

/// [`DockerContainer::agree_to_new_mounts`] for both endpoints of a session.
pub fn agree_to_new_mounts(
    session_id: &str,
    pin: Option<&SandboxPin>,
    agreed: bool,
) -> crate::containers::error::Result<bool> {
    let container = DockerContainer::from_session_id(session_id);
    let mut remove = container.agree_to_new_mounts(agreed)?;
    if let Some(pin) = pinned_elsewhere(pin) {
        if pin.runtime.exists_under_any_name(&container.name)? {
            if !agreed {
                return Err(crate::containers::aside::needs_new_container());
            }
            remove = true;
        }
    }
    Ok(remove)
}

fn release_refusal(session_id: &str, error: DockerError) -> RenameRefusal {
    match error {
        DockerError::ContainerRemovalRequired(reason) => {
            return RenameRefusal::ContainerRemovalRequired(reason)
        }
        DockerError::PinnedUnreachable(reason) => {
            return RenameRefusal::ContainerLeaveRequired(reason)
        }
        DockerError::PinnedRefused(reason) => return RenameRefusal::SandboxUnreachable(reason),
        _ => {}
    }
    tracing::warn!(target: "containers.runtime", session = %session_id, %error,
        "could not release the sandbox container before the worktree move; reporting the worktree as held");
    RenameRefusal::ContainerHoldsWorktree
}

/// Asks, before anything is stopped, whether an edit may move the worktree of a session that has
/// a container. `Ok` is the `remove` for [`release_sandbox_container`]. A running container is
/// refused first unless the caller `stops` it, so that nobody agrees in vain.
pub fn agree_to_container_loss(
    session_id: &str,
    is_sandboxed: bool,
    pin: Option<&SandboxPin>,
    stops: bool,
    agreed: bool,
) -> Result<bool, RenameRefusal> {
    if !is_sandboxed {
        return Ok(false);
    }
    let container = DockerContainer::from_session_id(session_id);
    if !stops && matches!(container.probe_running(), Probe::Running) {
        return Err(RenameRefusal::ContainerHoldsWorktree);
    }
    if let Some(pin) = pinned_elsewhere(pin).filter(|_| !stops) {
        if pin
            .runtime
            .is_running(&container.name)
            .map_err(|error| release_refusal(session_id, error))?
        {
            return Err(RenameRefusal::ContainerHoldsWorktree);
        }
    }
    agree_to_new_mounts(session_id, pin, agreed).map_err(|error| release_refusal(session_id, error))
}

/// Stop, but retain, the container. Run outside UI threads and publication locks.
pub fn stop_sandbox_container(
    session_id: &str,
    is_sandboxed: bool,
    pin: Option<&SandboxPin>,
) -> anyhow::Result<()> {
    stop_sandbox_container_finding(session_id, is_sandboxed, pin, false).map(drop)
}

/// Whether the recorded endpoint has a container, when asked to find out.
pub(crate) type RecordedFound = crate::containers::error::Result<bool>;

/// Stop the configured slot and the recorded guest, even if they share an endpoint.
/// With `find`, report what remains on the recorded endpoint within the same stop budget.
pub(crate) fn stop_sandbox_container_finding(
    session_id: &str,
    is_sandboxed: bool,
    pin: Option<&SandboxPin>,
    find: bool,
) -> anyhow::Result<RecordedFound> {
    if !is_sandboxed {
        return Ok(Ok(false));
    }
    let name = find.then(|| DockerContainer::generate_name(session_id));
    // Together, so a silent recorded endpoint does not add to the configured runtime's time.
    let (configured, pinned) = std::thread::scope(|scope| {
        let pinned = scope.spawn(|| stop_recorded(pin, name, true));
        let configured = stop_configured_container(session_id);
        let pinned = pinned
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (configured, pinned)
    });
    configured.and(pinned)
}

/// Stops the pinned container when the configured runtime does not reach it, within
/// [`RECORDED_STOP_BUDGET`].
pub(crate) fn stop_recorded_elsewhere(pin: Option<&SandboxPin>) -> anyhow::Result<()> {
    stop_recorded(pin, None, false).map(drop)
}

/// The recorded side of a stop, and with `find` the search for a container there. Another thread
/// does the work, so that finding the route counts against the budget too.
fn stop_recorded(
    pin: Option<&SandboxPin>,
    find: Option<String>,
    include_configured_endpoint: bool,
) -> anyhow::Result<RecordedFound> {
    let Some(pin) = pin.cloned() else {
        return Ok(Ok(false));
    };
    let started = std::time::Instant::now();
    let deadline = started + RECORDED_STOP_BUDGET;
    let (stopped, stop_result) = std::sync::mpsc::channel();
    let (found, find_result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (present, search_route) =
            match pin.stop_recorded_before(started, deadline, include_configured_endpoint) {
                Ok(result) => {
                    let _ = stopped.send(Ok(()));
                    result
                }
                Err(error) => {
                    let _ = stopped.send(Err(error));
                    return;
                }
            };
        let _ = found.send(match (search_route, find) {
            (Some(route), Some(name)) => route.exists_under_any_name_before(&name, deadline),
            // Use the stop observation; asking again could outlast the budget.
            _ => Ok(present),
        });
    });
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    stop_result
        .recv_timeout(left())
        .map_err(|_| anyhow::anyhow!("the recorded endpoint did not finish the stop in time"))??;
    Ok(find_result.recv_timeout(left()).unwrap_or_else(|_| {
        Err(DockerError::InspectFailed(
            "the recorded sandbox endpoint did not answer in time".into(),
        ))
    }))
}

/// Whether the configured runtime confirms that container `id` is gone, under any name, after a
/// removal that reported a failure, which can be a sidecar's.
pub(crate) fn confirmed_gone(container: &DockerContainer, id: &str) -> bool {
    matches!(container.runtime().does_container_exist(id), Ok(false))
}

/// [`forget_deleted_pin`] once `confirmed_gone` says that the container a removal targeted is
/// gone, whatever that removal returned.
pub fn forget_pin_if_gone(
    store: &dyn super::SessionStore,
    session_id: &str,
    container: &DockerContainer,
    id: &str,
) {
    if confirmed_gone(container, id) {
        forget_deleted_pin(store, session_id, id);
    }
}

fn stop_configured_container(session_id: &str) -> anyhow::Result<()> {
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

/// Stop, but retain, the container this row pinned. Never guess a recorded target from
/// configuration. An independently identified unsaved container may also be stopped.
pub fn stop_pinned_sandbox_container(row: &super::Instance) -> anyhow::Result<()> {
    if !row.is_sandboxed() {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + RECORDED_STOP_BUDGET;
    let recorded = row
        .sandbox_info
        .as_ref()
        .and_then(|s| s.container_id.as_deref());
    let pin = row
        .sandbox_pin
        .as_ref()
        .filter(|pin| recorded == Some(pin.container_id.as_str()));
    let stopped = match pin {
        Some(pin) if pin.supports_cleanup_retry() => pin.retry_stop(),
        #[cfg(unix)]
        Some(pin) if pin.runtime.kind == crate::session::ContainerRuntimeName::AppleContainer => {
            match (&row.sandbox_info, &row.unsaved_container) {
                (Some(sandbox), None) => pin.stop_initial_apple(&sandbox.container_name, deadline),
                // The name can already belong to a replacement. Only its separate switch label
                // can authorize stopping it; that does not confirm the predecessor's cleanup.
                _ => Err(super::SandboxCleanupBlocked::manual_recovery().into()),
            }
        }
        Some(pin) => pin.stop_legacy_local_podman(deadline),
        None => Err(super::SandboxCleanupBlocked::manual_recovery().into()),
    };
    // The switch label authorizes stopping the replacement, not settling the predecessor.
    let replacement = row.unsaved_container.as_deref().map_or(Ok(()), |switch| {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "sandbox stop deadline expired"
        );
        let runtime = crate::containers::get_container_runtime();
        if runtime.kind == crate::containers::RuntimeKind::AppleContainer
            && row.sandbox_pin.as_ref().is_some_and(|pin| {
                pin.runtime.kind == crate::session::ContainerRuntimeName::AppleContainer
            })
        {
            // With a saved Apple guest and an Apple switch, the same name is ambiguous.
            // Do not fall through to a second, configured name-based operation.
            return Err(super::SandboxCleanupBlocked::manual_recovery().into());
        }
        let name = DockerContainer::generate_name(&row.id);
        runtime.stop_configured_slot(&name, deadline, |_, label| label == Some(switch))
    });
    stopped.and(replacement)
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
    /// The move failed because the session's container still holds the directory.
    #[error("{0}")]
    ContainerHolds(String),
    #[error(transparent)]
    Git(#[from] GitError),
    /// The directory move itself failed, not a step before it.
    #[error(transparent)]
    Move(GitError),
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
                return Err(WorktreeEditError::Move(e));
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

    /// What the container holds outside its mounts survives the move, whatever comes of it. It
    /// comes back only while its folder is still there.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_worktree_move_keeps_the_container() {
        use crate::session::test_support::{container_file_names, container_files_runtime};
        use crate::session::ContainerRuntimeName::{AppleContainer, Docker};
        // (runtime, the container before, whether it runs, whether the folder moves, whether the
        // edit then succeeds, the container after; `None`: refused). All without the user's
        // consent to remove it, then with it.
        let rows = [
            (Docker, "", false, true, true, Some("moved-")),
            (Docker, "", false, true, false, Some("moved-")),
            (Docker, "", false, false, false, Some("")),
            (Docker, "old-", false, true, true, Some("moved-")),
            (Docker, "", true, false, false, None),
            (AppleContainer, "", false, false, false, None),
        ];
        // On an engine in a VM, which can still hold the folder, and on one that cannot.
        let engines = |row| [(row, false, false), (row, true, false), (row, false, true)];
        for (row, remove, vm) in rows.into_iter().flat_map(engines) {
            let (kind, prefix, running, moves, succeeds, after) = row;
            let _app = crate::session::test_support::isolate_app_dir();
            let _engine = crate::session::test_support::docker_engine(vm);
            crate::session::config::update_config(|c| c.sandbox.container_runtime = kind).unwrap();
            let root = tempfile::tempdir().unwrap();
            let (_path, containers) = container_files_runtime(root.path(), ":");
            let name = DockerContainer::generate_name("0123456789abcdef");
            let before = format!("{prefix}{name}");
            std::fs::write(containers.join(&before), running.to_string()).unwrap();
            let worktree = root.path().join("worktree");
            std::fs::create_dir(&worktree).unwrap();

            match release_sandbox_container(
                "0123456789abcdef",
                true,
                None,
                &worktree,
                remove,
                &mut SandboxReleaseRemoval::default(),
            ) {
                Ok(released) => {
                    assert!(after.is_some() || remove, "{row:?}");
                    let denied = released.still_holds("failed to move: Permission denied");
                    assert_eq!(denied.is_some(), vm, "{row:?}");
                    if moves {
                        std::fs::rename(&worktree, root.path().join("moved")).unwrap();
                    }
                    if succeeds {
                        released.moved();
                    }
                }
                Err(refusal) => {
                    assert_eq!(after, None, "{row:?}: {refusal}");
                    assert!(running || !remove, "{row:?}: {refusal}");
                    let offers = matches!(refusal, RenameRefusal::ContainerRemovalRequired(_));
                    assert_eq!(offers, kind == AppleContainer, "{row:?}: {refusal}");
                }
            }
            let expected = if remove && !running {
                Vec::new()
            } else {
                vec![after.map_or(before, |prefix| format!("{prefix}{name}"))]
            };
            assert_eq!(
                container_file_names(&containers),
                expected,
                "{row:?} {remove} {vm}"
            );
        }
    }

    /// A pinned container that cannot be released costs the configured runtime nothing, and a
    /// purge only reports it.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_pinned_refusal_loses_nothing() {
        use crate::session::test_support::{container_file_names, container_files_runtime};
        let _app = crate::session::test_support::isolate_app_dir();
        // (whether the pinned endpoint answers, with its container running; else what it says, and
        // whether that lets the user leave the container)
        let ssh = "error during connect: command [ssh host] has exited with exit status 255";
        let login = "error during connect: ssh: Permission denied (publickey)";
        for (reachable, said, silent) in [
            (true, "", false),
            (false, "Cannot connect to the Docker daemon", true),
            (false, ssh, true),
            (false, login, false),
            (false, "internal error", false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let id = "0123456789abcdef";
            let name = DockerContainer::generate_name(id);
            let (_, pinned) = container_files_runtime(&root.path().join("pinned"), ":");
            std::fs::write(pinned.join(&name), "true").unwrap();
            let (_ambient, containers) = container_files_runtime(&root.path().join("ambient"), ":");
            std::fs::write(containers.join(&name), "false").unwrap();
            let (mut pin, _) =
                crate::session::test_support::fake_sandbox_pin(root.path(), &name, 1, said);
            if reachable {
                pin.runtime.program = root.path().join("pinned/runtime-bin/docker");
            }

            let refused = release_sandbox_container(
                id,
                true,
                Some(&pin),
                root.path(),
                true,
                &mut SandboxReleaseRemoval::default(),
            )
            .err()
            .expect("refused");
            assert_eq!(
                matches!(refused, RenameRefusal::ContainerLeaveRequired(_)),
                silent,
                "{refused}"
            );
            assert_eq!(container_file_names(&containers), [name.as_str()]);

            let mut row = crate::session::Instance::new("purged", "/tmp/p");
            row.id = id.into();
            row.sandbox_info = Some(
                serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "fixture", "container_name": name,
                }))
                .unwrap(),
            );
            row.sandbox_pin = Some(pin);
            let message = purge_pinned_sandbox_container(&row, true, &mut false).unwrap();
            assert_eq!(message == "Container removed", reachable, "{message}");

            // Only an endpoint that does not answer can be left behind.
            let left = leave_unreachable_pin(&mut row.clone());
            assert_eq!(matches!(left, Ok(Some(_))), silent, "{said}");
            if silent {
                let asked =
                    agree_to_container_loss(id, true, row.sandbox_pin.as_ref(), false, false);
                assert!(matches!(
                    asked,
                    Err(RenameRefusal::ContainerLeaveRequired(_))
                ));
                assert_eq!(container_file_names(&containers), [name.as_str()]);

                assert!(leave_unreachable_pin(&mut row).unwrap().is_some());
                assert!(row.sandbox_pin.is_none());
                let remove = agree_to_container_loss(id, true, None, false, true).unwrap();
                assert!(release_sandbox_container(
                    id,
                    true,
                    None,
                    root.path(),
                    remove,
                    &mut SandboxReleaseRemoval::default(),
                )
                .is_ok());
            }
            assert_eq!(container_file_names(&pinned).is_empty(), reachable);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_release_reports_the_pinned_container_it_deleted() {
        use crate::session::test_support::{container_files_runtime, fake_sandbox_pin};
        let _app = crate::session::test_support::isolate_app_dir();
        let id = "0123456789abcdef";
        let name = DockerContainer::generate_name(id);
        // (the pin is on the configured endpoint, what the configured runtime does with `rm`,
        // whether the release goes through, whether the pinned container is the sidecar). Rows
        // that refuse only a sidecar's removal use `sidecar`; `lost` is a pinned runtime that
        // removes and then reports an error.
        let sidecar = "case $target in old-*) exit 1;; esac";
        let lost = "rm \"$target\"; exit 1";
        for (configured, rm, pinned_rm, ok, parked) in [
            (false, "exit 1", ":", false, false),
            (false, ":", lost, true, false),
            (false, ":", "exit 1", false, false),
            (true, ":", ":", true, false),
            (true, sidecar, ":", false, false),
            (true, sidecar, ":", false, true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (_, pinned) = container_files_runtime(&root.path().join("pinned"), pinned_rm);
            let (path, containers) = container_files_runtime(root.path(), rm);
            let _path = path.and_set("DOCKER_HOST", "unix:///configured.sock");
            std::fs::write(pinned.join(&name), "false").unwrap();
            std::fs::write(containers.join(&name), "false").unwrap();
            std::fs::write(containers.join(format!("old-{name}")), "false").unwrap();
            let (mut pin, _) = fake_sandbox_pin(root.path(), &name, 0, "");
            pin.runtime.program = root.path().join("pinned/runtime-bin/docker");
            if configured {
                pin.runtime = crate::containers::RuntimeExecutionSnapshot::capture(
                    &crate::containers::get_container_runtime(),
                )
                .unwrap();
            }
            if parked {
                pin.container_id = format!("old-{name}");
            }
            let mut removal = SandboxReleaseRemoval::default();
            let released =
                release_sandbox_container(id, true, Some(&pin), root.path(), true, &mut removal);
            assert_eq!(released.is_ok(), ok, "{rm} {pinned_rm}");
            let gone = !parked && pinned_rm != "exit 1";
            assert_eq!(removal.pin_removed, gone, "{rm} {pinned_rm}");
            assert_eq!(
                removal.container_removed,
                pinned_rm != "exit 1",
                "{rm} {pinned_rm}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn removing_an_aside_does_not_release_a_separately_renamed_pin() {
        use crate::session::test_support::{
            container_files_runtime, fake_sandbox_pin, isolate_app_dir, write_script,
        };
        let _app = isolate_app_dir();
        let session = "0123456789abcdef";
        let name = DockerContainer::generate_name(session);
        let aside = format!("old-{name}");
        let id = "a".repeat(64);
        let aside_id = "b".repeat(64);
        let endpoint = "unix:///configured.sock";
        for configured in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (path, _) = container_files_runtime(root.path(), ":");
            let _path = path
                .and_set("DOCKER_HOST", endpoint)
                .and_unset(&["DOCKER_CONTEXT"]);
            let (mut pin, _) = fake_sandbox_pin(root.path(), &id, 0, "");
            if configured {
                pin.runtime = crate::containers::RuntimeExecutionSnapshot::capture(
                    &crate::containers::get_container_runtime(),
                )
                .unwrap();
            }
            let renamed = root.path().join("renamed");
            let parked = root.path().join("parked");
            std::fs::write(&renamed, "outside-mount data").unwrap();
            std::fs::write(&parked, "aside data").unwrap();
            write_script(
                &pin.runtime.program,
                &format!(
                    r#"cd '{}'
for target do :; done
case "$1" in ps) [ ! -f parked ] || echo '{aside}'; exit 0 ;; esac
case "$target" in
    renamed|{id}) file=renamed; id='{id}' ;;
    {aside}|{aside_id}) file=parked; id='{aside_id}' ;;
    *) file=''; id='' ;;
esac
if [ ! -f "$file" ]; then
    printf 'Error response from daemon: No such container: %s\n' "$target" >&2
    exit 1
fi
case "$*" in
    'container inspect -f {{{{.Id}}}} '*) echo "$id" ;;
    'container inspect -f {{{{.State.Running}}}} '*) echo false ;;
    'container inspect '*) printf '[{{"Id":"%s","Name":"/%s","State":{{"Running":false}},"Mounts":[]}}]\n' "$id" "$target" ;;
    'rm '*) rm "$file" ;;
    *) exit 64 ;;
esac"#,
                    root.path().display(),
                ),
            );
            let mut removal = SandboxReleaseRemoval::default();
            assert!(release_sandbox_container(
                session,
                true,
                Some(&pin),
                root.path(),
                true,
                &mut removal,
            )
            .is_ok());
            assert!(removal.container_removed);
            assert_eq!(removal.recorded_aside_removed, !configured);
            assert!(!removal.pin_removed);
            assert!(!parked.exists());
            assert_eq!(
                std::fs::read_to_string(&renamed).unwrap(),
                "outside-mount data"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_pin_on_another_local_podman_store_is_elsewhere() {
        use std::os::unix::fs::PermissionsExt as _;
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        // The store is a folder that `--root`, else `CONTAINERS_STORAGE_CONF`, picks, as with
        // real Podman. `info` does not answer while `mute` exists.
        let podman = root.path().join("podman");
        let script = format!(
            "#!/bin/sh\ncd '{}'\necho \"$*\" >> calls\nstore=${{CONTAINERS_STORAGE_CONF:-default}}\n\
             while :; do case \"$1\" in --root) store=$2;; --runroot|--storage-*) ;; *) break;; esac\n\
             shift 2; done\nfor target do :; done\ncase \"$*\" in *ServiceIsRemote*) echo false;; \
             *GraphRoot*) [ ! -e mute ] && printf '%s\\nrun\\noverlay\\n{{}}\\n' $store;; \
             ps*) ls $store;; stop*) printf false > $store/$target;; *) [ -e $store/$target ] || \
             {{ echo 'no such container' >&2; exit 1; }}; cat $store/$target;; esac\n",
            root.path().display()
        );
        std::fs::write(&podman, script).unwrap();
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(root.path())
            .and_unset(&["CONTAINERS_STORAGE_CONF"]);
        let id = "0123456789abcdef";
        let name = DockerContainer::generate_name(id);
        let option = "overlay.mount_program=/bin/fuse";

        // (what the pin's launch overrode, the (graph, run) roots it records, whether `info`
        // is mute, the store with the container, whether that is elsewhere)
        for (key, recorded, mute, store, elsewhere) in [
            ("CONTAINERS_CONF", None, false, "default", false),
            ("CONTAINERS_STORAGE_CONF", None, false, "other", true),
            // The same store, recorded with a program and folder since removed.
            ("SSH_AUTH_SOCK", None, false, "default", false),
            // A configuration file edited since: nothing in the environment differs.
            (
                "CONTAINERS_CONF",
                Some(("other", "run")),
                false,
                "other",
                true,
            ),
            (
                "CONTAINERS_CONF",
                Some(("default", "moved")),
                false,
                "default",
                true,
            ),
            (
                "CONTAINERS_CONF",
                Some(("default", "run")),
                true,
                "default",
                true,
            ),
            // The configured store answers ordinary inspections but has no container. With
            // GraphRoot unavailable, only the saved store can establish the container's state.
            (
                "CONTAINERS_CONF",
                Some(("other", "run")),
                true,
                "other",
                true,
            ),
        ] {
            // Only this row's store has the container.
            for store in ["default", "other"] {
                let _ = std::fs::remove_file(root.path().join(store).join(&name));
            }
            std::fs::create_dir_all(root.path().join(store)).unwrap();
            std::fs::write(root.path().join(store).join(&name), "true").unwrap();
            let mut pin = SandboxPin {
                runtime: crate::containers::RuntimeExecutionSnapshot::capture_with(
                    &crate::containers::get_container_runtime(),
                    &[(key.into(), store.into())],
                )
                .unwrap(),
                container_id: name.clone(),
                store: recorded.map(
                    |(graph, run): (&str, &str)| crate::containers::PodmanStore {
                        graph_root: graph.into(),
                        run_root: run.into(),
                        driver: "overlay".into(),
                        options: vec![option.into()],
                    },
                ),
            };
            if key == "SSH_AUTH_SOCK" {
                pin.runtime.cwd = root.path().join("gone");
                pin.runtime.program = root.path().join("gone/podman");
            }
            if mute {
                std::fs::write(root.path().join("mute"), "").unwrap();
            }
            let row = format!("{key} {recorded:?} {mute}");
            assert_eq!(pinned_elsewhere(Some(&pin)).is_some(), elsewhere, "{row}");
            if mute && store == "other" {
                assert!(!has_sandbox_container(id, true, None).unwrap(), "{row}");
            }
            assert!(
                has_sandbox_container(id, true, Some(&pin)).unwrap(),
                "{row}"
            );
            let _ = std::fs::remove_file(root.path().join("calls"));
            stop_sandbox_container(id, true, Some(&pin)).unwrap();
            let state = std::fs::read_to_string(root.path().join(store).join(&name)).unwrap();
            assert_eq!(state.trim(), "false", "{row}");
            let calls = std::fs::read_to_string(root.path().join("calls")).unwrap();
            let replayed = calls.contains(&format!("--storage-opt {option}"));
            assert_eq!(replayed, recorded.is_some() && elsewhere, "{row}: {calls}");
        }
    }

    fn pinned_stop_row(sandboxed: bool, recorded: Option<&str>) -> crate::session::Instance {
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
        row
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn structured_stop_reaches_pinned_docker_without_preparing_slow_configured_podman() {
        use crate::session::test_support::{
            fake_retryable_docker_pin, isolate_app_dir, path_prepended, write_script,
        };

        let _app = isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman;
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let podman_calls = root.path().join("podman-calls");
        write_script(
            &root.path().join("podman"),
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nexec /bin/sleep 2",
                podman_calls.display()
            ),
        );
        let _path = path_prepended(root.path());
        let (pin, docker_calls) = fake_retryable_docker_pin(root.path());
        let mut row = pinned_stop_row(true, Some(&pin.container_id));
        row.sandbox_pin = Some(pin);
        std::fs::write(root.path().join("allow"), "").unwrap();

        stop_pinned_sandbox_container(&row).unwrap();
        assert!(root.path().join("stopped").exists());
        assert!(std::fs::read_to_string(docker_calls)
            .unwrap()
            .contains(" stop -t 5 "));
        assert!(
            !podman_calls.exists(),
            "configured Podman must not be probed"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn structured_stop_only_cleans_up_a_labelled_unsaved_switch_after_the_pin() {
        use crate::session::test_support::{
            fake_retryable_docker_pin, isolate_app_dir, path_prepended, write_script,
        };

        let _app = isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman;
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (pin, _) = fake_retryable_docker_pin(root.path());
        let stopped = root.path().join("stopped");
        std::fs::write(root.path().join("allow"), "").unwrap();
        let podman_calls = root.path().join("podman-calls");
        write_script(
            &root.path().join("podman"),
            &format!(
                r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  'container inspect '*com.agent-of-empires.switch*)
    test -e '{}' || exit 1
    printf '%s\n' 'switch-container-id|"actual-switch"';;
  inspect\ *|stop\ *) ;;
  *) exit 1;;
esac"#,
                podman_calls.display(),
                stopped.display(),
            ),
        );
        let _path = path_prepended(root.path());
        let mut row = pinned_stop_row(true, Some(&pin.container_id));
        row.sandbox_pin = Some(pin);

        row.unsaved_container = Some("stale-switch".into());
        stop_pinned_sandbox_container(&row).unwrap();
        let log = std::fs::read_to_string(&podman_calls).unwrap();
        assert!(!log.lines().any(|line| line.starts_with("stop ")), "{log}");
        std::fs::remove_file(&podman_calls).unwrap();

        row.unsaved_container = Some("actual-switch".into());
        stop_pinned_sandbox_container(&row).unwrap();
        let log = std::fs::read_to_string(&podman_calls).unwrap();
        assert_eq!(log.lines().last(), Some("stop -t 5 switch-container-id"));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn structured_stop_does_not_target_an_ambiguous_apple_switch_name() {
        use crate::session::test_support::{isolate_app_dir, path_prepended, write_script};

        let _app = isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let calls = root.path().join("calls");
        write_script(
            &root.path().join("container"),
            &format!("echo called >> '{}'\nexit 1", calls.display()),
        );
        let _path = path_prepended(root.path());
        let mut row = pinned_stop_row(true, Some("aoe-pinned"));
        row.unsaved_container = Some("switch".into());
        row.sandbox_pin = Some(crate::session::SandboxPin {
            runtime: crate::containers::RuntimeExecutionSnapshot::capture(
                &crate::containers::get_container_runtime(),
            )
            .unwrap(),
            container_id: "aoe-pinned".into(),
            store: None,
        });
        let refused = stop_pinned_sandbox_container(&row).unwrap_err();
        assert!(refused.is::<crate::session::SandboxCleanupBlocked>());
        assert!(!calls.exists(), "neither Apple name may be targeted");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn pinned_stop_targets_only_the_recorded_container() {
        use crate::session::test_support::{isolate_app_dir, path_prepended, write_script};

        let _app = isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let configured = tempfile::tempdir().unwrap();
        let configured_calls = configured.path().join("configured-calls");
        write_script(
            &configured.path().join("docker"),
            &format!(
                r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  'container inspect '*) printf '%s\n' 'configured-id|null';;
  inspect\ *|stop\ *) ;;
  *) exit 1;;
esac"#,
                configured_calls.display()
            ),
        );
        let _path = path_prepended(configured.path());
        let dir = tempfile::tempdir().unwrap();
        let (pin, calls) = crate::session::test_support::fake_retryable_docker_pin(dir.path());
        for recorded in [None, Some("different-id")] {
            let mut row = pinned_stop_row(true, recorded);
            row.sandbox_pin = Some(pin.clone());
            let error = stop_pinned_sandbox_container(&row).unwrap_err();
            assert!(error.is::<crate::session::SandboxCleanupBlocked>());
            assert!(!calls.exists());
            assert!(!configured_calls.exists());

            // A switch marker does not authorize an unlabelled guest in the usual slot.
            row.unsaved_container = Some("switch".into());
            let error = stop_pinned_sandbox_container(&row).unwrap_err();
            assert!(error.is::<crate::session::SandboxCleanupBlocked>());
            assert!(!calls.exists());
            let log = std::fs::read_to_string(&configured_calls).unwrap();
            assert!(
                log.lines()
                    .all(|line| line.starts_with("container inspect ")),
                "{log}"
            );
            std::fs::remove_file(&configured_calls).unwrap();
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

    /// The gate that keeps `release_sandbox_container` (which sets aside a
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
