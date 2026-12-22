//! Sessions and worktrees that lost their other half, which `aoe worktree cleanup` offers to remove.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::deletion::PathsInUse;
use super::Instance;
use crate::git::{GitWorktree, WorktreeEntry};

fn partition_orphaned_worktrees(
    worktrees: Vec<WorktreeEntry>,
    main_repo: &Path,
    in_use: &PathsInUse,
    protected_branches: &HashSet<String>,
) -> (Vec<WorktreeEntry>, Vec<WorktreeEntry>) {
    worktrees
        .into_iter()
        .filter(|wt| wt.path != main_repo && !in_use.covers_checkout(&wt.path))
        .partition(|wt| {
            !wt.branch
                .as_ref()
                .is_some_and(|b| protected_branches.contains(b))
        })
}

/// Where a purge moves `inst`'s worktree. A row whose checkout is there is mid-purge or awaiting
/// its retry, so neither is orphaned.
pub(super) fn purge_aside_path(inst: &Instance) -> Option<PathBuf> {
    let folder = Path::new(&inst.project_path).parent()?;
    Some(folder.join(format!(".aoe-purge-{}", inst.id)))
}

/// A row is orphaned once its checkout is gone and no lifecycle operation, such as a purge that
/// may restore it, has it reserved.
pub fn is_orphaned_session(inst: &Instance, now: crate::time::Timestamp) -> bool {
    orphaned_session_if(inst, now, |path| Ok(!path.exists())).unwrap_or(false)
}

pub fn checked_orphaned_session(
    inst: &Instance,
    now: crate::time::Timestamp,
) -> std::io::Result<bool> {
    orphaned_session_if(inst, now, |path| {
        if !path.is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Session checkout path is relative",
            ));
        }
        match path.symlink_metadata() {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    })
}

fn orphaned_session_if(
    inst: &Instance,
    now: crate::time::Timestamp,
    missing: impl Fn(&Path) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    if inst.has_fresh_lifecycle_reservation(now)
        || inst.has_pending_trash()
        || inst.pending_attach_move.is_some()
    {
        return Ok(false);
    }
    if inst.worktree_info.is_some() {
        if !missing(Path::new(&inst.project_path))? {
            return Ok(false);
        }
        purge_aside_path(inst).map_or(Ok(true), |aside| missing(&aside))
    } else if let Some(ws_info) = &inst.workspace_info {
        missing(Path::new(&ws_info.workspace_dir))
    } else {
        Ok(false)
    }
}

pub fn find_orphaned_sessions(instances: &[Instance]) -> Vec<Instance> {
    let now = crate::time::Timestamp::now();
    instances
        .iter()
        .filter(|inst| is_orphaned_session(inst, now))
        .cloned()
        .collect()
}

/// The removable and the protected orphaned worktrees of `git_wt`'s repository.
pub fn find_orphaned_worktrees(
    instances: &[Instance],
    git_wt: &GitWorktree,
) -> Result<(Vec<WorktreeEntry>, Vec<WorktreeEntry>)> {
    Ok(partition_orphaned_worktrees(
        git_wt.list_worktrees_with_abandoned_purges()?,
        &git_wt.repo_path,
        &PathsInUse::by(instances),
        &git_wt.protected_default_branch_names()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, branch: Option<&str>) -> WorktreeEntry {
        WorktreeEntry {
            path: PathBuf::from(path),
            branch: branch.map(str::to_string),
            is_detached: branch.is_none(),
        }
    }

    #[test]
    fn partition_orphaned_worktrees_keeps_the_default_branch_out_of_the_removal_list() {
        let worktrees = vec![
            entry("/p/.bare", Some("main")),
            entry("/p/main", Some("main")),
            entry("/p/wt/tracked", Some("feature/tracked")),
            entry("/p/wt/orphan", Some("feature/orphan")),
            entry("/p/wt/detached", None),
        ];
        let tracked = PathsInUse::Known(vec![PathBuf::from("/p/wt/tracked")]);
        let protected = HashSet::from(["main".to_string()]);

        let (removable, kept) =
            partition_orphaned_worktrees(worktrees, Path::new("/p/.bare"), &tracked, &protected);

        assert_eq!(
            removable.iter().map(|w| w.path.clone()).collect::<Vec<_>>(),
            vec![
                PathBuf::from("/p/wt/orphan"),
                PathBuf::from("/p/wt/detached"),
            ],
            "the main worktree and tracked worktrees drop out; real orphans stay"
        );
        assert_eq!(
            kept.iter().map(|w| w.path.clone()).collect::<Vec<_>>(),
            vec![PathBuf::from("/p/main")]
        );
    }
}
