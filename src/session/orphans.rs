//! Sessions and worktrees that lost their other half, which `aoe worktree cleanup` offers to remove.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::Instance;
use crate::git::{GitWorktree, WorktreeEntry};

fn partition_orphaned_worktrees(
    worktrees: Vec<WorktreeEntry>,
    main_repo: &Path,
    tracked_paths: &HashSet<String>,
    protected_branches: &HashSet<String>,
) -> (Vec<WorktreeEntry>, Vec<WorktreeEntry>) {
    worktrees
        .into_iter()
        .filter(|wt| {
            wt.path != main_repo && !tracked_paths.contains(&wt.path.to_string_lossy().to_string())
        })
        .partition(|wt| {
            !wt.branch
                .as_ref()
                .is_some_and(|b| protected_branches.contains(b))
        })
}

/// Where a purge moves `inst`'s worktree. A row whose checkout is there is mid-purge or awaiting
/// its retry, so neither is orphaned.
fn purge_aside(inst: &Instance) -> Option<PathBuf> {
    let path = Path::new(&inst.project_path);
    path.parent()?
        .join(format!(".aoe-purge-{}", inst.id))
        .canonicalize()
        .ok()
}

/// A row is orphaned once its checkout is gone and no lifecycle operation, such as a purge that
/// may restore it, has it reserved.
pub(crate) fn is_orphaned_session(inst: &Instance, now: crate::time::Timestamp) -> bool {
    if inst.has_fresh_lifecycle_reservation(now) || inst.has_pending_trash() {
        return false;
    }
    if inst.worktree_info.is_some() {
        !Path::new(&inst.project_path).exists() && purge_aside(inst).is_none()
    } else if let Some(ws_info) = &inst.workspace_info {
        !Path::new(&ws_info.workspace_dir).exists()
    } else {
        false
    }
}

pub(crate) fn find_orphaned_sessions(instances: &[Instance]) -> Vec<Instance> {
    let now = crate::time::Timestamp::now();
    instances
        .iter()
        .filter(|inst| is_orphaned_session(inst, now))
        .cloned()
        .collect()
}

/// The removable and the protected orphaned worktrees of `git_wt`'s repository.
pub(crate) fn find_orphaned_worktrees(
    instances: &[Instance],
    git_wt: &GitWorktree,
) -> Result<(Vec<WorktreeEntry>, Vec<WorktreeEntry>)> {
    let tracked: HashSet<String> = instances
        .iter()
        .flat_map(|inst| {
            let aside = purge_aside(inst).map(|aside| aside.to_string_lossy().into_owned());
            let holding = (inst.has_pending_trash() || inst.pre_trash_project_path.is_some())
                .then(|| {
                    let original = inst
                        .pre_trash_project_path
                        .as_deref()
                        .unwrap_or(&inst.project_path);
                    crate::session::trash::trash_holding_path(Path::new(original), &inst.id)?
                        .canonicalize()
                        .ok()
                        .map(|path| path.to_string_lossy().into_owned())
                })
                .flatten();
            std::iter::once(inst.project_path.clone())
                .chain(aside)
                .chain(holding)
        })
        .collect();
    Ok(partition_orphaned_worktrees(
        git_wt.list_worktrees_with_abandoned_purges()?,
        &git_wt.repo_path,
        &tracked,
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
        let tracked = HashSet::from(["/p/wt/tracked".to_string()]);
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
