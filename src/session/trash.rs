//! Trash retention helpers.
//!
//! A trashed session (see [`Instance::trash`](crate::session::Instance::trash))
//! stays recoverable until the user purges it or its retention window
//! elapses. Retention auto-purge is enforced by the serve daemon only (a
//! startup pass plus an hourly tick), routed through the same purge path the
//! `DELETE /api/sessions/{id}` handler uses, so ACP teardown, event-store
//! deletion, sidecar cleanup, and the storage row removal all stay
//! consistent and there is no multi-process purge race. Without a running
//! daemon, expired trash is purged on the next daemon start or by an explicit
//! manual purge / empty-trash. This module owns the pure "which rows are
//! expired" decision so it can be unit-tested in isolation.

use std::path::{Path, PathBuf};

use crate::time::Timestamp;

use crate::git::GitWorktree;
use crate::session::worktree_edit::{
    discard_sandbox_container_after_move, ensure_sandbox_container_released,
};
use crate::session::Instance;

/// Hidden, product-owned holding directory for trashed worktrees. A relocated
/// worktree lands at `<original-worktree-parent>/.aoe-trash/<session-id>`. The
/// name is namespaced (not a generic `.trash`) so it cannot collide with a
/// user's own tooling, and keeping it a sibling of the active worktree leaf
/// means `git worktree move` stays a same-filesystem rename rather than a
/// cross-device copy that git refuses.
const TRASH_DIR_NAME: &str = ".aoe-trash";

/// In the admin directory of a session's checkout: the id of that session. Git keeps the directory
/// when the checkout moves, so another worktree at the same path does not have it.
const TRASH_MARKER: &str = "aoe-trash-session";

/// Where a trashed session's worktree is parked. `None` when `original` has no
/// parent (a filesystem root), in which case relocation is skipped.
pub fn trash_holding_path(original: &Path, session_id: &str) -> Option<PathBuf> {
    Some(original.parent()?.join(TRASH_DIR_NAME).join(session_id))
}

/// True when `path` is already a holding path for this session, i.e. its leaf
/// is the session id sitting directly under a `.aoe-trash` dir. Guards the
/// backfill branch of reconciliation from nesting an already-relocated (but
/// markerless) worktree under `.aoe-trash/.aoe-trash/<id>`.
fn is_holding_path(path: &Path, session_id: &str) -> bool {
    path.file_name()
        .is_some_and(|leaf| leaf == std::ffi::OsStr::new(session_id))
        && path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|name| name == std::ffi::OsStr::new(TRASH_DIR_NAME))
}

/// Result of attempting to relocate a trashed session's worktree.
#[derive(Debug)]
pub enum RelocateOutcome {
    /// The worktree was moved into the holding area and `project_path` was
    /// repointed; `pre_trash_project_path` now holds the original location.
    /// `warning` is set when git is left degraded at the new path.
    Relocated {
        from: PathBuf,
        to: PathBuf,
        warning: Option<String>,
    },
    /// Nothing to do: not a managed single-repo worktree, or already
    /// relocated. `project_path` is untouched.
    Skipped,
    /// The move could not run safely (sandbox container still mounting the
    /// dir, locked, cross-device, git error). `project_path` is untouched;
    /// the caller trashes in place and surfaces `reason`. Never blocks trash.
    Failed { reason: String },
}

/// Result of attempting to move a worktree back out of the holding area.
#[derive(Debug)]
pub enum RestoreOutcome {
    /// The worktree was moved back to its pre-trash location.
    /// `warning` is set when git is left degraded at the original path.
    Restored {
        from: PathBuf,
        to: PathBuf,
        warning: Option<String>,
    },
    /// No relocation had happened (plain/non-managed session, or a row trashed
    /// before relocation existed), so there is nothing to move. The caller
    /// still clears `trashed_at`.
    NoChange,
    /// The worktree could not be moved back (its original path is now occupied
    /// by something else, or git refused). The session stays trashed and the
    /// caller surfaces `reason`. Restore is strict: it never lands the
    /// worktree somewhere other than where it came from.
    Failed { reason: String },
}

fn is_managed_single_worktree(inst: &Instance) -> bool {
    !inst.scratch
        && inst
            .worktree_info
            .as_ref()
            .is_some_and(|w| w.managed_by_aoe)
}

/// Whether the session's branch is one git states is the repo's default, so its
/// checkout must be left where it is (#3215). Only meaningful for a managed
/// single-repo worktree, which every caller has already established.
fn is_protected_default_branch(inst: &Instance) -> bool {
    is_protected_default_branch_cached(inst, &mut ProtectedBranchCache::default())
}

/// One sweep's worth of `protected_default_branch_names` results, keyed by main
/// repo path.
///
/// The lookup opens the repo through libgit2 and walks its remotes and refs, and
/// every already-relocated trashed row asks for it, so a store's worth of rows
/// in one repo would otherwise pay that per row. A failure is not cached: it
/// usually means the repo is unreachable right now, and the next row should get
/// a fresh attempt rather than inherit a stale verdict. Mirrors
/// [`crate::session::worktree_reconcile::ReconcileCache`].
#[derive(Default)]
struct ProtectedBranchCache(std::collections::HashMap<String, std::collections::HashSet<String>>);

fn is_protected_default_branch_cached(inst: &Instance, cache: &mut ProtectedBranchCache) -> bool {
    let Some(wt) = inst.worktree_info.as_ref() else {
        return false;
    };
    if let Some(names) = cache.0.get(&wt.main_repo_path) {
        return names.contains(&wt.branch);
    }
    let Ok(names) = GitWorktree::new(PathBuf::from(&wt.main_repo_path))
        .and_then(|git| git.protected_default_branch_names())
    else {
        return false;
    };
    let hit = names.contains(&wt.branch);
    cache.0.insert(wt.main_repo_path.clone(), names);
    hit
}

fn is_sandboxed(inst: &Instance) -> bool {
    inst.sandbox_info.as_ref().is_some_and(|s| s.enabled)
}

/// Trash the row, after recording which checkout is the session's. The mark has to be there before
/// the trash intent is saved: a retry or a purge does not trust what it finds at a path. A row that
/// is in the trash already gets no new mark.
pub fn mark_and_trash(inst: &mut Instance) {
    if !inst.is_trashed() {
        if let Err(error) = mark_checkout(inst) {
            tracing::warn!(
                target: "session.trash",
                session = %inst.id,
                path = %inst.project_path,
                "could not mark the session's checkout: {error}"
            );
        }
    }
    inst.trash();
}

/// Mark the checkout at `project_path`, if its `.git` file and git's record name each other.
fn mark_checkout(inst: &Instance) -> std::io::Result<()> {
    use std::io::Write;
    if !is_managed_single_worktree(inst) {
        return Ok(());
    }
    let path = Path::new(&inst.project_path);
    let Some(admin) = checkout_record(inst, path) else {
        return Ok(());
    };
    // While another record has the mark, the files here are a replacement.
    if !is_recorded_at(&admin, path) || marked_record(inst)?.is_some_and(|marked| marked != admin) {
        return Ok(());
    }
    // `create_new`: a session that shares the checkout keeps its mark.
    match std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(admin.join(TRASH_MARKER))
    {
        Ok(mut marker) => {
            let written = marker
                .write_all(inst.id.as_bytes())
                .and_then(|()| marker.sync_all());
            if written.is_err() {
                let _ = std::fs::remove_file(admin.join(TRASH_MARKER));
            }
            written?;
            std::fs::File::open(&admin)?.sync_all()
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn is_recorded_at(admin: &Path, path: &Path) -> bool {
    recorded_path(admin)
        .ok()
        .flatten()
        .is_some_and(|recorded| is_same_path(&recorded, path))
}

/// Whether `path` is this session's checkout: its `.git` file and the record with the session's
/// mark name each other. A path or a branch proves nothing.
fn is_verified_checkout(inst: &Instance, path: &Path) -> bool {
    checkout_record(inst, path)
        .is_some_and(|admin| is_marked(inst, &admin) && is_recorded_at(&admin, path))
}

/// Whether a retried Trash may finish without moving the checkout. The mark proves identity,
/// not that the checkout still has the session's branch. Protected and shared paths stay put.
pub fn can_stay_in_place(inst: &Instance) -> bool {
    let path = Path::new(&inst.project_path);
    !is_managed_single_worktree(inst)
        || (is_verified_checkout(inst, path) && trashed_worktree_location_is_verified(inst))
        || (path.exists() && is_protected_default_branch(inst))
        || (path.exists()
            && crate::session::deletion::paths_in_use_except(&[&inst.id]).covers(path))
}

/// Move a freshly-trashed session's managed worktree into the holding area and
/// repoint `project_path`, capturing the original location in
/// `pre_trash_project_path`. The caller MUST have stopped the live agent first
/// (a running sandbox container holds the dir and the move fails EBUSY); this
/// checks that gate and returns [`RelocateOutcome::Failed`] rather than
/// blocking. Idempotent: a session that already carries
/// `pre_trash_project_path` is [`RelocateOutcome::Skipped`].
pub fn relocate_worktree_to_trash(inst: &mut Instance) -> RelocateOutcome {
    if !inst.is_trashed()
        || !is_managed_single_worktree(inst)
        || inst.has_unresolved_acp_establishment()
    {
        return RelocateOutcome::Skipped;
    }
    if inst.pre_trash_project_path.is_some() {
        return RelocateOutcome::Skipped;
    }
    // A default branch's checkout is infrastructure: sibling tooling expects `<project>/main` to
    // stay where it is, so moving it into the holding area breaks that layout even though the move
    // is reversible.
    if is_protected_default_branch(inst) {
        tracing::info!(
            target: "session.trash",
            session = %inst.id,
            path = %inst.project_path,
            "leaving a default branch's checkout in place instead of relocating it"
        );
        return RelocateOutcome::Skipped;
    }

    let current = PathBuf::from(&inst.project_path);
    // In the holding area, a purge would take the other files for this session's checkout.
    if let Some(holding) = unsaved_move(inst) {
        return RelocateOutcome::Failed {
            reason: unproven_checkout_advice(inst, &holding, Retry::Trash),
        };
    }
    // Moving the checkout would pull the directory out from under the other session.
    if crate::session::deletion::paths_in_use_except(&[&inst.id]).covers(&current) {
        tracing::info!(
            target: "session.trash",
            session = %inst.id,
            path = %inst.project_path,
            "leaving a worktree in place that another session uses"
        );
        return RelocateOutcome::Skipped;
    }
    let Some(target) = trash_holding_path(&current, &inst.id) else {
        return RelocateOutcome::Failed {
            reason: format!("worktree path {} has no parent dir", current.display()),
        };
    };
    if target.exists() {
        return RelocateOutcome::Failed {
            reason: format!("trash holding path {} already exists", target.display()),
        };
    }
    let moved_back = moved_back_record(inst, &current).filter(|admin| is_marked(inst, admin));
    if moved_back.is_none() && !is_verified_checkout(inst, &current) {
        return RelocateOutcome::Failed {
            reason: format!(
                "aoe cannot confirm that {} holds this session's checkout, so Trash did not move \
                 anything. A permanent delete keeps the files there and the branch. If Trash is \
                 unfinished, move anything there somewhere else with `mv` (for a worktree, then run \
                 `git -C {} worktree repair '<new path>'`) and retry Trash",
                current.display(),
                main_repo_arg(inst)
            ),
        };
    }
    if ensure_sandbox_container_released(&inst.id, is_sandboxed(inst)) {
        return RelocateOutcome::Failed {
            reason: "sandbox container still holds the worktree; stop the session first"
                .to_string(),
        };
    }

    let main_repo = inst
        .worktree_info
        .as_ref()
        .map(|w| w.main_repo_path.clone())
        .unwrap_or_default();
    let git = match GitWorktree::new(PathBuf::from(&main_repo)) {
        Ok(g) => g,
        Err(e) => {
            return RelocateOutcome::Failed {
                reason: format!("open main repo {main_repo}: {e}"),
            }
        }
    };
    if let Some(parent) = target.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return RelocateOutcome::Failed {
                reason: format!("create {}: {e}", parent.display()),
            };
        }
    }
    let warning = if let Some(admin) = moved_back {
        match return_to_holding(&git, &admin, &current, &target) {
            Ok(warning) => warning,
            Err(e) => {
                return RelocateOutcome::Failed {
                    reason: format!("move the checkout back into the trash: {e}"),
                }
            }
        }
    } else {
        match git.move_worktree(&current, &target) {
            Ok(moved) => moved.into_warning(),
            Err(e) => {
                return RelocateOutcome::Failed {
                    reason: format!("git worktree move: {e}"),
                }
            }
        }
    };

    discard_sandbox_container_after_move(&inst.id, is_sandboxed(inst));
    inst.pre_trash_project_path = Some(inst.project_path.clone());
    inst.project_path = target.to_string_lossy().into_owned();
    tracing::info!(
        target: "session.trash",
        session = %inst.id,
        from = %current.display(),
        to = %target.display(),
        "relocated trashed worktree into holding area"
    );
    if let Some(warning) = &warning {
        tracing::warn!(target: "session.trash", session = %inst.id, "relocated worktree is degraded: {warning}");
    }
    RelocateOutcome::Relocated {
        from: current,
        to: target,
        warning,
    }
}

/// Moves a checkout that the user took out of `holding` by hand back there. Git's record names the
/// holding area throughout: it is what keeps a purge away from the checkout if this fails.
fn return_to_holding(
    git: &GitWorktree,
    admin: &Path,
    current: &Path,
    holding: &Path,
) -> crate::git::error::Result<Option<String>> {
    let from = current.canonicalize()?;
    std::fs::rename(current, holding)?;
    // A restore that failed half way can have pointed some submodules at `current`.
    let repaired = holding
        .canonicalize()
        .map_err(Into::into)
        .and_then(|to| GitWorktree::repair_moved_submodules(admin, &from, &to))
        .and_then(|warning| match warning {
            Some(warning) => Err(crate::git::error::GitError::WorktreeCommandFailed(warning)),
            None => git.repair_moved_worktree(holding),
        });
    match repaired {
        Ok(warning) => Ok(warning),
        Err(error) => {
            std::fs::rename(holding, current)?;
            Err(crate::git::error::GitError::WorktreeCommandFailed(format!(
                "the checkout is back at {}: {error}",
                current.display()
            )))
        }
    }
}

/// Whether an interrupted Trash moved this session's checkout to `holding`.
fn holding_matches_registered_worktree(inst: &Instance, holding: &Path, original: &Path) -> bool {
    if matches!(holding.try_exists(), Ok(false)) || !holds_own_checkout(inst, holding) {
        return false;
    }
    let Some(info) = inst.worktree_info.as_ref() else {
        return false;
    };
    let Ok(holding) = holding.canonicalize() else {
        return false;
    };
    let Ok(git) = GitWorktree::new(PathBuf::from(&info.main_repo_path)) else {
        return false;
    };
    let Ok(entries) = git.list_worktrees() else {
        return false;
    };
    let current = original.canonicalize().ok();
    !entries
        .iter()
        .any(|entry| current.as_ref() == Some(&entry.path))
        && entries.iter().any(|entry| {
            entry.path == holding && entry.branch.as_deref() == Some(info.branch.as_str())
        })
}

/// Inspect a proven holding move whose updated path was not saved. Does not repair or mutate it.
pub fn owned_holding_checkout(inst: &Instance) -> Option<PathBuf> {
    if inst.pre_trash_project_path.is_some() || !is_managed_single_worktree(inst) {
        return None;
    }
    let original = Path::new(&inst.project_path);
    let holding = trash_holding_path(original, &inst.id)?;
    holding_matches_registered_worktree(inst, &holding, original).then_some(holding)
}

/// Automatic rescue needs the marked checkout on the expected branch in holding.
fn is_verified_default_checkout_in_holding(inst: &Instance, holding: &Path) -> bool {
    if !std::fs::symlink_metadata(holding).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    let Some(admin) = checkout_record(inst, holding) else {
        return false;
    };
    is_recorded_at(&admin, holding)
        && inst.worktree_info.as_ref().is_some_and(|info| {
            GitWorktree::get_current_branch(holding).is_ok_and(|branch| branch == info.branch)
        })
        && is_marked(inst, &admin)
}

fn trashed_worktree_location_is_verified(inst: &Instance) -> bool {
    if !is_managed_single_worktree(inst) {
        return true;
    }
    // Path and branch also fit a second worktree of the same branch.
    if unsaved_move(inst).is_some() {
        return false;
    }
    let Some(info) = inst.worktree_info.as_ref() else {
        return false;
    };
    let Ok(path) = Path::new(&inst.project_path).canonicalize() else {
        return false;
    };
    let Ok(git) = GitWorktree::new(PathBuf::from(&info.main_repo_path)) else {
        return false;
    };
    let Ok(entries) = git.list_worktrees() else {
        return false;
    };
    entries
        .iter()
        .any(|entry| entry.path == path && entry.branch.as_deref() == Some(info.branch.as_str()))
}

/// Whether the user moved this session's checkout back to `original` by hand: its `.git` file names
/// the record that git still has for the holding area. A new worktree or another repository has a
/// record of its own.
fn is_moved_back_by_hand(inst: &Instance, original: &Path) -> bool {
    moved_back_record(inst, original).is_some()
}

/// The admin directory of a checkout that [`is_moved_back_by_hand`].
fn moved_back_record(inst: &Instance, original: &Path) -> Option<PathBuf> {
    checkout_record(inst, original).filter(|admin| {
        let recorded = recorded_path(admin).ok().flatten();
        recorded.is_some_and(|path| is_holding_path(&path, &inst.id))
    })
}

/// Whether a restore may take `original` as the checkout. It also accepts a worktree that git records
/// there, as an interrupted restore leaves it. The user can have made that one, so a restored row
/// owns it only with the session's mark ([`left_in_place`]).
fn is_own_checkout(inst: &Instance, original: &Path) -> bool {
    moved_back_record(inst, original)
        .is_some_and(|admin| is_marked(inst, &admin) || matches!(marked_record(inst), Ok(None)))
        || (checkout_record(inst, original).is_some()
            && trashed_worktree_location_is_verified(&at_path(inst, original)))
}

/// `None` when there is nothing to read, as opposed to a read that failed.
fn if_present<T>(read: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error) => match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => Ok(None),
            _ => Err(error),
        },
    }
}

/// The checkout path that the admin directory `admin` records.
fn recorded_path(admin: &Path) -> std::io::Result<Option<PathBuf>> {
    let recorded = match crate::git::cleanup::read_regular_metadata(&admin.join("gitdir")) {
        Ok(recorded) => recorded,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            // A surviving admin entry without its backlink is damaged, not an absent record.
            if if_present(std::fs::symlink_metadata(admin))?.is_some() {
                return Err(error);
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let recorded = String::from_utf8_lossy(&recorded);
    // Git can record it relative to the admin directory.
    let recorded = crate::git::template::lexical_normalize(&admin.join(recorded.trim()));
    Ok(recorded.parent().map(Path::to_path_buf))
}

/// The admin directories of the worktrees in the session's repository.
fn worktree_records(inst: &Instance) -> std::io::Result<Vec<PathBuf>> {
    let Some(info) = inst.worktree_info.as_ref() else {
        return Ok(Vec::new());
    };
    let repo = match git2::Repository::open(&info.main_repo_path) {
        Ok(repo) => repo,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(std::io::Error::other(error)),
    };
    let records = repo.commondir().join("worktrees").canonicalize();
    let Some(records) = if_present(records)? else {
        return Ok(Vec::new());
    };
    std::fs::read_dir(records)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect()
}

/// The admin directory that git records in the holding area: the session's if [`is_marked`], else
/// possibly another worktree's. Fails when a record that cannot be read may be that one.
fn holding_record(inst: &Instance) -> std::io::Result<Option<PathBuf>> {
    let mut unread = None;
    let mut unmarked = None;
    for admin in worktree_records(inst)? {
        match recorded_path(&admin) {
            Ok(Some(path)) if is_holding_path(&path, &inst.id) => {
                if is_marked(inst, &admin) {
                    return Ok(Some(admin));
                }
                unmarked = Some(admin);
            }
            Ok(_) => {}
            Err(error) => unread = Some(error),
        }
    }
    match (unmarked, unread) {
        (None, Some(error)) => Err(error),
        (unmarked, _) => Ok(unmarked),
    }
}

fn marked_session(admin: &Path) -> std::io::Result<Option<String>> {
    if_present(crate::git::cleanup::read_regular_metadata(
        &admin.join(TRASH_MARKER),
    ))?
    .map(|bytes| {
        String::from_utf8(bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    })
    .transpose()
}

/// Whether Trash marked `admin` for this session. Versions before [`TRASH_MARKER`] left no mark, and
/// nothing else tells their checkout from another worktree that was moved into its place.
fn is_marked(inst: &Instance, admin: &Path) -> bool {
    marked_session(admin).is_ok_and(|id| id.as_ref() == Some(&inst.id))
}

/// The record that Trash marked for this session, wherever its checkout is now. While there is one,
/// no other record's checkout is the session's.
fn marked_record(inst: &Instance) -> std::io::Result<Option<PathBuf>> {
    for admin in worktree_records(inst)? {
        if marked_session(&admin)?.as_ref() == Some(&inst.id) {
            return Ok(Some(admin));
        }
    }
    Ok(None)
}

/// Where git records the marked checkout, when that is not the holding area.
fn marked_outside_holding(inst: &Instance) -> Option<PathBuf> {
    let path = recorded_path(&marked_record(inst).ok()??).ok()??;
    (!is_holding_path(&path, &inst.id)).then_some(path)
}

fn is_same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

pub(crate) fn records_are_readable(inst: &Instance) -> bool {
    holding_record(inst).is_ok()
}

/// Where Trash moved the checkout when a crash lost that path. The files at the original path are
/// the checkout when their record has the mark. With no marked record at all, they must be the ones
/// that a record in the holding area names, if git has such a record. A record that cannot be read
/// counts as that one.
pub(crate) fn unsaved_move(inst: &Instance) -> Option<PathBuf> {
    let original = Path::new(&inst.project_path);
    if inst.pre_trash_project_path.is_some()
        || !is_managed_single_worktree(inst)
        || is_holding_path(original, &inst.id)
    {
        return None;
    }
    let holding = trash_holding_path(original, &inst.id)?;
    let is_checkout = match holding_record(inst) {
        Ok(moved) => match checkout_record(inst, original) {
            Some(admin) if is_marked(inst, &admin) => true,
            admin => {
                let unmarked = || matches!(marked_record(inst), Ok(None));
                match moved {
                    Some(moved) => admin == Some(moved) && unmarked(),
                    None => !original.exists() || unmarked(),
                }
            }
        },
        Err(_) => false,
    };
    (!is_checkout).then_some(holding)
}

/// Says why the files at `project_path`, if any, do not count as the checkout.
pub(crate) fn unproven_checkout(inst: &Instance, holding: &Path) -> String {
    let original = &inst.project_path;
    if let Err(error) = holding_record(inst) {
        return format!(
            "git's worktree records in {} cannot be read ({error}), so aoe cannot tell whether \
             {original} is this session's checkout",
            main_repo_arg(inst)
        );
    }
    if let Some(path) = marked_outside_holding(inst) {
        if is_same_path(&path, Path::new(original)) {
            return format!("the files at {original} are not this session's checkout");
        }
        return format!(
            "git records this session's checkout at {}, so it is not taken from {original}",
            path.display()
        );
    }
    if !Path::new(original).exists() {
        let holding_path = holding.display();
        return if holding.exists() {
            format!(
                "the checkout is in {holding_path}, but git could not confirm that it belongs to \
                 this session"
            )
        } else {
            format!(
                "the checkout is not at {original}, and not at {holding_path}, where git still \
                 records it"
            )
        };
    }
    if matches!(holding_record(inst), Ok(None)) {
        return format!(
            "git does not record this session's checkout at {original}, so the files there may be \
             another one"
        );
    }
    if holding.exists() {
        return format!(
            "the checkout was moved to {}, and the files at {original} are not it",
            holding.display()
        );
    }
    format!(
        "git still records this session's checkout at {}, so the files at {original} may be another \
         one",
        holding.display()
    )
}

#[derive(Clone, Copy)]
enum Retry {
    Trash,
    Restore,
}

/// [`unproven_checkout`] for a session that stays, with what to do before `retry`.
fn unproven_checkout_advice(inst: &Instance, holding: &Path, retry_with: Retry) -> String {
    use crate::session::environment::shell_escape;
    let original = &inst.project_path;
    let why = unproven_checkout(inst, holding);
    let retry = match retry_with {
        Retry::Trash => "retry Trash",
        Retry::Restore => "restore again",
    };
    if holding_record(inst).is_err() {
        return format!("{why}. Make them readable and {retry}");
    }
    let occupied = Path::new(original).exists();
    if let Some(path) = marked_outside_holding(inst) {
        let repo = main_repo_arg(inst);
        // Not `git worktree move`: it refuses submodules, and files that git records elsewhere.
        return format!(
            "{why}. Move any files at {original} and {} somewhere else with `mv` (for a worktree, \
             then run `git -C {repo} worktree repair '<new path>'`). Then move the session's \
             checkout back to {original} with `mv`, run `git -C {repo} worktree repair {}` and \
             {retry}. If you deleted it, run `{}` to free the branch",
            holding.display(),
            shell_escape(original),
            remove_record(inst, &path)
        );
    }
    // Without a mark, no files here can be proved to be the checkout.
    if matches!(retry_with, Retry::Trash)
        && matches!(marked_record(inst), Ok(None))
        && (occupied || holding.exists())
    {
        return format!(
            "{why}. Move the files at {original} and {} somewhere else with `mv` (for a worktree, \
             then run `git -C {} worktree repair '<new path>'`) and retry Trash",
            holding.display(),
            main_repo_arg(inst)
        );
    }
    if occupied && matches!(holding_record(inst), Ok(None)) {
        return format!(
            "{why}. Move those files somewhere else and the session's checkout to {original}, both \
             with `mv` (for a worktree, then run `git -C {} worktree repair '<new path>'`), and \
             {retry}",
            main_repo_arg(inst)
        );
    }
    if holding.exists() && !occupied {
        return format!(
            // Not `git worktree move`, which refuses a checkout with submodules.
            "{why}; try again, or run `mv {} {}` and {retry}",
            shell_escape(&holding.to_string_lossy()),
            shell_escape(original)
        );
    }
    if holding.exists() {
        return format!(
            "{why}; move those files somewhere else with `mv` (for a worktree, then run `git -C {} \
             worktree repair '<new path>'`) and {retry}",
            main_repo_arg(inst)
        );
    }
    let remove_record = remove_record(inst, holding);
    if !occupied {
        return format!(
            "{why}. If you moved it, move it to {original} and {retry}. If you deleted it, run \
             `{remove_record}` to free the branch"
        );
    }
    if matches!(retry_with, Retry::Trash) {
        return format!(
            "{why}. Move those files somewhere else with `mv` (for a worktree, then run `git -C {} \
             worktree repair '<new path>'`). Then, if you moved the session's checkout, move it to \
             {original}; if you deleted it, run `{remove_record}`. Then {retry}",
            main_repo_arg(inst)
        );
    }
    let branch = inst.worktree_info.as_ref().map_or("", |info| &info.branch);
    format!(
        "{why}. If you moved the session's checkout, move those files somewhere else with `mv` (for \
         a worktree, then run `git -C {repo} worktree repair '<new path>'`), move the checkout to \
         {original} and {retry}. If you deleted it, run `{remove_record}`. Restore then uses a \
         worktree of branch '{branch}' at {original}; if there is none, move those files away and \
         make one with `git -C {repo} worktree add {} {}`, then {retry}",
        shell_escape(original),
        shell_escape(branch),
        repo = main_repo_arg(inst)
    )
}

fn remove_record(inst: &Instance, holding: &Path) -> String {
    use crate::session::environment::shell_escape;
    format!(
        "git -C {} worktree remove -f -f {}",
        main_repo_arg(inst),
        shell_escape(&holding.to_string_lossy())
    )
}

fn main_repo_arg(inst: &Instance) -> String {
    let info = inst.worktree_info.as_ref();
    info.map(|info| crate::session::environment::shell_escape(&info.main_repo_path))
        .unwrap_or_default()
}

/// The git commands that update the record of a checkout that left `holding` without git.
pub(crate) fn settle_record(inst: &Instance, holding: &Path) -> String {
    // A record in the holding area is then another worktree's.
    if let Some(path) = marked_outside_holding(inst) {
        if checkout_record(inst, &path).is_some_and(|admin| is_marked(inst, &admin)) {
            return format!(
                "The session's checkout at {} was not changed",
                path.display()
            );
        }
        return finish_record(inst, &path);
    }
    match holding_record(inst) {
        Ok(Some(admin)) if !holding.exists() || is_marked(inst, &admin) => {
            finish_record(inst, holding)
        }
        Ok(_) => "Check the files before you delete them".to_string(),
        Err(error) => format!(
            "Git's worktree records in {} cannot be read ({error})",
            main_repo_arg(inst)
        ),
    }
}

/// What to run for a checkout that is no longer at `recorded`, where git has it.
fn finish_record(inst: &Instance, recorded: &Path) -> String {
    // Git would remove another worktree that is there now.
    let first = if recorded.exists() {
        "move the files that are there now somewhere else and "
    } else {
        ""
    };
    format!(
        "If you moved the checkout, run `git -C {} worktree repair '<new path>'`. If you deleted \
         it, {first}run `{}` to free the branch",
        main_repo_arg(inst),
        remove_record(inst, recorded)
    )
}

/// [`is_verified_checkout`] for the holding area. The mark goes away with a record that git pruned,
/// so a `.git` file that names one proves nothing: any other worktree of the repository can have it.
fn holds_own_checkout(inst: &Instance, holding: &Path) -> bool {
    let repo = inst.worktree_info.as_ref().map(|info| &info.main_repo_path);
    if repo.is_some_and(|repo| git2::Repository::open(repo).is_err()) {
        // A purge fails without the repository, and removes nothing.
        return true;
    }
    is_verified_checkout(inst, holding)
}

/// Whether files at a trashed session's original path lack proof that they are its checkout.
/// The holding area is [`left_holding_without_git`]'s.
pub(crate) fn has_unverified_checkout(inst: &Instance) -> bool {
    let path = Path::new(&inst.project_path);
    inst.is_trashed()
        && is_managed_single_worktree(inst)
        && !is_holding_path(path, &inst.id)
        && path.exists()
        && !is_verified_checkout(inst, path)
}

/// The holding path of a checkout that something other than git moved or deleted, also when other
/// files are there now. After a crash lost the holding path, the row can name the place it was moved
/// back to.
pub(crate) fn left_holding_without_git(inst: &Instance) -> Option<PathBuf> {
    if !is_managed_single_worktree(inst) {
        return None;
    }
    let current = Path::new(&inst.project_path);
    if is_holding_path(current, &inst.id) {
        if !matches!(current.try_exists(), Ok(false)) {
            return (!holds_own_checkout(inst, current)).then(|| current.to_path_buf());
        }
    } else if !is_moved_back_by_hand(inst, current) {
        return None;
    }
    match holding_record(inst) {
        Ok(admin) => recorded_path(&admin?).ok().flatten(),
        Err(_) => Some(current.to_path_buf()),
    }
}

/// The admin directory that the `.git` file at `original` names, if it is in the session's repository.
fn checkout_record(inst: &Instance, original: &Path) -> Option<PathBuf> {
    let info = inst.worktree_info.as_ref()?;
    let repo = git2::Repository::open(&info.main_repo_path).ok()?;
    let records = repo.commondir().join("worktrees").canonicalize().ok()?;
    let pointer = crate::git::cleanup::read_linked_worktree_gitdir(original)?;
    // After a move by hand, a relative pointer still counts from the holding area.
    let admin = pointer.canonicalize().ok().or_else(|| {
        let holding = trash_holding_path(&original.canonicalize().ok()?, &inst.id)?;
        let relative = pointer.strip_prefix(original).ok()?;
        crate::git::template::lexical_normalize(&holding.join(relative))
            .canonicalize()
            .ok()
    })?;
    (admin.parent() == Some(&records)).then_some(admin)
}

fn at_path(inst: &Instance, path: &Path) -> Instance {
    let mut inst = inst.clone();
    inst.project_path = path.to_string_lossy().into_owned();
    inst.pre_trash_project_path = None;
    inst
}

/// Point the row at its checkout in `original`. The row stays as it is when git's links to a
/// checkout that was moved by hand, or to its submodules, fail to be read or repaired. Returns a
/// warning when readable submodule links were skipped or the parent pointer stays absolute.
fn point_at_original(
    inst: &mut Instance,
    original: &Path,
) -> crate::git::error::Result<Option<String>> {
    let restored = at_path(inst, original);
    // Before git's record of the checkout changes: that record keeps a purge away from the checkout
    // if this fails, and lets the next restore find it.
    let mut submodule_warning = None;
    if let Some(admin) = checkout_record(inst, original) {
        let original = original.canonicalize()?;
        if let Some(holding) = trash_holding_path(&original, &inst.id) {
            submodule_warning = GitWorktree::repair_moved_submodules(&admin, &holding, &original)?
                .map(|warning| format!("In {}: {warning}", original.display()));
        }
    }
    let mut warning = None;
    if !trashed_worktree_location_is_verified(&restored) {
        let main_repo = inst
            .worktree_info
            .as_ref()
            .map(|info| PathBuf::from(&info.main_repo_path))
            .unwrap_or_default();
        warning = GitWorktree::new(main_repo)?.repair_moved_worktree(original)?;
    }
    *inst = restored;
    Ok(submodule_warning
        .into_iter()
        .chain(warning)
        .reduce(|first, second| format!("{first}. {second}")))
}

fn accept_at_original(inst: &mut Instance, original: &Path) -> RestoreOutcome {
    if let Some(refused) = refuse_unsafe_restore_target(inst, original) {
        return refused;
    }
    let from = PathBuf::from(&inst.project_path);
    match point_at_original(inst, original) {
        Ok(degraded) => left_in_place(inst, from, degraded),
        Err(error) => RestoreOutcome::Failed {
            reason: format!(
                "the checkout is back at {}, but git could not repair its links to the \
                 repository or to its submodules. The session is still in the trash; restore it again. Detail: \
                 {error}",
                original.display()
            ),
        },
    }
}

/// A purge mark is independent of Trash ownership. Never repair or disown its checkout without
/// the session's mark, or follow a marked checkout whose branch no longer matches the row.
fn refuse_unsafe_restore_target(inst: &Instance, path: &Path) -> Option<RestoreOutcome> {
    let admin = checkout_record(inst, path);
    let owned = admin.as_ref().is_some_and(|admin| is_marked(inst, admin));
    // A manual return can leave the relative `.git` pointer broken until repair. Read the marker
    // through the resolved admin record, not only through the checkout's still-broken pointer.
    let purging = admin
        .as_ref()
        .is_some_and(|admin| admin.join(crate::git::PURGE_MARKER).exists())
        || GitWorktree::is_purging(path);
    if purging && !owned {
        return Some(RestoreOutcome::Failed {
            reason: format!(
                "{} is marked for an unfinished delete, and aoe cannot confirm that it is this \
                 session's checkout. Restore did not change it; the session is still in the trash",
                path.display()
            ),
        });
    }
    let following = !is_same_path(path, Path::new(&inst.project_path))
        && inst
            .pre_trash_project_path
            .as_deref()
            .is_none_or(|original| !is_same_path(path, Path::new(original)));
    if owned
        && following
        && inst.worktree_info.as_ref().is_some_and(|info| {
            !admin.as_ref().is_some_and(|admin| {
                crate::git::open_repo_at(admin).is_ok_and(|repo| {
                    repo.head().is_ok_and(|head| {
                        head.is_branch()
                            && head.shorthand().is_ok_and(|branch| branch == info.branch)
                    })
                })
            })
        })
    {
        return Some(RestoreOutcome::Failed {
            reason: format!(
                "the marked checkout at {} is no longer on the session's branch. Restore did not \
                 change it; switch it back to the session's branch before restoring",
                path.display()
            ),
        });
    }
    None
}

/// Claims the session's marked checkout at `path`, taking it back first when an unfinished delete
/// hid it, and returns where it is now. Refuses while that delete runs or another session uses it.
fn claim_marked_checkout(inst: &Instance, path: &Path) -> Result<PathBuf, RestoreOutcome> {
    let failed = |reason| Err(RestoreOutcome::Failed { reason });
    let other_paths = crate::session::deletion::paths_in_use_except(&[&inst.id]);
    if other_paths.covers(path) {
        return failed(format!(
            "aoe could not confirm that no other session uses {}. The session is still in the trash",
            path.display()
        ));
    }
    if ensure_sandbox_container_released(&inst.id, is_sandboxed(inst)) {
        return failed(
            "sandbox container still holds the worktree; stop the session first".to_string(),
        );
    }
    // Cleanup can remove a hidden checkout even while Restore points at it.
    let found = if GitWorktree::is_purging(path) {
        crate::session::deletion::take_back_from_delete(inst, path, &other_paths)
    } else {
        Ok(path.to_path_buf())
    };
    match found {
        Ok(found) if !GitWorktree::is_purging(&found) && is_verified_checkout(inst, &found) => {
            Ok(found)
        }
        found => {
            let detail = found
                .err()
                .map(|error| format!(" Detail: {error}"))
                .unwrap_or_default();
            failed(format!(
                "a delete of this session did not finish, and aoe could not take its checkout \
                 back from {}. The session is still in the trash; restore it again, or delete \
                 it.{detail}",
                path.display()
            ))
        }
    }
}

/// The result for a checkout that Restore did not move itself. The row goes to the checkout with
/// the session's mark. Without one it stops owning what is at its path: a later delete keeps the
/// files and the branch, and nothing looks for a checkout of that branch elsewhere.
fn left_in_place(inst: &mut Instance, from: PathBuf, degraded: Option<String>) -> RestoreOutcome {
    let mut disowned = None;
    if is_managed_single_worktree(inst) {
        // `git worktree move` takes the mark along.
        let marked = marked_record(inst)
            .ok()
            .flatten()
            .and_then(|admin| recorded_path(&admin).ok().flatten())
            .filter(|path| is_verified_checkout(inst, path));
        if let Some(path) = marked.as_deref() {
            if let Some(refused) = refuse_unsafe_restore_target(inst, path) {
                return refused;
            }
        }
        match marked {
            Some(path)
                if GitWorktree::is_purging(&path)
                    || !is_same_path(&path, Path::new(&inst.project_path)) =>
            {
                match claim_marked_checkout(inst, &path) {
                    Ok(found) => inst.project_path = found.to_string_lossy().into_owned(),
                    Err(refused) => return refused,
                }
            }
            Some(_) => {}
            None => {
                disowned = Some(format!(
                    "aoe cannot confirm that {} holds the checkout it made, so deleting this \
                     session will keep the files there and the branch",
                    inst.project_path
                ));
                if let Some(info) = inst.worktree_info.as_mut() {
                    info.managed_by_aoe = false;
                }
            }
        }
    }
    match degraded
        .into_iter()
        .chain(disowned)
        .reduce(|first, second| format!("{first}. {second}"))
    {
        None => RestoreOutcome::NoChange,
        warning => RestoreOutcome::Restored {
            from,
            to: PathBuf::from(&inst.project_path),
            warning,
        },
    }
}

pub fn trashed_worktree_paths_are_missing(inst: &Instance) -> bool {
    if !inst.is_trashed() || !is_managed_single_worktree(inst) {
        return false;
    }
    let current = Path::new(&inst.project_path);
    let original = inst
        .pre_trash_project_path
        .as_deref()
        .map(Path::new)
        .unwrap_or(current);
    if !current.is_absolute()
        || !original.is_absolute()
        || (inst.pre_trash_project_path.is_none() && is_holding_path(current, &inst.id))
    {
        return false;
    }
    let Some(holding) = trash_holding_path(original, &inst.id) else {
        return false;
    };
    let missing = |path: &Path| {
        let mut candidate = path.components().as_path();
        let mut absent = false;
        loop {
            match std::fs::symlink_metadata(candidate) {
                Ok(metadata) => return absent && metadata.is_dir(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    absent = true;
                    let Some(parent) = candidate.parent() else {
                        return false;
                    };
                    candidate = parent;
                }
                Err(_) => return false,
            }
        }
    };
    // A missing leaf below a dangling link is not proven absence.
    missing(current)
        && (original == current || missing(original))
        && (holding == current || holding == original || missing(&holding))
}

/// Recover a proven holding move while the caller owns a retried Trash transition.
pub fn recover_trashed_worktree_move(inst: &mut Instance) -> Option<RelocateOutcome> {
    let ReconcilePlan::PointAtHolding { holding, original } = plan_trashed_reconcile(inst) else {
        return None;
    };
    Some(finish_holding_move(inst, holding, original))
}

/// The marked checkout can be in holding after a failed manual-return rollback, not only after a
/// successful move whose row write was lost. Finish its repairs before publishing that location.
fn finish_holding_move(
    inst: &mut Instance,
    holding: PathBuf,
    original: PathBuf,
) -> RelocateOutcome {
    let repaired = (|| -> crate::git::error::Result<Option<String>> {
        let admin = checkout_record(inst, &holding).ok_or_else(|| {
            std::io::Error::other("the holding checkout has no readable admin directory")
        })?;
        let to = holding.canonicalize()?;
        // The original leaf may have been recreated as a symlink after the failed move. Its
        // replacement must not change the source prefix whose submodule links need repair.
        let from = original
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(original.file_name())
            .map_or_else(|| original.clone(), |(parent, leaf)| parent.join(leaf));
        if let Some(warning) = GitWorktree::repair_moved_submodules(&admin, &from, &to)? {
            return Err(crate::git::error::GitError::WorktreeCommandFailed(format!(
                "In {}: {warning}",
                holding.display()
            )));
        }
        let main_repo = &inst
            .worktree_info
            .as_ref()
            .expect("managed worktree")
            .main_repo_path;
        GitWorktree::new(PathBuf::from(main_repo))?.repair_moved_worktree(&holding)
    })();
    let warning = match repaired {
        Ok(warning) => warning,
        Err(error) => {
            return RelocateOutcome::Failed {
                reason: format!(
                    "the checkout is in holding but its Git links still need repair: {error}"
                ),
            };
        }
    };
    inst.project_path = holding.to_string_lossy().into_owned();
    inst.pre_trash_project_path = Some(original.to_string_lossy().into_owned());
    RelocateOutcome::Relocated {
        from: original,
        to: holding,
        warning,
    }
}

/// Stop the sandbox before moving its managed worktree into the holding area.
/// Caller holds identity then lifecycle, owns the durable Trash reservation,
/// and supplies the source profile. Ownership is rechecked after container stop.
/// Blocking: container stop and git movement must run off the UI/async thread.
pub fn prepare_trashed_worktree(inst: &mut Instance) -> RelocateOutcome {
    if let Err(error) =
        crate::session::worktree_edit::stop_sandbox_container(&inst.id, is_sandboxed(inst))
    {
        tracing::warn!(
            target: "session.trash",
            session = %inst.id,
            "stopping sandbox container before trash relocation failed: {error}"
        );
    }
    relocate_worktree_to_trash(inst)
}

#[cfg(test)]
fn prepare_trashed_worktree_with(
    inst: &mut Instance,
    stop_container: impl FnOnce(&str, bool),
) -> RelocateOutcome {
    stop_container(&inst.id, is_sandboxed(inst));
    relocate_worktree_to_trash(inst)
}

#[derive(Debug, Clone)]
pub struct TrashRelocation {
    pub new_project_path: String,
    pub pre_trash_project_path: Option<String>,
}

/// Undo a trash relocation that landed after the row had already been
/// restored: the worker's still-trashed re-check and the `git worktree move`
/// are not atomic, so a restore squeezing between them leaves a live,
/// untrashed row pointing at its original path while the worktree sits in the
/// holding area. Moves the worktree back so the live row's `project_path` is
/// real again; the row itself needs no persist (it already points at the
/// original). `live` supplies the repo metadata and container gate; the
/// relocation supplies the two paths. Strict like restore: never lands the
/// worktree anywhere but where it came from.
pub fn undo_raced_relocation(live: &Instance, relocation: &TrashRelocation) -> RestoreOutcome {
    let Some(original) = relocation.pre_trash_project_path.clone() else {
        return RestoreOutcome::NoChange;
    };
    let mut tmp = live.clone();
    tmp.project_path = relocation.new_project_path.clone();
    tmp.pre_trash_project_path = Some(original);
    restore_worktree_location(&mut tmp)
}

/// Trash moved the checkout, but a crash lost the new path. A restore can come before the
/// background reconcile repairs that. Fails when the checkout is in the holding area and cannot be
/// confirmed as this session's.
fn point_at_unsaved_move(inst: &mut Instance) -> Result<(), String> {
    if inst.pre_trash_project_path.is_some() || !is_managed_single_worktree(inst) {
        return Ok(());
    }
    let original = PathBuf::from(&inst.project_path);
    let Some(holding) = trash_holding_path(&original, &inst.id) else {
        return Ok(());
    };
    if holding_matches_registered_worktree(inst, &holding, &original) {
        if let RelocateOutcome::Failed { reason } = finish_holding_move(inst, holding, original) {
            return Err(reason);
        }
    } else if ((original.exists() || !records_are_readable(inst)) && unsaved_move(inst).is_some())
        || (holding.exists() && !original.exists())
    {
        return Err(unproven_checkout_advice(inst, &holding, Retry::Restore));
    }
    Ok(())
}

/// Move a trashed session's worktree back to its pre-trash location and clear
/// `pre_trash_project_path`. Strict: if the original path is now occupied, the
/// session stays trashed and the caller surfaces the failure, rather than
/// silently restoring it to a different path.
pub fn restore_worktree_location(inst: &mut Instance) -> RestoreOutcome {
    if let Some(refused) = refuse_unsafe_restore_target(inst, Path::new(&inst.project_path)) {
        return refused;
    }
    if let Err(reason) = point_at_unsaved_move(inst) {
        return RestoreOutcome::Failed { reason };
    }
    // After a crash lost the new path, a checkout moved back by hand has no recorded original.
    let current = inst.project_path.clone();
    if inst.pre_trash_project_path.is_none() && is_moved_back_by_hand(inst, Path::new(&current)) {
        return accept_at_original(inst, Path::new(&current));
    }
    let Some(original) = inst.pre_trash_project_path.clone() else {
        return left_in_place(inst, PathBuf::from(current), None);
    };
    let original = PathBuf::from(original);
    let current = PathBuf::from(&inst.project_path);
    if current == original {
        // Never actually moved (relocation failed at trash time), or already
        // back. Drop the marker so the row looks un-relocated again.
        inst.pre_trash_project_path = None;
        return left_in_place(inst, current, None);
    }
    // An unfinished delete can leave the checkout hidden here, or set aside next to it.
    let hidden = super::orphans::purge_aside_path(inst)
        .into_iter()
        .chain([current.clone()])
        .find(|path| GitWorktree::is_purging(path) && is_verified_checkout(inst, path));
    if let Some(hidden) = hidden {
        if let Err(refused) = claim_marked_checkout(inst, &hidden) {
            return refused;
        }
    }
    let holding_missing = matches!(current.try_exists(), Ok(false));
    if !holding_missing && !is_verified_checkout(inst, &current) {
        if !records_are_readable(inst) {
            let at_current = at_path(inst, &current);
            return RestoreOutcome::Failed {
                reason: unproven_checkout_advice(&at_current, &current, Retry::Restore),
            };
        }
        return RestoreOutcome::Failed {
            reason: format!(
                "aoe cannot confirm that {} is this session's checkout, so Restore did not move \
                 or claim it. The session is still in the trash. This also applies to trash \
                 created by older versions. Inspect the files with `git -C {} status` and \
                 recover them with Git before deleting the trashed session; deletion keeps \
                 unverified files and the branch",
                current.display(),
                crate::session::environment::shell_escape(&current.to_string_lossy())
            ),
        };
    }
    if ensure_sandbox_container_released(&inst.id, is_sandboxed(inst)) {
        return RestoreOutcome::Failed {
            reason: "sandbox container still holds the worktree; stop the session first"
                .to_string(),
        };
    }
    if original.exists() {
        // The user moved the checkout back, or an earlier restore did and a crash lost that.
        if holding_missing && !current.exists() && is_own_checkout(inst, &original) {
            return accept_at_original(inst, &original);
        }
        if holding_missing {
            let at_original = at_path(inst, &original);
            if let Some(holding) = unsaved_move(&at_original) {
                return RestoreOutcome::Failed {
                    reason: unproven_checkout_advice(&at_original, &holding, Retry::Restore),
                };
            }
            let branch = inst.worktree_info.as_ref().map_or("", |info| &info.branch);
            return RestoreOutcome::Failed {
                reason: format!(
                    "the checkout is no longer in the trash. The session is still in the trash, \
                     and the files at {} were not changed. If they are the checkout, check out \
                     branch '{branch}' there and restore again. If you moved the checkout \
                     somewhere else, move these files away, put the checkout back at {} and \
                     restore again",
                    original.display(),
                    current.display()
                ),
            };
        }
        return RestoreOutcome::Failed {
            reason: format!(
                "original worktree path {} is occupied; move or remove it first",
                original.display()
            ),
        };
    }
    if holding_missing {
        return RestoreOutcome::Failed {
            reason: format!(
                "the checkout is no longer at {}. The session is still in the trash. If you \
                 moved the checkout, locate it with Git and return it before trying Restore again",
                current.display()
            ),
        };
    }
    move_checkout_out_of_holding(inst, current, original)
}

fn move_checkout_out_of_holding(
    inst: &mut Instance,
    current: PathBuf,
    original: PathBuf,
) -> RestoreOutcome {
    let main_repo = inst
        .worktree_info
        .as_ref()
        .map(|w| w.main_repo_path.clone())
        .unwrap_or_default();
    let git = match GitWorktree::new(PathBuf::from(&main_repo)) {
        Ok(g) => g,
        Err(e) => {
            return RestoreOutcome::Failed {
                reason: format!("open main repo {main_repo}: {e}"),
            }
        }
    };
    let warning = match git.move_worktree(&current, &original) {
        Ok(moved) => moved.into_warning(),
        Err(e) => {
            return RestoreOutcome::Failed {
                reason: format!("git worktree move: {e}"),
            }
        }
    };
    discard_sandbox_container_after_move(&inst.id, is_sandboxed(inst));
    inst.project_path = original.to_string_lossy().into_owned();
    inst.pre_trash_project_path = None;
    tracing::info!(
        target: "session.trash",
        session = %inst.id,
        from = %current.display(),
        to = %original.display(),
        "restored worktree from holding area"
    );
    if let Some(warning) = &warning {
        tracing::warn!(target: "session.trash", session = %inst.id, "restored worktree is degraded: {warning}");
    }
    RestoreOutcome::Restored {
        from: current,
        to: original,
        warning,
    }
}

/// What a load-time reconcile would do to one trashed row.
///
/// Decided from the recorded paths and the filesystem alone, so a sweep can
/// drop a row that needs nothing before opening storage, taking its lifecycle
/// flock, or spawning git. That pre-filter is the whole point of the split:
/// the cost used to be paid per trashed row whether or not anything changed
/// (#3611).
#[derive(Debug, PartialEq, Eq)]
enum ReconcilePlan {
    /// The row is consistent, or is not one this pass owns.
    Nothing,
    /// Move a protected default branch's checkout back out of the holding
    /// area (#3215).
    RestoreDefaultBranch { holding: PathBuf, original: PathBuf },
    /// Legacy backfill: relocate a worktree still sitting in the active dir.
    Relocate,
    /// The worktree is in the holding area but the pointer persist was lost.
    PointAtHolding { holding: PathBuf, original: PathBuf },
}

/// Any pane Trash stops (agent, terminals, tools) still alive. A failed scan reads as alive:
/// only a confirmed absence lets the checkout move.
pub(crate) fn has_live_owned_pane(inst: &Instance) -> bool {
    match crate::tmux::scan_live_sessions() {
        crate::tmux::LiveScan::NoServer => false,
        crate::tmux::LiveScan::Unknown => true,
        crate::tmux::LiveScan::Sessions(live) => {
            crate::tmux::any_owned_live_pane(live.keys().map(String::as_str), &inst.id, |name| {
                !crate::tmux::utils::session_has_live_pane(name)
            })
        }
    }
}

/// The agent's own pane still alive. A failed scan reads as alive.
pub(crate) fn has_live_agent_pane(inst: &Instance) -> bool {
    match crate::tmux::scan_live_sessions() {
        crate::tmux::LiveScan::NoServer => false,
        crate::tmux::LiveScan::Unknown => true,
        crate::tmux::LiveScan::Sessions(live) => {
            crate::tmux::any_owned_live_agent_pane(&live, &inst.id, |name| {
                !crate::tmux::utils::session_has_live_pane(name)
            })
        }
    }
}

/// Whether the row names the wrong place for its checkout, or must give it back, so a purge
/// that drops the row first would leave the checkout behind.
pub fn needs_repair_before_purge(inst: &Instance) -> bool {
    !matches!(
        plan_trashed_reconcile(inst),
        ReconcilePlan::Nothing | ReconcilePlan::Relocate
    )
}

fn plan_trashed_reconcile(inst: &Instance) -> ReconcilePlan {
    plan_trashed_reconcile_cached(inst, &mut ProtectedBranchCache::default())
}

/// Ids of the trashed rows that a reconcile would change. Opens each main repo once.
///
/// BLOCKING: stats every row's checkout.
pub fn rows_needing_reconcile(rows: &[Instance], cancelled: impl Fn() -> bool) -> Vec<String> {
    let mut cache = ProtectedBranchCache::default();
    rows.iter()
        .take_while(|_| !cancelled())
        .filter(|row| plan_trashed_reconcile_cached(row, &mut cache) != ReconcilePlan::Nothing)
        .map(|row| row.id.clone())
        .collect()
}

fn plan_trashed_reconcile_cached(
    inst: &Instance,
    cache: &mut ProtectedBranchCache,
) -> ReconcilePlan {
    if !inst.is_trashed()
        || !is_managed_single_worktree(inst)
        || inst.failed_purge_forced().is_some()
        || inst.has_unresolved_acp_establishment()
    {
        return ReconcilePlan::Nothing;
    }

    let current = PathBuf::from(&inst.project_path);
    if let Some(original) = inst.pre_trash_project_path.as_deref().map(PathBuf::from) {
        // Rescue a protected checkout physically in holding, never one the user took out.
        if trash_holding_path(&original, &inst.id).as_ref() == Some(&current)
            && std::fs::symlink_metadata(&original)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            && is_protected_default_branch_cached(inst, cache)
            && is_verified_default_checkout_in_holding(inst, &current)
        {
            return ReconcilePlan::RestoreDefaultBranch {
                holding: current,
                original,
            };
        }
        return ReconcilePlan::Nothing;
    }

    let original = current.clone();
    let Some(holding) = trash_holding_path(&original, &inst.id) else {
        return ReconcilePlan::Nothing;
    };

    if current.exists() {
        if is_holding_path(&current, &inst.id) {
            return ReconcilePlan::Nothing;
        }
        // A recreated original must not hide a proven move.
        if holding_matches_registered_worktree(inst, &holding, &original) {
            return ReconcilePlan::PointAtHolding { holding, original };
        }
        // A default branch's checkout is never relocated, so planning the move would reserve the
        // row, take its flock, and write twice on every sweep for a relocation that always answers
        // Skipped.
        if is_protected_default_branch_cached(inst, cache) {
            return ReconcilePlan::Nothing;
        }
        // Only a checkout with the session's mark moves on its own. One that the user took out of the
        // trash goes back when they retry Trash.
        if !is_verified_checkout(inst, &current) {
            return ReconcilePlan::Nothing;
        }
        // A pane that survived a failed Trash teardown must not lose its checkout. A pending
        // transition is left to the lifecycle guard in `reconcile_trashed_transition`.
        if !inst.has_pending_trash() && has_live_owned_pane(inst) {
            return ReconcilePlan::Nothing;
        }
        return ReconcilePlan::Relocate;
    }

    // The recorded path is gone. Heal the pointer toward wherever the worktree
    // actually landed.
    if holding_matches_registered_worktree(inst, &holding, &original) {
        return ReconcilePlan::PointAtHolding { holding, original };
    }
    // Never point back at the original: a purge deletes what the row names, and a checkout there is
    // one that the user took out of the trash. Only a restore accepts it.
    ReconcilePlan::Nothing
}

/// Load-time reconciliation for a single trashed session. Returns `true` when
/// it mutated the instance (the caller must then persist).
///
/// Relocates marked checkouts, heals lost holding pointers, or rescues a protected default
/// branch still in holding. A git failure logs and leaves the row as-is.
pub fn reconcile_trashed_location(inst: &mut Instance) -> bool {
    match plan_trashed_reconcile(inst) {
        ReconcilePlan::Nothing => false,
        ReconcilePlan::RestoreDefaultBranch { holding, original } => {
            if ensure_sandbox_container_released(&inst.id, is_sandboxed(inst)) {
                return false;
            }
            // Only perform the move. Unlike explicit Restore, never repair or adopt a checkout
            // that is already back at its original path.
            match move_checkout_out_of_holding(inst, holding, original) {
                RestoreOutcome::Restored { .. } => true,
                RestoreOutcome::NoChange => false,
                RestoreOutcome::Failed { reason } => {
                    tracing::warn!(
                        target: "session.trash",
                        session = %inst.id,
                        "could not move a default branch's checkout back out of the holding area: {reason}"
                    );
                    false
                }
            }
        }
        ReconcilePlan::Relocate => match relocate_worktree_to_trash(inst) {
            RelocateOutcome::Relocated { .. } => true,
            RelocateOutcome::Failed { reason } => {
                tracing::warn!(
                    target: "session.trash",
                    session = %inst.id,
                    "trash worktree reconcile relocation failed: {reason}"
                );
                false
            }
            RelocateOutcome::Skipped => false,
        },
        ReconcilePlan::PointAtHolding { holding, original } => {
            match finish_holding_move(inst, holding, original) {
                RelocateOutcome::Relocated { .. } => true,
                RelocateOutcome::Failed { reason } => {
                    tracing::warn!(target: "session.trash", session = %inst.id, %reason,
                        "trash worktree pointer repair failed");
                    false
                }
                RelocateOutcome::Skipped => false,
            }
        }
    }
}

/// Reconcile every trashed row in one profile, batched.
///
/// Returns the rows whose durable record changed. Rows that need nothing are
/// decided from the recorded paths and the filesystem, so a profile whose
/// trash is already consistent takes no lock, spawns no git, and writes
/// nothing; the one libgit2 open the default-branch check needs is shared
/// across every row in a repo. The rows that do need work are
/// reserved in one [`crate::session::Storage::update`] per batch, do their
/// blocking filesystem work outside the storage lock, and commit in a second,
/// instead of two full read-parse-serialize-write cycles per row (#3611).
///
/// Only one lifecycle flock is ever held at a time, so this cannot deadlock
/// against a peer and cannot make one wait behind an unrelated row's git call.
///
/// BLOCKING: takes cross-process locks and shells out to git. Never call it on
/// an event loop or the async runtime.
pub fn reconcile_trashed_profile(profile: &str) -> anyhow::Result<Vec<Instance>> {
    let storage = crate::session::Storage::open_unwatched(profile)?;
    let mut cache = ProtectedBranchCache::default();
    let mut candidates: Vec<Instance> = storage
        .load()?
        .into_iter()
        .filter(|inst| plan_trashed_reconcile_cached(inst, &mut cache) != ReconcilePlan::Nothing)
        .collect();
    candidates.sort_by(|a, b| a.id.cmp(&b.id));

    let mut healed = Vec::new();
    for batch in candidates.chunks(RECONCILE_BATCH) {
        // One batch's write failure must not abandon the rest of the profile: the pass this
        // replaced logged per row and carried on, and a batch that bails leaves its reservations to
        // expire on the TTL.
        match reconcile_trashed_batch(&storage, batch) {
            Ok(batch_healed) => healed.extend(batch_healed),
            Err(error) => tracing::warn!(
                target: "session.trash",
                rows = batch.len(),
                "trash reconciliation batch skipped: {error}"
            ),
        }
    }
    Ok(healed)
}

/// Whether the durable row still matches the snapshot the plan was decided
/// from. Everything [`plan_trashed_reconcile`] reads, so a row a peer touched
/// between the scan and the reservation is dropped rather than reserved.
fn plan_inputs_unchanged(snapshot: &Instance, durable: &Instance) -> bool {
    durable.is_trashed()
        && durable.failed_purge_forced().is_none()
        && !durable.has_unresolved_acp_establishment()
        && durable.project_path == snapshot.project_path
        && durable.pre_trash_project_path == snapshot.pre_trash_project_path
        && durable.worktree_info == snapshot.worktree_info
        && durable.scratch == snapshot.scratch
}

/// How many rows one batch reserves at once.
///
/// A batch holds its reservations from the first write to the second, and
/// `git worktree move` is bounded at 30s per row, so the batch size sets how
/// long that window can get. It has to stay well inside
/// [`Instance::LIFECYCLE_RESERVATION_TTL`] (10 minutes) or a slow batch would
/// outlive its own reservations and commit nothing.
const RECONCILE_BATCH: usize = 8;

fn reconcile_trashed_batch(
    storage: &crate::session::Storage,
    batch: &[Instance],
) -> anyhow::Result<Vec<Instance>> {
    let _identity = crate::session::acquire_session_identity_lock()?;
    let now = Timestamp::now();
    let reserved = storage.update_complete(|instances, _groups| {
        let mut reserved: Vec<(u64, Instance)> = Vec::new();
        for snapshot in batch {
            let Some(stored) = instances
                .iter_mut()
                .find(|candidate| candidate.id == snapshot.id)
            else {
                continue;
            };
            // Only reconcile the same durable location that was scanned.
            if !plan_inputs_unchanged(snapshot, stored) {
                tracing::debug!(
                    target: "session.trash",
                    session = %snapshot.id,
                    "trash reconciliation skipped: the row changed after it was scanned"
                );
                continue;
            }
            if stored.lifecycle_reservation_is_owned(
                crate::session::LifecycleOperation::Trash,
                stored.lifecycle_generation,
            ) {
                continue;
            }
            match stored.try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Trash,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            ) {
                Ok(generation) => reserved.push((generation, stored.clone())),
                Err(error) => tracing::debug!(
                    target: "session.trash",
                    session = %snapshot.id,
                    "trash reconciliation deferred: {error}"
                ),
            }
        }
        Ok(reserved)
    })?;

    // Each row takes its own lifecycle flock only across its own filesystem work.
    let reconciled: Vec<(u64, bool, Instance)> = reserved
        .into_iter()
        .map(|(generation, mut durable)| {
            let changed = match storage.acquire_instance_lifecycle_lock(&durable.id) {
                Ok(_lifecycle_lock) => reconcile_unless_pane_live(&mut durable),
                Err(error) => {
                    tracing::warn!(
                        target: "session.trash",
                        session = %durable.id,
                        "trash reconciliation skipped: could not acquire lifecycle lock: {error}"
                    );
                    false
                }
            };
            (generation, changed, durable)
        })
        .collect();
    if reconciled.is_empty() {
        return Ok(Vec::new());
    }

    storage.update(|instances, _groups| {
        let mut healed = Vec::new();
        for (generation, changed, durable) in &reconciled {
            if !changed {
                if let Some(stored) = instances
                    .iter_mut()
                    .find(|candidate| candidate.id == durable.id)
                {
                    stored.release_lifecycle_reservation_if_owned(
                        crate::session::LifecycleOperation::Trash,
                        *generation,
                    );
                }
                continue;
            }
            let relocation = TrashRelocation {
                new_project_path: durable.project_path.clone(),
                pre_trash_project_path: durable.pre_trash_project_path.clone(),
            };
            match crate::session::claim::commit_trash_relocation(
                instances,
                &durable.id,
                *generation,
                &relocation,
            ) {
                crate::session::claim::RelocationCommit::Persisted => healed.push(durable.clone()),
                outcome => tracing::warn!(
                    target: "session.trash",
                    session = %durable.id,
                    "trash reconciliation not committed: {outcome:?}"
                ),
            }
        }
        Ok(healed)
    })
}

/// Reconcile a row whose Trash reservation is already held. The reservation hides the
/// pending-Trash guard from the plan, so re-probe: a pane live since the scan keeps its checkout.
fn reconcile_unless_pane_live(durable: &mut Instance) -> bool {
    if plan_trashed_reconcile(durable) == ReconcilePlan::Relocate && has_live_owned_pane(durable) {
        return false;
    }
    reconcile_trashed_location(durable)
}

/// Reconcile one trashed worktree as a serialized lifecycle transition.
///
/// Pending Trash teardown must be resumed through the lifecycle handler.
pub fn reconcile_trashed_transition(
    store: &dyn crate::session::SessionStore,
    inst: &mut Instance,
) -> anyhow::Result<bool> {
    // A stale no-op snapshot can wait for the next reconciliation pass.
    if plan_trashed_reconcile(inst) == ReconcilePlan::Nothing {
        return Ok(false);
    }
    let profile = inst.source_profile.clone();
    anyhow::ensure!(
        !profile.is_empty(),
        "session has no source profile; refusing trash reconciliation"
    );
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _lifecycle_lock = store.storage().acquire_instance_lifecycle_lock(&inst.id)?;
    let id = inst.id.clone();
    let reserved = store.update(|instances, _groups| {
        let Some(stored) = instances.iter_mut().find(|candidate| candidate.id == id) else {
            anyhow::bail!("session disappeared before trash reconciliation");
        };
        // The caller chose `inst`, so a row that changed since is not its to move.
        anyhow::ensure!(
            stored.lifecycle_generation == inst.lifecycle_generation
                && stored.group_path == inst.group_path
                && stored.is_structured() == inst.is_structured(),
            crate::session::LifecycleReservationError::Superseded
        );
        // The post-ready scan can race a purge failure. Trash acquisition clears that fence.
        if stored.failed_purge_forced().is_some() {
            return Ok(None);
        }
        if stored.lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Trash,
            stored.lifecycle_generation,
        ) {
            return Err(crate::session::LifecycleReservationError::Busy(
                crate::session::LifecycleOperation::Trash,
            )
            .into());
        }
        anyhow::ensure!(
            !stored.has_unresolved_acp_establishment(),
            crate::session::LifecycleReservationError::Superseded
        );
        let generation = stored.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Trash,
            Instance::LIFECYCLE_RESERVATION_TTL,
            Timestamp::now(),
        )?;
        Ok(Some((generation, stored.clone())))
    })?;
    let Some((generation, mut durable)) = reserved else {
        return Ok(false);
    };

    let changed = reconcile_unless_pane_live(&mut durable);
    let relocation = TrashRelocation {
        new_project_path: durable.project_path.clone(),
        pre_trash_project_path: durable.pre_trash_project_path.clone(),
    };
    store.update(|instances, _groups| {
        if changed {
            let commit = crate::session::claim::commit_trash_relocation(
                instances,
                &id,
                generation,
                &relocation,
            );
            anyhow::ensure!(
                commit == crate::session::claim::RelocationCommit::Persisted,
                "trash reconciliation reservation was superseded"
            );
        } else if let Some(stored) = instances.iter_mut().find(|candidate| candidate.id == id) {
            stored.release_lifecycle_reservation_if_owned(
                crate::session::LifecycleOperation::Trash,
                generation,
            );
        }
        Ok(())
    })?;
    durable.lifecycle_reservation = None;
    *inst = durable;
    Ok(changed)
}

/// True when a trashed session is past its retention window and should be
/// auto-purged. `retention_days == 0` means "keep forever" (manual purge
/// only), so it never expires. A non-trashed session never expires.
pub fn is_expired(instance: &Instance, retention_minutes: u32, now: Timestamp) -> bool {
    if retention_minutes == 0 {
        return false;
    }
    match instance.trashed_at {
        // An expiry past the representable range never arrives.
        Some(trashed_at) => trashed_at
            .checked_add(crate::time::Duration::minutes(i64::from(retention_minutes)))
            .is_some_and(|expiry| now >= expiry),
        None => false,
    }
}

/// Shortest wait between daemon retention sweeps, and how often the daemon
/// re-reads the windows so a shortened one applies within a minute.
pub const SWEEP_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// Wait between daemon retention sweeps: a tenth of the shortest nonzero
/// window in minutes, clamped to [`SWEEP_RECHECK`] through one hour, so a
/// purge lags its window by at most that much.
pub fn sweep_interval(retention_minutes: impl IntoIterator<Item = u32>) -> std::time::Duration {
    const MAX_SECS: u64 = 60 * 60;
    let shortest = retention_minutes.into_iter().filter(|m| *m > 0).min();
    let secs = shortest.map_or(MAX_SECS, |minutes| u64::from(minutes) * 6);
    std::time::Duration::from_secs(secs.clamp(SWEEP_RECHECK.as_secs(), MAX_SECS))
}

/// Ids of every trashed session whose retention window has elapsed, in the
/// order they appear in `instances`. Empty when retention is disabled
/// (`retention_days == 0`) or nothing has expired.
pub fn expired_trashed_ids(
    instances: &[Instance],
    retention_minutes: u32,
    now: Timestamp,
) -> Vec<String> {
    instances
        .iter()
        .filter(|i| is_expired(i, retention_minutes, now))
        .map(|i| i.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trashed_days_ago(days: i64) -> Instance {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.trashed_at = Some(Timestamp::now() - crate::time::Duration::days(days));
        inst
    }

    #[test]
    fn is_expired_cases() {
        let now = Timestamp::now();
        const DAY: u32 = 24 * 60;
        // (case, trashed minutes ago, retention minutes, expected)
        let cases = [
            ("retention 0 keeps forever", Some(9999 * 1440), 0, false),
            ("never trashed", None, 30 * DAY, false),
            ("at the retention window", Some(30 * 1440), 30 * DAY, true),
            (
                "one day inside the window",
                Some(29 * 1440),
                30 * DAY,
                false,
            ),
            ("past a sub-hour window", Some(16), 15, true),
            ("inside a sub-hour window", Some(14), 15, false),
            ("past a two-hour window", Some(121), 120, true),
        ];
        for (case, trashed_minutes, retention, expected) in cases {
            let mut inst = Instance::new("s", "/tmp/x");
            inst.trashed_at =
                trashed_minutes.map(|minutes| now - crate::time::Duration::minutes(minutes));
            assert_eq!(is_expired(&inst, retention, now), expected, "{case}");
        }
        let fresh = trashed_days_ago(1);
        let old_a = trashed_days_ago(40);
        let live = Instance::new("s", "/tmp/x");
        let old_b = trashed_days_ago(31);
        let instances = vec![fresh, old_a.clone(), live, old_b.clone()];
        assert_eq!(
            expired_trashed_ids(&instances, 30 * DAY, now),
            vec![old_a.id, old_b.id],
            "filters and preserves order"
        );
    }

    /// Build a real aoe-managed worktree on disk and return (tmp, instance).
    /// Mirrors the harness in `src/session/deletion.rs` tests.
    fn real_worktree_instance() -> (tempfile::TempDir, Instance) {
        let tmp = tempfile::TempDir::new().unwrap();
        let main_repo = tmp.path().join("main");
        let worktree_path = tmp.path().join("wt").join("feature");
        std::fs::create_dir_all(&main_repo).unwrap();
        std::fs::create_dir_all(worktree_path.parent().unwrap()).unwrap();

        let repo = git2::Repository::init(&main_repo).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let mut index = repo.index().unwrap();
            index.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let status = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "feature/relocate-me",
                worktree_path.to_str().unwrap(),
            ])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );

        let mut inst = Instance::new("WT", worktree_path.to_str().unwrap());
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feature/relocate-me".to_string(),
            main_repo_path: main_repo.to_string_lossy().to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        (tmp, inst)
    }

    /// The layout #3215 reports: a bare repo whose default branch is checked out
    /// as a linked worktree at `<project>/main`, which sibling tooling expects
    /// to stay exactly there.
    fn default_branch_worktree_instance() -> (tempfile::TempDir, Instance) {
        let tmp = tempfile::TempDir::new().unwrap();
        let bare = tmp.path().join("project").join(".bare");
        let worktree_path = tmp.path().join("project").join("main");
        std::fs::create_dir_all(&bare).unwrap();

        let repo = git2::Repository::init_bare(&bare).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let blob = repo.blob(b"hello").unwrap();
            let mut tb = repo.treebuilder(None).unwrap();
            tb.insert("file.txt", blob, 0o100644).unwrap();
            tb.write().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();

        let out = std::process::Command::new("git")
            .args(["worktree", "add", worktree_path.to_str().unwrap(), "main"])
            .current_dir(&bare)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let mut inst = Instance::new("Infra", worktree_path.to_str().unwrap());
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "main".to_string(),
            main_repo_path: bare.to_string_lossy().to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        (tmp, inst)
    }

    /// #3215: trashing must not move a default branch's checkout. Relocation is
    /// reversible, but it still breaks a layout that expects `<project>/main` to
    /// exist, and the purge now refuses to remove the checkout, so a relocated
    /// one would sit in the holding area forever.
    ///
    /// #3611: the relocation refuses that checkout, so planning it costs a
    /// reservation, a flock, and two writes on every sweep for work that can
    /// never make progress. The plan step has to refuse it too.
    #[test]
    fn a_default_branch_checkout_is_never_planned_or_relocated() {
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = default_branch_worktree_instance();
        let original = inst.project_path.clone();
        mark_and_trash(&mut inst);
        assert_eq!(plan_trashed_reconcile(&inst), ReconcilePlan::Nothing);
        assert!(!reconcile_trashed_location(&mut inst));

        let out = relocate_worktree_to_trash(&mut inst);
        assert!(
            matches!(out, RelocateOutcome::Skipped),
            "expected the relocation to be skipped, got {out:?}"
        );
        assert_eq!(inst.project_path, original);
        assert!(inst.pre_trash_project_path.is_none());
        assert!(PathBuf::from(&original).exists());
        assert!(can_stay_in_place(&inst));
    }

    #[test]
    fn reconcile_keeps_an_unmarked_legacy_default_checkout_in_holding() {
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = default_branch_worktree_instance();
        let original = PathBuf::from(&inst.project_path);
        let holding = trash_holding_path(&original, &inst.id).unwrap();
        let repo = PathBuf::from(&inst.worktree_info.as_ref().unwrap().main_repo_path);
        std::fs::create_dir_all(holding.parent().unwrap()).unwrap();
        GitWorktree::new(repo)
            .unwrap()
            .move_worktree(&original, &holding)
            .unwrap();
        inst.pre_trash_project_path = Some(std::mem::replace(
            &mut inst.project_path,
            holding.to_str().unwrap().to_owned(),
        ));
        inst.trash(); // Legacy rows predate the checkout mark.

        let before = serde_json::to_value(&inst).unwrap();
        assert!(!needs_repair_before_purge(&inst));
        assert!(!reconcile_trashed_location(&mut inst));
        let refused = restore_worktree_location(&mut inst);
        assert!(
            matches!(refused, RestoreOutcome::Failed { .. }),
            "{refused:?}"
        );
        assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        assert!(holding.join("file.txt").is_file());
        assert!(!original.exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_new_default_does_not_make_background_reconcile_adopt_a_manual_return() {
        if !git_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        let (_tmp, mut inst) = default_branch_worktree_instance();
        let original = PathBuf::from(&inst.project_path);
        let repo_path = Path::new(&inst.worktree_info.as_ref().unwrap().main_repo_path);
        let repo = git2::Repository::open_bare(repo_path).unwrap();
        crate::git::test_support::run_git(repo_path, &["branch", "other", "main"]);
        repo.set_head("refs/heads/other").unwrap();
        mark_and_trash(&mut inst);
        let RelocateOutcome::Relocated { to: holding, .. } = relocate_worktree_to_trash(&mut inst)
        else {
            panic!("expected Trash to move the checkout before the default changes");
        };
        std::fs::rename(&holding, &original).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        assert!(is_protected_default_branch(&inst));
        assert!(is_moved_back_by_hand(&inst, &original));

        assert!(!needs_repair_before_purge(&inst));
        assert!(!reconcile_trashed_location(&mut inst));
        assert_eq!(Path::new(&inst.project_path), holding);
        assert_eq!(inst.pre_trash_project_path.as_deref(), original.to_str());
        assert!(is_moved_back_by_hand(&inst, &original));
        assert!(!holding.exists());

        assert!(matches!(
            restore_worktree_location(&mut inst),
            RestoreOutcome::NoChange
        ));
        assert_eq!(Path::new(&inst.project_path), original);
    }

    #[test]
    #[serial_test::serial]
    fn failed_trash_retry_cannot_leave_a_marked_checkout_on_another_branch() {
        if !git_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = PathBuf::from(&inst.project_path);
        let holding = trash_holding_path(&original, &inst.id).unwrap();
        std::fs::create_dir_all(&holding).unwrap();
        assert!(can_stay_in_place(&inst));

        crate::git::test_support::run_git(&original, &["checkout", "-b", "switched"]);
        assert!(is_verified_checkout(&inst, &original));
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Failed { .. }
        ));
        assert!(recover_trashed_worktree_move(&mut inst).is_none());
        assert!(!trashed_worktree_paths_are_missing(&inst));
        assert!(!can_stay_in_place(&inst));
    }

    #[test]
    #[serial_test::serial]
    fn a_worktree_another_session_uses_is_never_relocated() {
        if !git_available() {
            return;
        }
        let (tmp, mut inst) = real_worktree_instance();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        let sharer = Instance::new("sharer", &inst.project_path);
        crate::session::Storage::new_unwatched("other")
            .unwrap()
            .update(|instances, _groups| {
                instances.push(sharer);
                Ok(())
            })
            .unwrap();
        let original = inst.project_path.clone();
        mark_and_trash(&mut inst);

        let out = relocate_worktree_to_trash(&mut inst);
        assert!(
            matches!(out, RelocateOutcome::Skipped),
            "expected the relocation to be skipped, got {out:?}"
        );
        assert_eq!(inst.project_path, original);
        assert!(inst.pre_trash_project_path.is_none());
        assert!(PathBuf::from(&original).exists());
        assert!(can_stay_in_place(&inst));
    }

    #[test]
    #[serial_test::serial]
    fn shared_worktree_guard_sees_symlinked_paths_and_undecodable_rows() {
        if !git_available() {
            return;
        }
        for undecodable in [false, true] {
            let (tmp, mut inst) = real_worktree_instance();
            let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
            let store = crate::session::Storage::new_unwatched("other").unwrap();
            if undecodable {
                store.update(|_, _| Ok(())).unwrap();
                let mut rows: Vec<serde_json::Value> =
                    serde_json::from_slice(&std::fs::read(store.sessions_path()).unwrap()).unwrap();
                rows.push(serde_json::json!({ "not": "a session" }));
                std::fs::write(store.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
            } else {
                let alias = tmp.path().join("alias");
                std::os::unix::fs::symlink(tmp.path().join("wt"), &alias).unwrap();
                let sharer = Instance::new("sharer", alias.join("feature").to_str().unwrap());
                store
                    .update(|instances, _groups| {
                        instances.push(sharer);
                        Ok(())
                    })
                    .unwrap();
            }
            mark_and_trash(&mut inst);

            let out = relocate_worktree_to_trash(&mut inst);
            assert!(
                matches!(out, RelocateOutcome::Skipped),
                "undecodable={undecodable}: expected the relocation to be skipped, got {out:?}"
            );
            assert!(inst.pre_trash_project_path.is_none());
        }
    }

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// A `tmux` that reports no server, first on `PATH`: relocation needs a scan that confirms
    /// no live pane, and the host's own tmux (or its absence) must not decide that.
    fn no_tmux_server() -> (tempfile::TempDir, crate::session::test_support::EnvGuard) {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let tmux = bin.path().join("tmux");
        std::fs::write(
            &tmux,
            "#!/bin/sh\necho 'no server running on /tmp/fixture' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let guard = crate::session::test_support::path_prepended(bin.path());
        (bin, guard)
    }

    #[test]
    #[serial_test::serial]
    fn relocate_then_restore_round_trip() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        let original = inst.project_path.clone();
        mark_and_trash(&mut inst);

        let out = relocate_worktree_to_trash(&mut inst);
        assert!(
            matches!(out, RelocateOutcome::Relocated { .. }),
            "expected relocation, got {out:?}"
        );
        // Worktree moved into the holding area, original dir gone.
        let holding = trash_holding_path(Path::new(&original), &inst.id).unwrap();
        assert_eq!(PathBuf::from(&inst.project_path), holding);
        assert!(holding.exists());
        assert!(!PathBuf::from(&original).exists());
        assert_eq!(
            inst.pre_trash_project_path.as_deref(),
            Some(original.as_str())
        );

        // Relocate again is a no-op (idempotent).
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Skipped
        ));

        std::fs::create_dir_all(&original).unwrap();
        let occupied = restore_worktree_location(&mut inst);
        assert!(
            matches!(occupied, RestoreOutcome::Failed { .. }),
            "restore should refuse an occupied original, got {occupied:?}"
        );
        assert!(inst.pre_trash_project_path.is_some());
        assert_ne!(inst.project_path, original);
        std::fs::remove_dir(&original).unwrap();

        // Restore moves it back and clears the marker.
        let back = restore_worktree_location(&mut inst);
        assert!(
            matches!(back, RestoreOutcome::Restored { .. }),
            "expected restore, got {back:?}"
        );
        assert_eq!(inst.project_path, original);
        assert!(inst.pre_trash_project_path.is_none());
        assert!(PathBuf::from(&original).exists());

        // A crash lost the restored path: the checkout is not a stranger in its own place.
        inst.project_path = holding.to_string_lossy().into_owned();
        inst.pre_trash_project_path = Some(original.clone());
        let back = restore_worktree_location(&mut inst);
        assert!(matches!(back, RestoreOutcome::NoChange), "{back:?}");
        assert_eq!(inst.project_path, original);
        assert!(inst.pre_trash_project_path.is_none());

        // A crash lost the new path, and the restore comes before the background reconcile.
        relocate_worktree_to_trash(&mut inst);
        inst.project_path = original.clone();
        inst.pre_trash_project_path = None;
        // Git cannot answer: the restore must not activate the missing path.
        let mut unreadable = inst.clone();
        unreadable.worktree_info.as_mut().unwrap().main_repo_path = "/nonexistent".into();
        let refused = restore_worktree_location(&mut unreadable);
        assert!(
            matches!(refused, RestoreOutcome::Failed { .. }),
            "{refused:?}"
        );
        let back = restore_worktree_location(&mut inst);
        assert!(matches!(back, RestoreOutcome::Restored { .. }), "{back:?}");
        assert_eq!(inst.project_path, original);
        assert!(PathBuf::from(&original).exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_checkout_back_at_its_path_is_told_from_other_files() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = inst.project_path.clone();
        let holding = trash_holding_path(Path::new(&original), &inst.id).unwrap();
        let aside = format!("{original}-aside");
        let info = inst.worktree_info.clone().unwrap();
        let (main_repo, branch) = (info.main_repo_path.as_str(), info.branch.as_str());
        let git = |dir: &str, args: &[&str]| {
            let mut command = std::process::Command::new("git");
            let output = command.args(args).current_dir(dir).output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        let assert_foreign = |inst: &Instance| {
            assert_eq!(plan_trashed_reconcile(inst), ReconcilePlan::Nothing);
            let refused = restore_worktree_location(&mut inst.clone());
            assert!(matches!(refused, RestoreOutcome::Failed { .. }));
        };

        // Moved back by hand, on whichever branch, with either kind of pointer.
        for relative in [false, true] {
            relocate_worktree_to_trash(&mut inst);
            if relative {
                let pointer = std::fs::read_to_string(holding.join(".git")).unwrap();
                let admin = Path::new(&pointer).file_name().unwrap().to_str().unwrap();
                let main = Path::new(main_repo).file_name().unwrap().to_str().unwrap();
                let pointer = format!("gitdir: ../../../{main}/.git/worktrees/{admin}");
                std::fs::write(holding.join(".git"), pointer).unwrap();
            }
            git(&inst.project_path, &["checkout", "--detach"]);

            git(main_repo, &["worktree", "add", "-f", "--detach", &aside]);
            git(main_repo, &["worktree", "move", &aside, &original]);
            std::fs::rename(&holding, &aside).unwrap();
            assert_foreign(&inst);
            git(main_repo, &["worktree", "remove", "--force", &original]);
            std::fs::rename(&aside, &original).unwrap();

            // Without git, the link stays broken and the row must stay in the trash.
            {
                let _path =
                    crate::session::test_support::EnvGuard::set(&[("PATH", "/nonexistent")]);
                let mut unrepaired = inst.clone();
                let refused = restore_worktree_location(&mut unrepaired);
                assert!(
                    matches!(refused, RestoreOutcome::Failed { .. }),
                    "{refused:?}"
                );
                assert_eq!(unrepaired.project_path, inst.project_path);
            }
            let back = restore_worktree_location(&mut inst);
            assert!(matches!(back, RestoreOutcome::NoChange), "{back:?}");
            assert_eq!(inst.project_path, original);
            let pointer = std::fs::read_to_string(format!("{original}/.git")).unwrap();
            assert_eq!(pointer.starts_with("gitdir: ../"), relative, "{pointer}");
            git(&original, &["checkout", branch]);
            assert!(trashed_worktree_location_is_verified(&inst));
        }

        // Another repository on the same branch, while git still records the checkout there.
        inst.pre_trash_project_path = Some(original.clone());
        inst.project_path = holding.to_string_lossy().into_owned();
        std::fs::rename(&original, &aside).unwrap();
        git(
            main_repo,
            &["clone", "--no-local", "-b", branch, main_repo, &original],
        );
        assert_foreign(&inst);
    }

    /// The checkout left the trash by hand, and another worktree of its branch took its old path.
    #[test]
    #[serial_test::serial]
    fn a_second_checkout_is_not_taken_over_while_git_records_the_first() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        for (path_saved, deleted) in [(true, false), (false, false), (true, true), (false, true)] {
            let (_tmp, mut inst) = real_worktree_instance();
            mark_and_trash(&mut inst);
            let original = inst.project_path.clone();
            relocate_worktree_to_trash(&mut inst);
            let holding = inst.project_path.clone();
            let info = inst.worktree_info.clone().unwrap();
            let git = |args: &[&str]| {
                let mut command = std::process::Command::new("git");
                let command = command.args(args).current_dir(&info.main_repo_path);
                let output = command.output().unwrap();
                assert!(output.status.success(), "{args:?}: {output:?}");
            };
            let (moved, other) = (format!("{original}-moved"), format!("{original}-other"));
            std::fs::rename(&holding, &moved).unwrap();
            git(&["worktree", "add", "-f", &original, &info.branch]);
            if !path_saved {
                inst.project_path = inst.pre_trash_project_path.take().unwrap();
                assert!(!trashed_worktree_location_is_verified(&inst));
                // What a retried Trash runs.
                let RelocateOutcome::Failed { reason } =
                    relocate_worktree_to_trash(&mut inst.clone())
                else {
                    panic!("Trash took over another checkout");
                };
                assert!(reason.contains("worktree remove"), "{reason}");
            }
            assert_eq!(plan_trashed_reconcile(&inst), ReconcilePlan::Nothing);
            let RestoreOutcome::Failed { reason } = restore_worktree_location(&mut inst.clone())
            else {
                panic!("restore took over another checkout (path_saved={path_saved})");
            };
            assert!(reason.contains("worktree remove"), "{reason}");
            assert!(Path::new(&original).join(".git").exists() && !Path::new(&holding).exists());

            // What the message says for a checkout that was deleted.
            if deleted {
                std::fs::remove_dir_all(&moved).unwrap();
                git(&["worktree", "remove", "-f", "-f", &holding]);
                let restored = restore_worktree_location(&mut inst);
                // The session's checkout is gone, so the row does not own the one that took its path.
                assert!(
                    matches!(
                        restored,
                        RestoreOutcome::Restored {
                            warning: Some(_),
                            ..
                        }
                    ),
                    "{restored:?}"
                );
                assert_eq!(inst.project_path, original);
                assert!(!inst.worktree_info.as_ref().unwrap().managed_by_aoe);
                continue;
            }

            // What the message says for a checkout that was moved.
            git(&["worktree", "move", &original, &other]);
            std::fs::rename(&moved, &original).unwrap();
            let restored = restore_worktree_location(&mut inst);
            assert!(matches!(restored, RestoreOutcome::NoChange), "{restored:?}");
            assert_eq!(inst.project_path, original);
            assert!(trashed_worktree_location_is_verified(&inst) && Path::new(&other).exists());
        }
    }

    #[test]
    #[serial_test::serial]
    fn restore_repairs_the_submodules_of_a_checkout_moved_back_by_hand() {
        use crate::git::test_support::{repo_with_nested_submodules, run_git};
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        // A crash can lose the path, and Trash can then run again before the restore.
        for (path_saved, trash_again) in [(true, false), (false, false), (false, true)] {
            let dirs = repo_with_nested_submodules("feature", Path::new("libs/outer"));
            let repo = dirs[0].path().to_path_buf();
            let parent = tempfile::TempDir::new().unwrap();
            let original = parent.path().join("checkout");
            GitWorktree::new(repo.clone())
                .unwrap()
                .allow_submodule_file_transport()
                .create_worktree("feature", &original, false, None)
                .unwrap();
            let original = original.canonicalize().unwrap();
            let mut inst = Instance::new("submodules", original.to_str().unwrap());
            inst.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature".into(),
                main_repo_path: repo.to_string_lossy().into_owned(),
                managed_by_aoe: true,
                created_at: Timestamp::now(),
                base_branch: None,
            });
            mark_and_trash(&mut inst);
            let moved = relocate_worktree_to_trash(&mut inst);
            assert!(
                matches!(moved, RelocateOutcome::Relocated { .. }),
                "{moved:?}"
            );
            let outer = Path::new(&inst.project_path).join("libs/outer");
            let gitdir = run_git(&outer, &["rev-parse", "--absolute-git-dir"]);
            let lock = Path::new(gitdir.trim()).join("config.lock");
            std::fs::rename(&inst.project_path, &original).unwrap();
            if !path_saved {
                inst.project_path = inst.pre_trash_project_path.take().unwrap();
            }
            let levels = [("libs/outer", "mid.md"), ("libs/outer/nested", "inner.md")];
            for (dir, file) in levels {
                std::fs::write(original.join(dir).join(file), "uncommitted").unwrap();
            }

            // A repair that fails half way must neither expose the checkout to a purge nor be lost.
            std::fs::write(&lock, "").unwrap();
            if trash_again {
                let refused = relocate_worktree_to_trash(&mut inst);
                assert!(
                    matches!(refused, RelocateOutcome::Failed { .. }),
                    "{refused:?}"
                );
            }
            let refused = restore_worktree_location(&mut inst);
            assert!(
                matches!(refused, RestoreOutcome::Failed { .. }),
                "{refused:?}"
            );
            assert!(left_holding_without_git(&inst).is_some());
            std::fs::remove_file(&lock).unwrap();

            // Neither does a link that cannot be read count as a submodule that is not there.
            let link = original.join("libs/outer/nested/.git");
            let linked = std::fs::read(&link).unwrap();
            for contents in [None, Some("malformed")] {
                std::fs::remove_file(&link).unwrap();
                if let Some(contents) = contents {
                    std::fs::write(&link, contents).unwrap();
                } else {
                    std::os::unix::fs::symlink(&link, &link).unwrap();
                }
                let before = serde_json::to_value(&inst).unwrap();
                let refused = restore_worktree_location(&mut inst);
                assert!(
                    matches!(refused, RestoreOutcome::Failed { .. }),
                    "{refused:?}"
                );
                assert_eq!(serde_json::to_value(&inst).unwrap(), before);
                assert!(left_holding_without_git(&inst).is_some());
            }
            std::fs::write(&link, &linked).unwrap();

            // Explicit Restore may repair the parent without replacing an unrecognized link.
            // Every case starts with Git still recording holding, not the prior restored parent.
            let manual_return = inst.clone();
            let holding = trash_holding_path(&original, &inst.id).unwrap();
            let git = GitWorktree::new(repo.clone()).unwrap();
            let foreign = format!(
                "gitdir: {}\n",
                Path::new(run_git(&repo, &["rev-parse", "--absolute-git-dir"]).trim())
                    .canonicalize()
                    .unwrap()
                    .display()
            );
            for contents in ["gitdir: ../missing-admin", "gitdir: ..", foreign.as_str()] {
                let admin = checkout_record(&inst, &original).unwrap();
                assert_eq!(recorded_path(&admin).unwrap(), Some(holding.clone()));
                std::fs::write(&link, contents).unwrap();
                let before = serde_json::to_value(&inst).unwrap();
                if trash_again {
                    let RelocateOutcome::Failed { reason } = relocate_worktree_to_trash(&mut inst)
                    else {
                        panic!("Trash accepted an unrecognized submodule link");
                    };
                    assert!(reason.contains(original.to_str().unwrap()), "{reason}");
                    assert!(reason.contains("libs/outer/nested/.git"), "{reason}");
                    assert!(!reason.contains(holding.to_str().unwrap()), "{reason}");
                    assert_eq!(serde_json::to_value(&inst).unwrap(), before);
                    assert!(left_holding_without_git(&inst).is_some());
                }
                let restored = restore_worktree_location(&mut inst);
                let RestoreOutcome::Restored {
                    warning: Some(warning),
                    ..
                } = restored
                else {
                    panic!("expected a degraded restore: {restored:?}");
                };
                assert!(warning.contains(original.to_str().unwrap()), "{warning}");
                assert!(warning.contains("libs/outer/nested/.git"), "{warning}");
                assert!(warning.contains("left unchanged"), "{warning}");
                assert!(warning.contains("inspect and repair"), "{warning}");
                assert_eq!(std::fs::read(&link).unwrap(), contents.as_bytes());
                assert_eq!(Path::new(&inst.project_path), original);
                assert!(inst.worktree_info.as_ref().unwrap().managed_by_aoe);
                assert!(trashed_worktree_location_is_verified(&inst));
                let admin = checkout_record(&inst, &original).unwrap();
                assert_eq!(recorded_path(&admin).unwrap(), Some(original.clone()));
                // The outer module is still repaired even though its nested module was skipped.
                let outer = original.join("libs/outer");
                let top = run_git(&outer, &["rev-parse", "--show-toplevel"]);
                assert_eq!(Path::new(top.trim()), outer.canonicalize().unwrap());
                for (dir, file) in levels {
                    assert_eq!(
                        std::fs::read(original.join(dir).join(file)).unwrap(),
                        b"uncommitted"
                    );
                }

                std::fs::write(&link, &linked).unwrap();
                assert!(return_to_holding(&git, &admin, &original, &holding)
                    .unwrap()
                    .is_none());
                std::fs::rename(&holding, &original).unwrap();
                inst = manual_return.clone();
            }

            if trash_again {
                // Next to a holding path it can be a copy, so git's record must stay.
                let holding = trash_holding_path(&original, &inst.id).unwrap();
                std::fs::create_dir(&holding).unwrap();
                let refused = relocate_worktree_to_trash(&mut inst);
                assert!(
                    matches!(refused, RelocateOutcome::Failed { .. }),
                    "{refused:?}"
                );
                assert!(is_moved_back_by_hand(&inst, &original));
                std::fs::remove_dir(&holding).unwrap();

                let moved = relocate_worktree_to_trash(&mut inst);
                assert!(
                    matches!(moved, RelocateOutcome::Relocated { .. }),
                    "{moved:?}"
                );
            }
            let back = restore_worktree_location(&mut inst);
            assert!(!matches!(back, RestoreOutcome::Failed { .. }), "{back:?}");
            assert_eq!(Path::new(&inst.project_path), original);
            // A sandbox can only follow a relative link.
            let pointer = std::fs::read_to_string(original.join(".git")).unwrap();
            assert!(pointer.starts_with("gitdir: ../"), "{pointer}");
            run_git(&original, &["submodule", "status", "--recursive"]);
            for (dir, file) in levels {
                let dir = original.join(dir);
                let top = run_git(&dir, &["rev-parse", "--show-toplevel"]);
                assert_eq!(Path::new(top.trim()), dir.canonicalize().unwrap());
                assert!(run_git(&dir, &["status", "--short"]).contains(file));
                assert_eq!(std::fs::read(dir.join(file)).unwrap(), b"uncommitted");
            }
        }
    }

    /// #3611: an orphaned managed worktree makes `git worktree move` fail with
    /// "not a working tree" no matter how often it runs, and the old pass
    /// retried it on every launch and every poller tick forever. Both ways a
    /// checkout gets stranded are terminal: the reported one, where the repo's
    /// admin dir was pruned and the `.git` file is left dangling, and the one
    /// where the `.git` entry is gone outright.
    #[test]
    #[serial_test::serial]
    fn reconcile_never_retries_a_checkout_the_repo_no_longer_registers() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        for prune_admin_dir in [true, false] {
            let (_tmp, mut inst) = real_worktree_instance();
            let original = PathBuf::from(&inst.project_path);
            mark_and_trash(&mut inst);
            if prune_admin_dir {
                // The shape #3611 reports: the `.git` file survives and still
                // names an admin dir that is no longer there.
                let link = std::fs::read_to_string(original.join(".git")).unwrap();
                let admin = link.split_once("gitdir:").unwrap().1.trim().to_string();
                std::fs::remove_dir_all(&admin).unwrap();
                assert!(original.join(".git").exists(), "the dangling link stays");
            } else {
                std::fs::remove_file(original.join(".git")).unwrap();
            }

            assert!(
                !reconcile_trashed_location(&mut inst),
                "a stranded checkout must not be retried (prune_admin_dir={prune_admin_dir})"
            );
            // Left exactly as found, so restore and purge still see the
            // worktree where it actually is.
            assert_eq!(PathBuf::from(&inst.project_path), original);
            assert!(inst.pre_trash_project_path.is_none());
            assert!(original.exists());
        }
    }

    /// A tmux scan that fails for any reason but "no server" must not read as
    /// "no live pane": the checkout stays put until a scan can answer.
    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn a_failed_tmux_scan_keeps_the_checkout_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let bin = tempfile::tempdir().unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);
        let tmux = bin.path().join("tmux");
        for (stderr, expected) in [
            (
                "error connecting to /tmp/fixture (Permission denied)",
                ReconcilePlan::Nothing,
            ),
            ("no server running on /tmp/fixture", ReconcilePlan::Relocate),
        ] {
            std::fs::write(&tmux, format!("#!/bin/sh\necho '{stderr}' >&2\nexit 1\n")).unwrap();
            std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(plan_trashed_reconcile(&inst), expected, "{stderr}");
        }
    }

    /// Trash stops tools and indexed terminals too: one of them left alive
    /// after the agent pane is gone still holds the checkout.
    #[test]
    #[serial_test::serial]
    fn a_surviving_tool_or_indexed_terminal_keeps_the_checkout_in_place() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            crate::test_require::skip_or_fail("git not available");
            return;
        }
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let suffix = format!("_{}", crate::util::truncate_id(&inst.id, 8));
        assert_eq!(plan_trashed_reconcile(&inst), ReconcilePlan::Relocate);
        for name in [
            format!("{}lazygit{suffix}", crate::tmux::TOOL_PREFIX),
            format!("{}title{suffix}_t2", crate::tmux::TERMINAL_PREFIX),
        ] {
            let pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
            assert!(crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", pane.name(), "sleep", "600"])
                .output()
                .unwrap()
                .status
                .success());
            assert_eq!(
                plan_trashed_reconcile(&inst),
                ReconcilePlan::Nothing,
                "{}",
                pane.name()
            );
        }
    }

    /// A pane that goes live after the scan but before the batch reserves the row must keep its
    /// checkout: the reservation hides the pending-Trash guard from the plan.
    #[test]
    #[serial_test::serial]
    fn a_pane_live_after_the_scan_keeps_the_batch_checkout_in_place() {
        let _guard = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            crate::test_require::skip_or_fail("git not available");
            return;
        }
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let snapshot = inst.clone();
        let original = inst.project_path.clone();
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(plan_trashed_reconcile(&snapshot), ReconcilePlan::Relocate);

        let suffix = format!("_{}", crate::util::truncate_id(&inst.id, 8));
        let pane = crate::tmux::test_helpers::TmuxTestSession::from_name(format!(
            "{}lazygit{suffix}",
            crate::tmux::TOOL_PREFIX
        ));
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", pane.name(), "sleep", "600"])
            .output()
            .unwrap()
            .status
            .success());

        assert!(
            reconcile_trashed_batch(&storage, std::slice::from_ref(&snapshot))
                .unwrap()
                .is_empty()
        );
        let stored = storage.load().unwrap().into_iter().next().unwrap();
        assert_eq!(stored.project_path, original);
        assert!(stored.lifecycle_reservation.is_none());
    }

    /// #3611 review: the plan is decided from an unlocked snapshot, so a peer
    /// can restore the row before the batch reserves it. Reserving anyway would
    /// pin a Trash reservation on a live session for the rest of the batch and
    /// make its launch, restore, and purge report Busy.
    #[test]
    #[serial_test::serial]
    fn a_row_restored_after_the_scan_is_not_reserved() {
        if !git_available() {
            return;
        }
        let _guard = crate::session::test_support::isolate_app_dir();
        let _tmux = no_tmux_server();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let id = inst.id.clone();
        let snapshot = inst.clone();
        storage
            .update(|instances, _groups| {
                instances.push(inst);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            plan_trashed_reconcile(&snapshot),
            ReconcilePlan::Relocate,
            "the scan must see work to do, or the test proves nothing"
        );

        // The peer restore lands between the scan and the batch.
        storage
            .update(|instances, _groups| {
                instances[0].untrash();
                Ok(())
            })
            .unwrap();

        assert!(
            reconcile_trashed_batch(&storage, std::slice::from_ref(&snapshot))
                .unwrap()
                .is_empty()
        );
        let stored = storage.load().unwrap().into_iter().next().unwrap();
        assert_eq!(stored.id, id);
        assert!(
            stored.lifecycle_reservation.is_none(),
            "a restored row must not be left carrying a Trash reservation"
        );
        assert_eq!(
            stored.lifecycle_generation, 0,
            "the restored row must not be reserved at all"
        );
        // And its worktree was left where the restore put it.
        assert!(stored.pre_trash_project_path.is_none());
    }

    /// #3611: the sweep decides from the filesystem alone, so a profile whose
    /// trash is already consistent takes no reservation. A bumped
    /// `lifecycle_generation` is the durable trace of the reserve/release pair
    /// the old per-row pass ran on every launch.
    ///
    /// #3611: every row that does need work is reserved, moved, and committed
    /// in one pass rather than two `Storage::update` cycles each.
    #[test]
    #[serial_test::serial]
    fn profile_sweep_heals_every_row_that_needs_it_and_nothing_else() {
        if !git_available() {
            return;
        }
        let _guard = crate::session::test_support::isolate_app_dir();
        let _tmux = no_tmux_server();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut plain = Instance::new("plain", "/tmp/plain");
        mark_and_trash(&mut plain);
        storage
            .update(|instances, _groups| {
                instances.push(plain.clone());
                Ok(())
            })
            .unwrap();
        let mut keeps = Vec::new();
        let mut originals = Vec::new();
        for _ in 0..2 {
            let (tmp, mut inst) = real_worktree_instance();
            mark_and_trash(&mut inst);
            originals.push((inst.id.clone(), inst.project_path.clone()));
            keeps.push(tmp);
            storage
                .update(|instances, _groups| {
                    instances.push(inst.clone());
                    Ok(())
                })
                .unwrap();
        }

        let healed = reconcile_trashed_profile("default").unwrap();
        assert_eq!(healed.len(), 2);
        let stored = storage.load().unwrap();
        for (id, original) in &originals {
            let row = stored.iter().find(|row| &row.id == id).unwrap();
            let holding = trash_holding_path(Path::new(original), id).unwrap();
            assert_eq!(PathBuf::from(&row.project_path), holding);
            assert_eq!(
                row.pre_trash_project_path.as_deref(),
                Some(original.as_str())
            );
            assert!(row.lifecycle_reservation.is_none());
        }
        let generations = |rows: &[Instance]| -> Vec<(String, u64)> {
            rows.iter()
                .map(|row| (row.id.clone(), row.lifecycle_generation))
                .collect()
        };
        let plain_row = stored.iter().find(|row| row.id == plain.id).unwrap();
        assert_eq!(
            (
                plain_row.lifecycle_generation,
                plain_row.lifecycle_reservation.is_none()
            ),
            (0, true),
            "a row needing nothing must not be reserved"
        );

        assert!(
            reconcile_trashed_profile("default").unwrap().is_empty(),
            "the sweep is idempotent"
        );

        assert_eq!(
            generations(&storage.load().unwrap()),
            generations(&stored),
            "a consistent profile is left untouched"
        );
    }

    #[test]
    #[serial_test::serial]
    fn reconciliation_and_retry_reject_unrelated_holding_checkouts() {
        let _app = crate::session::test_support::isolate_app_dir();
        for collision in [
            "directory",
            "foreign_repo",
            "wrong_branch",
            "same_branch",
            "same_branch_at_original",
            "same_branch_moved_back",
            "same_branch_before_move",
        ] {
            let (tmp, mut inst) = real_worktree_instance();
            let original = PathBuf::from(&inst.project_path);
            let holding = trash_holding_path(&original, &inst.id).unwrap();
            let info = inst.worktree_info.as_ref().unwrap();
            let git = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
            let spare = tmp.path().join("spare");
            if collision.starts_with("same_branch") {
                let output = std::process::Command::new("git")
                    .args(["worktree", "add", "-f"])
                    .args([spare.to_str().unwrap(), &info.branch])
                    .current_dir(&info.main_repo_path)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
            }
            mark_and_trash(&mut inst);
            let mut saved = inst.clone();
            let moved = relocate_worktree_to_trash(&mut saved);
            assert!(
                matches!(moved, RelocateOutcome::Relocated { .. }),
                "{moved:?}"
            );
            git.move_worktree(&holding, &tmp.path().join("actual-checkout"))
                .unwrap();
            let taken = match collision {
                "same_branch_at_original"
                | "same_branch_moved_back"
                | "same_branch_before_move" => &original,
                _ => &holding,
            };
            match collision {
                "same_branch" | "same_branch_at_original" => {
                    git.move_worktree(&spare, taken).unwrap();
                }
                // Registered at the empty holding path, then moved back without git.
                "same_branch_moved_back" => {
                    git.move_worktree(&spare, &holding).unwrap();
                    std::fs::rename(&holding, &original).unwrap();
                }
                // Git still has the marked checkout at the original path, as before the move.
                "same_branch_before_move" => {
                    let actual = tmp.path().join("actual-checkout");
                    git.move_worktree(&actual, &original).unwrap();
                    std::fs::rename(&original, &actual).unwrap();
                    std::fs::rename(&spare, &original).unwrap();
                }
                "wrong_branch" => {
                    git.create_worktree("unrelated", &holding, true, None)
                        .unwrap();
                }
                "foreign_repo" => {
                    git2::Repository::init(&holding).unwrap();
                }
                _ => std::fs::create_dir(&holding).unwrap(),
            }
            std::fs::write(taken.join("sentinel"), b"unrelated files").unwrap();
            let before = serde_json::to_value(&inst).unwrap();
            assert!(!reconcile_trashed_location(&mut inst), "{collision}");
            assert!(
                recover_trashed_worktree_move(&mut inst).is_none(),
                "{collision}"
            );
            assert_eq!(serde_json::to_value(&inst).unwrap(), before, "{collision}");
            let retried = relocate_worktree_to_trash(&mut inst);
            assert!(
                matches!(retried, RelocateOutcome::Failed { .. }),
                "{collision}: {retried:?}"
            );
            // The same with the holding path saved.
            for row in [&mut inst, &mut saved] {
                let refused = restore_worktree_location(row);
                assert!(
                    matches!(refused, RestoreOutcome::Failed { .. }),
                    "{collision}: {refused:?}"
                );
            }
            assert_eq!(original.exists(), taken == &original, "{collision}");
            assert_eq!(
                std::fs::read(taken.join("sentinel")).unwrap(),
                b"unrelated files"
            );
            // What the message says brings the session's checkout back.
            if collision == "same_branch_moved_back" {
                let RelocateOutcome::Failed { reason } = relocate_worktree_to_trash(&mut inst)
                else {
                    panic!("Trash took over the replacement");
                };
                assert!(reason.contains("worktree repair"), "{reason}");
                let aside = tmp.path().join("aside");
                std::fs::rename(&original, &aside).unwrap();
                git.repair_moved_worktree(&aside).unwrap();
                std::fs::rename(tmp.path().join("actual-checkout"), &original).unwrap();
                git.repair_moved_worktree(&original).unwrap();
                let retried = relocate_worktree_to_trash(&mut inst);
                assert!(
                    matches!(retried, RelocateOutcome::Relocated { .. }),
                    "{retried:?}"
                );
                assert!(aside.join("sentinel").exists());
            }
        }
    }

    /// Trash saved its intent, then stopped before the checkout moved. Another checkout of the
    /// branch at the path is not the session's, also once git has no record of the first one.
    #[test]
    #[serial_test::serial]
    fn a_replacement_is_not_adopted_after_trash_stopped_before_the_move() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        if !git_available() {
            return;
        }
        let (tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = PathBuf::from(&inst.project_path);
        let info = inst.worktree_info.clone().unwrap();
        let git = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
        let moved = tmp.path().join("moved");
        git.move_worktree(&original, &moved).unwrap();
        let output = std::process::Command::new("git")
            .args(["worktree", "add", "-f"])
            .args([original.to_str().unwrap(), &info.branch])
            .current_dir(&info.main_repo_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        std::fs::write(original.join("sentinel"), b"replacement").unwrap();

        // With the first record, and after it was removed.
        for pruned in [false, true] {
            if pruned {
                git.remove_worktree(&moved, true).unwrap();
            }
            assert_eq!(plan_trashed_reconcile(&inst), ReconcilePlan::Nothing);
            let retried = relocate_worktree_to_trash(&mut inst.clone());
            assert!(
                matches!(retried, RelocateOutcome::Failed { .. }),
                "{pruned}: {retried:?}"
            );
            assert!(!can_stay_in_place(&inst), "{pruned}");
        }
        // A retry must not mark it either.
        mark_and_trash(&mut inst);
        assert!(!is_verified_checkout(&inst, &original));
        let result = purge(&inst);
        assert!(result.success, "{:?}", result.errors);
        assert!(original.join("sentinel").exists());
        assert!(git.branch_exists(&info.branch).unwrap());
    }

    /// The saved holding path and git's record are both gone, as after `mv` and a prune. The branch
    /// is merged, so only the missing proof keeps it.
    #[test]
    #[serial_test::serial]
    fn purge_keeps_the_branch_of_a_moved_checkout_that_git_pruned() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        if !git_available() {
            return;
        }
        let (tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Relocated { .. }
        ));
        let info = inst.worktree_info.clone().unwrap();
        let git = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
        let moved = tmp.path().join("moved");
        std::fs::rename(&inst.project_path, &moved).unwrap();
        std::fs::write(moved.join("sentinel"), b"uncommitted").unwrap();
        git.unlock_worktree(Path::new(&inst.project_path));
        git.prune_worktrees().unwrap();

        // Also a retry, which finds nothing again.
        for _ in 0..2 {
            let result = purge(&inst);
            assert!(result.success, "{:?}", result.errors);
            assert!(git.branch_exists(&info.branch).unwrap(), "{result:?}");
            assert!(moved.join("sentinel").exists());
        }
    }

    fn purge(inst: &Instance) -> crate::session::deletion::DeletionResult {
        crate::session::deletion::perform_deletion(&crate::session::deletion::DeletionRequest {
            session_id: inst.id.clone(),
            instance: inst.clone(),
            delete_worktree: true,
            delete_branch: true,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        })
    }

    #[test]
    #[serial_test::serial]
    fn restore_refuses_unmarked_saved_holding_checkouts_without_changing_them() {
        let _app = crate::session::test_support::isolate_app_dir();
        for replacement in [false, true] {
            let (tmp, mut inst) = real_worktree_instance();
            let original = PathBuf::from(&inst.project_path);
            let holding = trash_holding_path(&original, &inst.id).unwrap();
            let info = inst.worktree_info.clone().unwrap();
            let git = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
            if replacement {
                mark_and_trash(&mut inst);
                assert!(matches!(
                    relocate_worktree_to_trash(&mut inst),
                    RelocateOutcome::Relocated { .. }
                ));
                let rescued = tmp.path().join("rescued");
                std::fs::write(holding.join("original-work"), b"original work").unwrap();
                std::fs::rename(&holding, &rescued).unwrap();
                git.unlock_worktree(&holding);
                git.prune_worktrees().unwrap();
                assert!(matches!(marked_record(&inst), Ok(None)));
                git.create_worktree(&info.branch, &holding, false, None)
                    .unwrap();
            } else {
                inst.trash();
                std::fs::create_dir_all(holding.parent().unwrap()).unwrap();
                git.move_worktree(&original, &holding).unwrap();
                inst.pre_trash_project_path = Some(inst.project_path.clone());
                inst.project_path = holding.to_string_lossy().into_owned();
            }
            std::fs::write(holding.join("mine"), b"uncommitted work").unwrap();
            let before = serde_json::to_value(&inst).unwrap();
            let gitfile = std::fs::read(holding.join(".git")).unwrap();
            let outcome = restore_worktree_location(&mut inst);
            let RestoreOutcome::Failed { reason } = outcome else {
                panic!("{replacement}: {outcome:?}");
            };
            assert!(reason.contains("git -C"), "{reason}");
            assert_eq!(serde_json::to_value(&inst).unwrap(), before);
            assert_eq!(
                std::fs::read(holding.join("mine")).unwrap(),
                b"uncommitted work"
            );
            assert_eq!(std::fs::read(holding.join(".git")).unwrap(), gitfile);
            assert!(git.branch_exists(&info.branch).unwrap());
            assert!(!original.exists());
            if replacement {
                assert_eq!(
                    std::fs::read(tmp.path().join("rescued/original-work")).unwrap(),
                    b"original work"
                );
            }
        }
    }

    /// The user removed the session's checkout and made their own worktree of the branch at the path.
    /// Restore may put the session on it, but a later delete keeps it and its branch.
    #[test]
    #[serial_test::serial]
    fn a_delete_after_restore_keeps_a_worktree_the_user_made() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        if !git_available() {
            return;
        }
        // Trash moved the checkout, or left it in place.
        for moved in [true, false] {
            let (_tmp, mut inst) = real_worktree_instance();
            let original = inst.project_path.clone();
            let info = inst.worktree_info.clone().unwrap();
            mark_and_trash(&mut inst);
            if moved {
                relocate_worktree_to_trash(&mut inst);
            }
            let git = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&info.main_repo_path)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{args:?}: {output:?}");
            };
            git(&["worktree", "remove", "-f", "-f", &inst.project_path]);
            git(&["worktree", "add", &original, &info.branch]);
            std::fs::write(Path::new(&original).join("mine"), b"the user's").unwrap();

            let restored = restore_worktree_location(&mut inst);
            assert!(
                !matches!(restored, RestoreOutcome::Failed { .. }),
                "{restored:?}"
            );
            inst.untrash();
            let result = purge(&inst);
            assert!(result.success, "{moved}: {:?}", result.errors);
            assert!(
                Path::new(&original).join("mine").exists(),
                "{moved}: {result:?}"
            );
            let repo = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
            assert!(
                repo.branch_exists(&info.branch).unwrap(),
                "{moved}: {result:?}"
            );
        }
    }

    /// Restore goes by the session's mark, also on a default branch and after `git worktree move`:
    /// a row left on an empty path would be given whatever checkout of its branch is found next.
    #[test]
    #[serial_test::serial]
    fn restore_goes_by_the_mark_not_the_path_or_the_branch() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let git = |inst: &Instance, args: &[&str]| {
            let repo = &inst.worktree_info.as_ref().unwrap().main_repo_path;
            let command = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .output();
            let output = command.unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };

        let (_tmp, mut inst) = default_branch_worktree_instance();
        mark_and_trash(&mut inst);
        let path = inst.project_path.clone();
        git(&inst, &["worktree", "remove", "-f", "-f", &path]);
        git(&inst, &["worktree", "add", &path, "main"]);
        restore_worktree_location(&mut inst);
        assert!(!inst.worktree_info.as_ref().unwrap().managed_by_aoe);

        let (tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = inst.project_path.clone();
        let branch = inst.worktree_info.as_ref().unwrap().branch.clone();
        let moved = tmp.path().join("moved");
        git(
            &inst,
            &["worktree", "move", &original, moved.to_str().unwrap()],
        );
        // Elsewhere, so the branch alone would name this one.
        let other = tmp.path().join("other");
        git(
            &inst,
            &["worktree", "add", "-f", other.to_str().unwrap(), &branch],
        );
        // A reciprocal record proves checkout identity, not exclusive use.
        let store = crate::session::Storage::new_unwatched("peer").unwrap();
        store
            .update(|rows, _| {
                rows.push(Instance::new("peer", moved.to_str().unwrap()));
                Ok(())
            })
            .unwrap();
        let refused = restore_worktree_location(&mut inst);
        assert!(
            matches!(refused, RestoreOutcome::Failed { .. }),
            "{refused:?}"
        );
        assert_eq!(inst.project_path, original);
        store
            .update(|rows, _| {
                rows.clear();
                Ok(())
            })
            .unwrap();
        restore_worktree_location(&mut inst);
        assert!(inst.worktree_info.as_ref().unwrap().managed_by_aoe);
        assert_eq!(
            Path::new(&inst.project_path).canonicalize().unwrap(),
            moved.canonicalize().unwrap()
        );

        // The aside of an interrupted purge is not somewhere to work.
        let (tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = inst.project_path.clone();
        let aside = tmp
            .path()
            .join("wt")
            .join(format!(".aoe-purge-{}", inst.id));
        git(
            &inst,
            &["worktree", "move", &original, aside.to_str().unwrap()],
        );
        drop(GitWorktree::mark_purging(&aside).unwrap());
        restore_worktree_location(&mut inst);
        assert_eq!(inst.project_path, original);
        assert!(inst.worktree_info.as_ref().unwrap().managed_by_aoe);
    }

    /// An unfinished delete leaves the checkout hidden, where `aoe worktree cleanup` would remove it,
    /// also after the user moved it on.
    #[test]
    #[serial_test::serial]
    fn restore_takes_back_the_checkout_of_an_unfinished_delete() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        for rescued in [false, true] {
            let (tmp, mut inst) = real_worktree_instance();
            mark_and_trash(&mut inst);
            let original = PathBuf::from(&inst.project_path);
            let aside = original.with_file_name(format!(".aoe-purge-{}", inst.id));
            let main_repo = PathBuf::from(&inst.worktree_info.as_ref().unwrap().main_repo_path);
            let git = GitWorktree::new(main_repo).unwrap();
            git.move_worktree(&original, &aside).unwrap();
            drop(GitWorktree::mark_purging(&aside).unwrap());
            let mut expected = original.clone();
            if rescued {
                expected = tmp.path().join("rescued");
                git.move_worktree(&aside, &expected).unwrap();
            }

            restore_worktree_location(&mut inst);
            assert_eq!(
                Path::new(&inst.project_path).canonicalize().ok(),
                expected.canonicalize().ok(),
                "{rescued}"
            );
            assert!(inst.worktree_info.as_ref().unwrap().managed_by_aoe);
            assert!(!GitWorktree::is_purging(&expected), "{rescued}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn restore_recovers_a_saved_holding_checkout_from_an_unfinished_delete() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        // (the delete had set the checkout aside, the delete is still running)
        for (set_aside, running) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_tmp, mut inst) = real_worktree_instance();
            let original = PathBuf::from(&inst.project_path);
            mark_and_trash(&mut inst);
            relocate_worktree_to_trash(&mut inst);
            let holding = PathBuf::from(&inst.project_path);
            assert_ne!(holding, original);
            std::fs::write(holding.join("mine"), "keep me").unwrap();
            let mut at = holding.clone();
            if set_aside {
                at = holding.with_file_name(format!(".aoe-purge-{}", inst.id));
                let main_repo = &inst.worktree_info.as_ref().unwrap().main_repo_path;
                GitWorktree::new(PathBuf::from(main_repo))
                    .unwrap()
                    .move_worktree(&holding, &at)
                    .unwrap();
            }
            let claim = GitWorktree::mark_purging(&at).unwrap();
            let case = format!("set aside {set_aside}, running {running}");

            if running {
                let before = serde_json::to_value(&inst).unwrap();
                let refused = restore_worktree_location(&mut inst);
                assert!(
                    matches!(refused, RestoreOutcome::Failed { .. }),
                    "{case}: {refused:?}"
                );
                assert_eq!(serde_json::to_value(&inst).unwrap(), before, "{case}");
                assert!(at.join("mine").exists() && GitWorktree::is_purging(&at));
                drop(claim);
            } else {
                drop(claim);
                GitWorktree::await_purge_released(&at);
                let restored = restore_worktree_location(&mut inst);
                assert!(
                    matches!(restored, RestoreOutcome::Restored { warning: None, .. }),
                    "{case}: {restored:?}"
                );
                assert_eq!(Path::new(&inst.project_path), original, "{case}");
                assert!(original.join("mine").exists(), "{case}");
                assert!(!GitWorktree::is_purging(&original), "{case}: still hidden");
                assert!(inst.worktree_info.as_ref().unwrap().managed_by_aoe);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_incomplete_holding_move_must_finish_submodule_repair_before_recovery() {
        use crate::git::test_support::{repo_with_nested_submodules, run_git};
        let _app = crate::session::test_support::isolate_app_dir();
        let dirs = repo_with_nested_submodules("feature", Path::new("libs/outer"));
        let repo = dirs[0].path().to_path_buf();
        let parent = tempfile::TempDir::new().unwrap();
        let original = parent.path().join("checkout");
        GitWorktree::new(repo.clone())
            .unwrap()
            .allow_submodule_file_transport()
            .create_worktree("feature", &original, false, None)
            .unwrap();
        let original = original.canonicalize().unwrap();
        let mut inst = Instance::new("submodules", original.to_str().unwrap());
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: repo.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        mark_and_trash(&mut inst);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Relocated { .. }
        ));
        let holding = PathBuf::from(&inst.project_path).canonicalize().unwrap();
        let admin = checkout_record(&inst, &holding).unwrap();
        let gitdir = run_git(
            &holding.join("libs/outer"),
            &["rev-parse", "--absolute-git-dir"],
        );
        std::fs::rename(&holding, &original).unwrap();
        assert!(
            GitWorktree::repair_moved_submodules(&admin, &holding, &original)
                .unwrap()
                .is_none()
        );
        std::fs::write(original.join("libs/outer/mid.md"), b"uncommitted").unwrap();
        // State after returning to holding failed repair and could not roll back because the
        // original was recreated. Git's reciprocal top-level links alone still look complete.
        std::fs::rename(&original, &holding).unwrap();
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("mine"), b"keep me").unwrap();
        inst.project_path = inst.pre_trash_project_path.take().unwrap();
        let lock = Path::new(gitdir.trim()).join("config.lock");
        std::fs::write(&lock, "").unwrap();
        let before = serde_json::to_value(&inst).unwrap();
        assert!(matches!(
            recover_trashed_worktree_move(&mut inst),
            Some(RelocateOutcome::Failed { .. })
        ));
        assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        assert!(!reconcile_trashed_location(&mut inst));
        assert!(matches!(
            restore_worktree_location(&mut inst),
            RestoreOutcome::Failed { .. }
        ));
        assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        std::fs::remove_file(lock).unwrap();
        let link = holding.join("libs/outer/nested/.git");
        let linked = std::fs::read(&link).unwrap();
        std::fs::write(&link, "gitdir: ../missing-admin").unwrap();
        assert!(matches!(
            recover_trashed_worktree_move(&mut inst),
            Some(RelocateOutcome::Failed { .. })
        ));
        assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        assert!(!reconcile_trashed_location(&mut inst));
        assert_eq!(std::fs::read(&link).unwrap(), b"gitdir: ../missing-admin");
        std::fs::write(&link, linked).unwrap();
        assert!(matches!(
            recover_trashed_worktree_move(&mut inst),
            Some(RelocateOutcome::Relocated { .. })
        ));
        assert_eq!(Path::new(&inst.project_path), holding);
        let top = run_git(
            &holding.join("libs/outer"),
            &["rev-parse", "--show-toplevel"],
        );
        assert_eq!(Path::new(top.trim()), holding.join("libs/outer"));
        assert_eq!(
            std::fs::read(holding.join("libs/outer/mid.md")).unwrap(),
            b"uncommitted"
        );
        assert_eq!(std::fs::read(original.join("mine")).unwrap(), b"keep me");
    }

    #[test]
    #[serial_test::serial]
    fn restore_never_repairs_or_disowns_an_unverified_purge_checkout() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        // In-place (also with a redundant original), saved holding, and an unsaved holding move.
        for case in 0..4 {
            let (_tmp, mut inst) = real_worktree_instance();
            mark_and_trash(&mut inst);
            let original = PathBuf::from(&inst.project_path);
            if case >= 2 {
                assert!(matches!(
                    relocate_worktree_to_trash(&mut inst),
                    RelocateOutcome::Relocated { .. }
                ));
            }
            let admin = checkout_record(&inst, Path::new(&inst.project_path)).unwrap();
            std::fs::remove_file(admin.join(TRASH_MARKER)).unwrap();
            drop(GitWorktree::mark_purging(Path::new(&inst.project_path)).unwrap());
            if case >= 2 {
                std::fs::rename(&inst.project_path, &original).unwrap();
                if case == 3 {
                    inst.project_path = inst.pre_trash_project_path.take().unwrap();
                }
            } else if case == 1 {
                inst.pre_trash_project_path = Some(inst.project_path.clone());
            }
            let before = serde_json::to_value(&inst).unwrap();
            let backlink = std::fs::read(admin.join("gitdir")).unwrap();
            let refused = restore_worktree_location(&mut inst);
            assert!(
                matches!(refused, RestoreOutcome::Failed { .. }),
                "{case}: {refused:?}"
            );
            assert_eq!(serde_json::to_value(&inst).unwrap(), before, "{case}");
            assert_eq!(
                std::fs::read(admin.join("gitdir")).unwrap(),
                backlink,
                "{case}"
            );
            assert!(admin.join(crate::git::PURGE_MARKER).exists());
            // No purge mark: original-path unmanaged reopen remains a supported recovery.
            std::fs::remove_file(admin.join(crate::git::PURGE_MARKER)).unwrap();
            let restored = restore_worktree_location(&mut inst);
            assert!(
                !matches!(restored, RestoreOutcome::Failed { .. }),
                "{case}: {restored:?}"
            );
            assert_eq!(Path::new(&inst.project_path), original);
            assert!(!inst.worktree_info.as_ref().unwrap().managed_by_aoe);
        }
    }

    #[test]
    #[serial_test::serial]
    fn restore_does_not_follow_a_marked_checkout_on_a_changed_branch() {
        use crate::git::test_support::run_git;
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        for default in [false, true] {
            let (tmp, mut inst) = real_worktree_instance();
            mark_and_trash(&mut inst);
            let original = PathBuf::from(&inst.project_path);
            let moved = tmp.path().join("moved");
            let info = inst.worktree_info.as_ref().unwrap().clone();
            let repo = git2::Repository::open(&info.main_repo_path).unwrap();
            let default_branch = repo.head().unwrap().shorthand().unwrap().to_string();
            GitWorktree::new(PathBuf::from(&info.main_repo_path))
                .unwrap()
                .move_worktree(&original, &moved)
                .unwrap();
            if default {
                run_git(
                    &moved,
                    &["checkout", "--ignore-other-worktrees", &default_branch],
                );
            } else {
                run_git(&moved, &["checkout", "-b", "switched"]);
            }
            let before = serde_json::to_value(&inst).unwrap();
            let refused = restore_worktree_location(&mut inst);
            assert!(
                matches!(refused, RestoreOutcome::Failed { .. }),
                "{default}: {refused:?}"
            );
            assert_eq!(serde_json::to_value(&inst).unwrap(), before);
            assert!(!original.exists());
            assert!(moved.exists());
            run_git(&moved, &["checkout", &info.branch]);
            assert!(!matches!(
                restore_worktree_location(&mut inst),
                RestoreOutcome::Failed { .. }
            ));
            // Git records resolved paths, and the temp directory can be a symlink.
            assert_eq!(
                Path::new(&inst.project_path).canonicalize().unwrap(),
                moved.canonicalize().unwrap()
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn reconciliation_preserves_a_failed_purge_recorded_after_planning() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _tmux = no_tmux_server();
        if !git_available() {
            return;
        }
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        inst.source_profile = "default".into();
        let snapshot = inst.clone();
        assert_eq!(plan_trashed_reconcile(&snapshot), ReconcilePlan::Relocate);
        for forced in [false, true] {
            inst.record_failed_purge(forced);
            assert_eq!(plan_trashed_reconcile(&inst), ReconcilePlan::Nothing);
            assert!(rows_needing_reconcile(std::slice::from_ref(&inst), || false).is_empty());
            storage
                .update(|rows, _| {
                    *rows = vec![inst.clone()];
                    Ok(())
                })
                .unwrap();
            let before = storage.load().unwrap().remove(0);
            let mut stale = snapshot.clone();
            assert!(!reconcile_trashed_transition(&storage, &mut stale).unwrap());
            assert!(
                reconcile_trashed_batch(&storage, std::slice::from_ref(&snapshot))
                    .unwrap()
                    .is_empty()
            );
            let after = storage.load().unwrap().remove(0);
            assert_eq!(after.failed_purge_forced(), Some(forced));
            assert_eq!(after.lifecycle_generation, before.lifecycle_generation);
            assert!(after.lifecycle_reservation.is_none());
            assert!(Path::new(&after.project_path).exists());
            assert_eq!(after.pre_trash_project_path, before.pre_trash_project_path);
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_missing_backlink_in_a_surviving_admin_record_fails_closed() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = PathBuf::from(&inst.project_path);
        let admin = checkout_record(&inst, &original).unwrap();
        let backlink = std::fs::read(admin.join("gitdir")).unwrap();
        std::fs::remove_file(admin.join("gitdir")).unwrap();
        assert!(recorded_path(&admin).is_err());
        assert!(!records_are_readable(&inst));
        assert!(unsaved_move(&inst).is_some());
        let before = serde_json::to_value(&inst).unwrap();
        assert!(matches!(
            restore_worktree_location(&mut inst),
            RestoreOutcome::Failed { .. }
        ));
        assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Failed { .. }
        ));
        assert!(!can_stay_in_place(&inst));
        std::fs::write(admin.join("gitdir"), backlink).unwrap();
        assert!(records_are_readable(&inst));
        assert!(!matches!(
            restore_worktree_location(&mut inst),
            RestoreOutcome::Failed { .. }
        ));
    }

    #[test]
    fn purge_removes_relocated_worktree() {
        let _app_guard = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        // Acceptance criterion: purging a trashed session deletes the worktree
        // at its relocated holding path, leaving nothing behind.
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Relocated { .. }
        ));
        let holding = PathBuf::from(&inst.project_path);
        assert!(holding.exists());

        let result = crate::session::deletion::perform_deletion(
            &crate::session::deletion::DeletionRequest {
                session_id: inst.id.clone(),
                instance: inst.clone(),
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            },
        );
        assert!(result.success, "purge failed: {:?}", result.errors);
        assert!(
            !holding.exists(),
            "relocated worktree should be gone after purge"
        );
        let info = inst.worktree_info.as_ref().unwrap();
        let git = GitWorktree::new(PathBuf::from(&info.main_repo_path)).unwrap();
        assert!(!git.branch_exists(&info.branch).unwrap(), "{result:?}");
    }

    /// The holding checkout is gone and the row points back at the original path, while git still
    /// has the locked record.
    #[test]
    fn purge_succeeds_and_keeps_the_branch_of_a_checkout_that_is_gone() {
        let _app_guard = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        let branch = inst.worktree_info.as_ref().unwrap().branch.clone();
        let main_repo = PathBuf::from(&inst.worktree_info.as_ref().unwrap().main_repo_path);
        let original = inst.project_path.clone();
        mark_and_trash(&mut inst);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Relocated { .. }
        ));
        let holding = PathBuf::from(&inst.project_path);
        assert!(holding.exists());

        // Divergence: the row now points back at the (gone) pre-move original,
        // while git's registered path for the still-locked entry is `holding`.
        inst.project_path = original;
        // The notice names the path as git records it, with symlinks resolved.
        let recorded = holding.canonicalize().unwrap();
        // Holding checkout gone without git: it may have been moved, so purge must keep the branch.
        std::fs::remove_dir_all(&holding).unwrap();
        let git = GitWorktree::new(main_repo.clone()).unwrap();
        git.prune_worktrees().unwrap();
        assert!(
            git.branch_exists(&branch).unwrap(),
            "precondition: branch still held by the surviving locked entry"
        );

        for delete_branch in [false, true] {
            let result = crate::session::deletion::perform_deletion(
                &crate::session::deletion::DeletionRequest {
                    session_id: inst.id.clone(),
                    instance: inst.clone(),
                    delete_worktree: true,
                    delete_branch,
                    delete_sandbox: false,
                    force_delete: true,
                    detach_hooks: true,
                    keep_scratch: false,
                },
            );
            // The hourly purge must not fail on it again (#3171).
            assert!(result.success, "{:?}", result.errors);
            assert!(git.branch_exists(&branch).unwrap());
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.contains(recorded.to_str().unwrap())),
                "{delete_branch}: {:?}",
                result.messages
            );
            assert!(result
                .messages
                .iter()
                .all(|m| !m.contains("worktree remove")));
        }
    }

    /// Regression (#the-d-key): trashing must run the sandbox container-stop
    /// step BEFORE relocating the worktree. Before the fix, `trash_session_by_id`
    /// only killed tmux and called `relocate_worktree_to_trash` directly, so a
    /// sandbox container was left running for the whole retention window and its
    /// live bind mount made this very relocation fail EBUSY. The container stop
    /// is injected here so the wiring/ordering is verified without a live docker
    /// runtime; a non-sandbox session exercises the happy path end to end.
    #[test]
    #[serial_test::serial]
    fn trash_prep_stops_container_before_relocating() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        mark_and_trash(&mut inst);
        let original = PathBuf::from(&inst.project_path);

        use std::cell::Cell;
        use std::rc::Rc;
        let stop_calls = Rc::new(Cell::new(0u32));
        let saw_sandbox_flag = Rc::new(Cell::new(true));
        let original_present_at_stop = Rc::new(Cell::new(false));

        let outcome = {
            let stop_calls = Rc::clone(&stop_calls);
            let saw_sandbox_flag = Rc::clone(&saw_sandbox_flag);
            let original_present_at_stop = Rc::clone(&original_present_at_stop);
            let original = original.clone();
            prepare_trashed_worktree_with(&mut inst, move |_id, is_sandboxed| {
                stop_calls.set(stop_calls.get() + 1);
                saw_sandbox_flag.set(is_sandboxed);
                original_present_at_stop.set(original.exists());
            })
        };

        assert_eq!(
            stop_calls.get(),
            1,
            "trash must run the container-stop step exactly once"
        );
        assert!(
            !saw_sandbox_flag.get(),
            "a non-sandbox session reports is_sandboxed=false to the stop step"
        );
        assert!(
            original_present_at_stop.get(),
            "the container stop must run BEFORE the worktree is moved"
        );
        assert!(
            matches!(outcome, RelocateOutcome::Relocated { .. }),
            "relocation still succeeds after the stop step: {outcome:?}"
        );
        let holding = trash_holding_path(&original, &inst.id).unwrap();
        assert_eq!(PathBuf::from(&inst.project_path), holding);
        assert!(holding.exists(), "worktree moved into the holding area");
        assert!(!original.exists(), "worktree left its original active path");
    }

    /// The daemon's lost-race path: a commit against a restored row is
    /// `Superseded` and leaves it untouched, then the undo moves the worktree
    /// back to the path the live row already points at.
    #[test]
    #[serial_test::serial]
    fn superseded_relocation_commit_is_followed_by_worktree_undo() {
        let _app = crate::session::test_support::isolate_app_dir();
        if !git_available() {
            return;
        }
        let (_tmp, mut inst) = real_worktree_instance();
        let original = inst.project_path.clone();
        mark_and_trash(&mut inst);
        assert!(matches!(
            relocate_worktree_to_trash(&mut inst),
            RelocateOutcome::Relocated { .. }
        ));
        let reloc = TrashRelocation {
            new_project_path: inst.project_path.clone(),
            pre_trash_project_path: inst.pre_trash_project_path.clone(),
        };

        let mut live = inst.clone();
        live.untrash();
        live.project_path = original.clone();
        live.pre_trash_project_path = None;
        let mut rows = vec![live];
        let generation = rows[0].lifecycle_generation;

        assert_eq!(
            crate::session::claim::commit_trash_relocation(&mut rows, &inst.id, generation, &reloc),
            crate::session::claim::RelocationCommit::Superseded
        );
        assert_eq!(rows[0].project_path, original, "row must stay untouched");

        assert!(matches!(
            undo_raced_relocation(&rows[0], &reloc),
            RestoreOutcome::Restored { .. }
        ));
        assert!(PathBuf::from(&original).exists());
        assert!(!PathBuf::from(&reloc.new_project_path).exists());
    }
}
