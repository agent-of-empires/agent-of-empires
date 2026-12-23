//! Git repository and worktree operations.

use std::ffi::OsStr;
use std::path::Path;

pub mod cleanup;
pub(crate) mod command;
pub mod diff;
pub mod error;
mod remote;
pub mod template;
#[cfg(any(test, debug_assertions))]
pub mod test_support;
mod worktree;

pub use remote::{
    clone_repo, get_remote_owner, get_remote_owner_with_key, get_remote_slug, get_remote_url,
};
pub(crate) use worktree::AttachmentRepair;
pub(crate) use worktree::WorktreeCreation;
#[cfg(test)]
pub(crate) use worktree::REMOVED_IN_BACKGROUND;
pub use worktree::{GitWorktree, PurgeClaim, WorktreeEntry};

/// Open the repository at `path` without searching parents, so an unrelated
/// ancestor repo (e.g. a dotfile-managed home) is never found.
pub(crate) fn open_repo_at(path: &Path) -> std::result::Result<git2::Repository, git2::Error> {
    git2::Repository::open_ext(
        path,
        git2::RepositoryOpenFlags::NO_SEARCH,
        std::iter::empty::<&OsStr>(),
    )
}

/// Whether `path` lies in a git work tree, searching parent directories.
pub fn is_in_work_tree(path: &Path) -> bool {
    git2::Repository::discover(path).is_ok_and(|repo| !repo.is_bare())
}

/// An existing directory that is not itself a Repository. Like `open_repo_at`
/// this never searches parents, so a subdirectory of a Repository counts. Git
/// metadata that exists but cannot be read or opened is not evidence of absence.
pub fn is_outside_repository(path: &Path) -> bool {
    let no_git_entry = matches!(
        std::fs::symlink_metadata(path.join(".git")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    path.is_dir()
        && no_git_entry
        && matches!(open_repo_at(path), Err(e) if e.code() == git2::ErrorCode::NotFound)
}
