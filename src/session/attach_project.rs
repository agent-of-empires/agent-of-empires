//! Attach a repo to a session that already exists, by converting it into a
//! multi-repo workspace (#3103).
//!
//! Both creation and attachment record every checkout in `workspace_info.repos`.
//! Without exclusive rename placement uses an unpublished private workspace.
//!
//! Three starting shapes, one result:
//!
//! - **Already a workspace**: the new repo's worktree is created inside the
//!   existing `workspace_dir`. Nothing moves.
//! - **Worktree session**: a new workspace directory is created and the session's
//!   existing worktree is moved into it with `git worktree move`, so uncommitted
//!   work travels with it.
//! - **In-place session**: a new workspace directory gets a *fresh* worktree of
//!   the session's repo. The user's own checkout is never moved or deleted, which
//!   is why this case refuses when that checkout is dirty: the session's cwd moves
//!   to the new worktree and uncommitted work would be left behind.
//!
//! Two invariants shape the code below.
//!
//! **`workspace_dir` only ever contains worktrees aoe created.** That is why the
//! in-place case creates a worktree instead of adopting the user's checkout.
//! `deletion` still verifies the layout with `workspace_dir_is_aoe_owned` rather
//! than trusting the record, and its final removal is non-recursive, so anything
//! else still sitting under the directory keeps it on disk instead of being
//! deleted with it.
//!
//! **A branch aoe did not create is never touched.** The session's branch name is a
//! suggestion. If the added repo already has that branch, the attach refuses unless
//! the caller explicitly opts into reusing it, and the reuse is recorded on the
//! repo (`branch_preexisting`) so session deletion leaves the branch alone.

use std::path::{Path, PathBuf};

use crate::time::Timestamp;
use anyhow::{bail, Context, Result};

use super::anchored_fs::AnchoredDir;
use super::builder;
use super::instance::{WorkspaceInfo, WorkspaceRepo};
use super::storage::Storage;
use crate::git::GitWorktree;

/// What to do when the resolved branch already exists in the repo being
/// attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingBranch {
    /// Refuse. The default: the branch may carry unrelated commits, and
    /// checking it out would silently feed the agent the wrong tree.
    Refuse,
    /// Check the existing branch out. Recorded as pre-existing, so session
    /// deletion leaves it in place.
    Attach,
}

/// Outcome of a successful attach, for the caller to report.
#[derive(Debug, Clone)]
pub struct AttachOutcome {
    /// The repo that was added.
    pub repo: WorkspaceRepo,
    /// Non-fatal warnings from worktree creation (submodule init, fetch).
    pub warnings: Vec<String>,
    /// Set when the session was converted into a workspace, carrying its new
    /// `project_path`. `None` when it was already a workspace and nothing moved.
    ///
    /// The surfaces report this: the session's working directory changing is the
    /// one user-visible consequence of the conversion, and anything the user had
    /// open at the old path needs to know.
    pub moved_to: Option<String>,
    /// The workspace the session now has, as persisted.
    ///
    /// Carried on the outcome so the daemon can mirror the change into its
    /// in-memory instance without re-reading from disk; the respawn immediately
    /// after reads that copy to build the container mount set and the agent cwd.
    pub workspace_info: WorkspaceInfo,
}

/// The directory leaf an attached repo is known by.
///
/// Taken from the main repo rather than the path the user typed, so pointing at
/// a worktree of a repo yields the repo's own name and collides with an
/// existing entry for it instead of sneaking in under a second name.
fn repo_leaf_name(main_repo_path: &Path) -> String {
    main_repo_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string())
}

/// Reject an attach that duplicates a repo the session already has.
///
/// Identity is the resolved main repo path, so a symlinked path, a bare path,
/// and one of the repo's own worktrees all resolve to the same repo and are
/// caught. The leaf name is checked separately because it is the directory
/// name and the label used for repo-relative path rendering, so two different
/// repos with the same leaf would be indistinguishable.
fn reject_duplicate(
    instance: &super::Instance,
    main_repo_path: &Path,
    repo_name: &str,
) -> Result<()> {
    let incoming = canonical(main_repo_path);

    if canonical(Path::new(&instance.project_path)) == incoming {
        bail!(
            "'{}' is already this session's own repo",
            main_repo_path.display()
        );
    }
    if let Some(wt) = &instance.worktree_info {
        if canonical(Path::new(&wt.main_repo_path)) == incoming {
            bail!(
                "'{}' is already this session's own repo",
                main_repo_path.display()
            );
        }
    }

    for repo in instance.all_repos() {
        if canonical(Path::new(&repo.main_repo_path)) == incoming {
            bail!(
                "'{}' is already attached to this session as '{}'",
                main_repo_path.display(),
                repo.name
            );
        }
        // Case-insensitive because the worktree directory leaf collides on
        // macOS and Windows filesystems even when the names differ in case.
        if repo.name.eq_ignore_ascii_case(repo_name) {
            bail!(
                "this session already has a repo directory named '{}' (from '{}'); \
                 attaching another would collide on disk",
                repo.name,
                repo.main_repo_path
            );
        }
    }
    Ok(())
}

/// Best-effort canonicalization for identity comparison. Falls back to the
/// path as given when it does not exist, which still compares correctly
/// against another non-existent path spelled the same way.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The branch a session's worktrees are on, if it has one.
///
/// A single-repo worktree session records it on `worktree_info`, which is
/// checked first; a multi-repo workspace session records it on
/// `workspace_info`. A plain in-place session has neither: aoe never
/// created a branch for it, so there is no session branch to mirror and
/// [`branch_for_plain_session`] supplies one instead.
fn session_branch(instance: &super::Instance) -> Option<&str> {
    instance
        .worktree_info
        .as_ref()
        .map(|w| w.branch.as_str())
        .or_else(|| instance.workspace_info.as_ref().map(|w| w.branch.as_str()))
}

/// The branch to create in a repo attached to a session that has none of its
/// own (a plain in-place session).
///
/// Not the added repo's default branch: that branch is checked out in the repo
/// itself, so `git worktree add` would refuse it, which would make attaching to
/// an in-place session impossible. Derived from the session title through the
/// same slugger creation uses, so the branch reads like one aoe would have made
/// for a worktree session with that title.
fn branch_for_plain_session(title: &str) -> String {
    let slug = builder::git_sanitize_branch_name(&builder::branch_name_from_title(title));
    if slug.is_empty() {
        "aoe-attached".to_string()
    } else {
        slug
    }
}

/// The branch to check out in the repo being attached, and whether aoe has to
/// create it.
struct BranchPlan {
    branch: String,
    create: bool,
    base: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "branch '{0}' already exists in the repo being attached and may hold unrelated commits. \
     Re-run with --attach-existing-branch to check it out as-is, and note that aoe will then \
     leave it alone when the session is deleted."
)]
pub struct AttachBranchExists(String);

#[derive(Debug, thiserror::Error)]
#[error(
    "'{title}' carries a conversation bound to its current working directory; \
     moving the session into '{workspace}' would leave that conversation unresumable. \
     Keep its current directory, or explicitly clear the resume target before attaching \
     to start a new conversation."
)]
pub struct AttachResumeBound {
    title: String,
    workspace: PathBuf,
}

/// Decide the branch for the attached repo.
///
/// The session branch is only a suggestion: branch names are repo-local, so a
/// matching name in another repo does not imply matching meaning. When the name
/// is absent from the added repo it is created from that repo's own base; when
/// it is present the caller has to say explicitly that reusing it is intended.
fn plan_branch(
    git_wt: &GitWorktree,
    suggested: &str,
    base: Option<String>,
    on_existing: ExistingBranch,
) -> Result<BranchPlan> {
    let branch = builder::git_sanitize_branch_name(suggested);
    // Checked immediately before `create_worktree` runs, so a branch created between here and there
    // surfaces as a git error rather than being silently reused.
    if git_wt
        .branch_exists(&branch)
        .with_context(|| format!("could not check whether branch '{branch}' exists"))?
    {
        if on_existing == ExistingBranch::Refuse {
            return Err(AttachBranchExists(branch).into());
        }
        return Ok(BranchPlan {
            branch,
            create: false,
            base: None,
        });
    }

    check_branch_namespace(git_wt, &branch)?;
    Ok(BranchPlan {
        branch,
        create: true,
        base,
    })
}

fn check_branch_namespace(git: &GitWorktree, branch: &str) -> Result<()> {
    if let Some(conflict) = git.branch_namespace_conflict(branch)? {
        bail!("cannot create branch '{branch}': local branch '{conflict}' conflicts");
    }
    Ok(())
}

/// Refuse when the resolved branch is already checked out in another worktree
/// of the added repo. `git worktree add` would fail anyway; catching it here
/// gives the user the path that is holding it.
fn reject_branch_checked_out(git_wt: &GitWorktree, branch: &str) -> Result<()> {
    let worktrees = git_wt
        .list_worktrees()
        .context("could not list the added repo's worktrees")?;
    if let Some(existing) = worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(branch))
    {
        bail!(
            "branch '{}' is already checked out at {} in the repo being attached",
            branch,
            existing.path.display()
        );
    }
    Ok(())
}

/// What has to happen to the session's own repo before the new one can sit
/// beside it.
enum Conversion {
    /// Already a workspace: only the new repo's worktree is created, inside the
    /// existing `workspace_dir`. Nothing moves and `project_path` is unchanged.
    Append { workspace_dir: PathBuf },
    /// Move the session's existing worktree into a new workspace with its uncommitted work.
    MoveIn {
        workspace_dir: PathBuf,
        primary: WorkspaceRepo,
        from: PathBuf,
    },
    /// In-place session: create a workspace directory and a fresh worktree of the
    /// session's repo in it. The user's own checkout is left exactly as it is.
    WorktreePrimary {
        workspace_dir: PathBuf,
        primary: WorkspaceRepo,
        create_branch: bool,
        base: Option<String>,
    },
}

impl Conversion {
    fn workspace_dir(&self) -> &Path {
        match self {
            Conversion::Append { workspace_dir }
            | Conversion::MoveIn { workspace_dir, .. }
            | Conversion::WorktreePrimary { workspace_dir, .. } => workspace_dir,
        }
    }
}

/// Whether the next launch resumes a known conversation that cannot move.
fn conversation_cannot_follow(instance: &super::Instance) -> bool {
    instance
        .conversation_target()
        .and_then(|(_, binding, _)| binding)
        .is_some_and(crate::session::ConversationBinding::is_known)
}

/// Decide how to make room for the new repo, and where the workspace lands.
///
/// The workspace directory comes from the same `workspace_path_template` and
/// `compute_path` creation uses, seeded with the session id, so a converted
/// session sits exactly where an equivalent created-multi-repo session would.
fn plan_conversion(
    instance: &super::Instance,
    profile: &str,
    on_existing: ExistingBranch,
) -> Result<Conversion> {
    if let Some(ws) = &instance.workspace_info {
        return Ok(Conversion::Append {
            workspace_dir: PathBuf::from(&ws.workspace_dir),
        });
    }

    // The session's own repo, whichever shape it is in.
    let current = PathBuf::from(&instance.project_path);
    let main_repo = match &instance.worktree_info {
        Some(wt) => canonical(Path::new(&wt.main_repo_path)),
        None => canonical(&GitWorktree::find_main_repo(&current)?),
    };
    let primary_name = repo_leaf_name(&main_repo);
    let git_wt = GitWorktree::new(main_repo.clone())?;
    let config = super::config::repo_config::resolve_config_with_repo_or_warn(profile, &main_repo);
    let workspace_dir = git_wt.compute_path(
        session_branch(instance).unwrap_or(&branch_for_plain_session(&instance.title)),
        &config.worktree.workspace_path_template,
        &instance.id[..8.min(instance.id.len())],
    )?;
    if workspace_dir.exists() {
        bail!(
            "{} already exists; remove it before attaching a project to this session",
            workspace_dir.display()
        );
    }
    let primary_worktree = workspace_dir.join(&primary_name);

    // Only an aoe-created worktree is ours to relocate.
    if let Some(wt) = instance.worktree_info.as_ref().filter(|w| w.managed_by_aoe) {
        git_wt
            .check_attachment_worktree(&current)
            .with_context(|| {
                format!(
                    "{} is not a registered worktree of {}",
                    current.display(),
                    main_repo.display()
                )
            })?;
        return Ok(Conversion::MoveIn {
            workspace_dir,
            primary: WorkspaceRepo {
                name: primary_name,
                source_path: main_repo.to_string_lossy().to_string(),
                branch: wt.branch.clone(),
                worktree_path: primary_worktree.to_string_lossy().to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                // `false` means aoe owns the branch, so delete removes it.
                // `WorktreeInfo` records no branch authorship, so a worktree aoe
                // made that was pointed at a pre-existing branch is
                // indistinguishable here. This is parity with main, where any
                // `managed_by_aoe` worktree's branch is deleted; it is not the
                // conservative choice, and closing it needs an authorship field
                // on `WorktreeInfo`.
                branch_preexisting: false,
                // Carry the existing worktree's recorded base and the session's own diff-base
                // override across the conversion.
                base_branch: wt.base_branch.clone(),
                base_branch_override: instance.base_branch_override.clone(),
                diff_base_generation: instance.diff_base_generation,
            },
            from: current,
        });
    }

    // In-place, or a worktree the user created.
    if let Some(msg) = crate::git::cleanup::dirty_worktree_message(&current) {
        bail!(
            "{} has uncommitted changes, and attaching a project moves this session into a new \
             workspace directory that would leave them behind.\n\nCommit or stash them first, \
             then attach.\n\n{}",
            current.display(),
            msg
        );
    }

    let base = builder::resolve_base_branch(
        None,
        builder::project_base_branches(profile)
            .get(&super::projects::canonical_key(main_repo.to_string_lossy()))
            .map(String::as_str),
        config.worktree.default_base_branch.as_deref(),
    );
    // A fresh worktree cannot check out the branch the user's checkout already has, so the session
    // gets one derived from its title, planned against the same opt-in rule the added repo uses.
    let plan = plan_branch(
        &git_wt,
        &branch_for_plain_session(&instance.title),
        base,
        on_existing,
    )?;
    reject_branch_checked_out(&git_wt, &plan.branch)?;

    Ok(Conversion::WorktreePrimary {
        workspace_dir,
        primary: WorkspaceRepo {
            name: primary_name,
            source_path: main_repo.to_string_lossy().to_string(),
            branch: plan.branch,
            worktree_path: primary_worktree.to_string_lossy().to_string(),
            main_repo_path: main_repo.to_string_lossy().to_string(),
            managed_by_aoe: true,
            branch_preexisting: !plan.create,
            base_branch: plan.create.then(|| plan.base.clone()).flatten(),
            // Same carry-forward as the MoveIn arm above: the session's own
            // override has no other home once it is a workspace member.
            base_branch_override: instance.base_branch_override.clone(),
            diff_base_generation: instance.diff_base_generation,
        },
        create_branch: plan.create,
        base: plan.base,
    })
}

/// Validate an attachment without filesystem changes or persistence.
/// Callers quiesce moving sessions before the plan is revalidated at commit.
pub fn plan(
    instance: &super::Instance,
    profile: &str,
    repo_path: &Path,
    on_existing: ExistingBranch,
) -> Result<AttachPlan> {
    anyhow::ensure!(
        instance.pending_attach_move.is_none(),
        "the previous project attachment is awaiting checkout recovery"
    );
    // A scratch session has no repo of its own: its cwd is `<app_dir>/scratch/ <id>/`, which
    // deletion removes wholesale.
    if instance.scratch {
        bail!(
            "'{}' is a scratch session, which has no repo to attach to. Create a session on the \
             repo instead.",
            instance.title
        );
    }

    // Lifecycle states that are never a legitimate moment to attach, on any surface.
    if matches!(
        instance.status,
        super::Status::Creating | super::Status::Deleting
    ) {
        bail!(
            "'{}' is still being created or is being deleted; wait for it to settle before \
             attaching a project.",
            instance.title
        );
    }
    if instance.is_trashed() {
        bail!(
            "'{}' is in the trash; restore it before attaching a project.",
            instance.title
        );
    }
    if instance.is_archived() {
        bail!(
            "'{}' is archived and its agent stays stopped; unarchive it before attaching a \
             project.",
            instance.title
        );
    }
    if !GitWorktree::is_git_repo(repo_path) {
        bail!(
            "not a git repository: {}\nAttaching a project needs a git repo so aoe can create a \
             worktree for it.",
            repo_path.display()
        );
    }

    let main_repo_path = GitWorktree::find_main_repo(repo_path)?;
    let main_repo_path = canonical(&main_repo_path);
    let repo_name = repo_leaf_name(&main_repo_path);
    reject_duplicate(instance, &main_repo_path, &repo_name)?;

    // Resolved against the repo being attached: it is the repo a worktree gets created in, so its
    // own `.agent-of-empires/config.toml` governs submodule init and the default base branch.
    let config =
        super::config::repo_config::resolve_config_with_repo_or_warn(profile, &main_repo_path);
    let git_wt = GitWorktree::new(main_repo_path.clone())?
        .with_init_submodules(config.worktree.init_submodules);

    let base = builder::resolve_base_branch(
        None,
        builder::project_base_branches(profile)
            .get(&super::projects::canonical_key(
                main_repo_path.to_string_lossy(),
            ))
            .map(String::as_str),
        config.worktree.default_base_branch.as_deref(),
    );
    // The session's own branch when it has one, else one derived from its title.
    let suggested = session_branch(instance)
        .map(str::to_string)
        .unwrap_or_else(|| branch_for_plain_session(&instance.title));
    let plan = plan_branch(&git_wt, &suggested, base, on_existing)?;
    reject_branch_checked_out(&git_wt, &plan.branch)?;

    // Plan the conversion before touching anything, so a refusal (dirty checkout, workspace path
    // taken, branch already checked out) happens with nothing created.
    let conversion = plan_conversion(instance, profile, on_existing)?;
    if !matches!(conversion, Conversion::Append { .. }) && conversation_cannot_follow(instance) {
        return Err(AttachResumeBound {
            title: instance.title.clone(),
            workspace: conversion.workspace_dir().to_path_buf(),
        }
        .into());
    }

    let workspace_dir = conversion.workspace_dir().to_path_buf();
    let worktree_path = workspace_dir.join(&repo_name);
    if worktree_path.exists() {
        bail!(
            "{} already exists; remove it, or delete the session that owns it, before attaching",
            worktree_path.display()
        );
    }

    Ok(AttachPlan {
        // Appending to an existing workspace leaves `project_path` alone; the
        // other two shapes move the session into a new workspace directory.
        moves_session: !matches!(conversion, Conversion::Append { .. }),
        conversion,
        workspace_dir,
        added_name: repo_name,
        added_main_repo: main_repo_path,
        added_branch: plan,
        added_worktree: worktree_path,
        init_submodules: config.worktree.init_submodules,
        on_existing,
    })
}

/// A validated attach, with nothing written yet.
///
/// Kept separate from filesystem execution so a caller can find out that an attach will be
/// refused *before* quiescing the session for it. The moving shapes need the
/// worker stopped and the sandbox container removed first (a container holds the
/// worktree as an active mount, so `rename(2)` on it fails `EBUSY`), and doing
/// that for an attach that then fails validation would stop a session for
/// nothing.
pub struct AttachPlan {
    /// True when the session's working directory changes, so the caller has to
    /// stop the session around conversion and start it again afterwards.
    ///
    /// False only when the session is already a workspace and the new repo just
    /// appears inside it, which is the one shape that needs no quiescing.
    pub moves_session: bool,
    conversion: Conversion,
    workspace_dir: PathBuf,
    added_name: String,
    added_main_repo: PathBuf,
    added_branch: BranchPlan,
    added_worktree: PathBuf,
    init_submodules: bool,
    on_existing: ExistingBranch,
}

impl AttachPlan {
    /// The directory the session ends up working in.
    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// The session's own worktree, when attaching moves it.
    pub fn moved_worktree(&self) -> Option<&Path> {
        match &self.conversion {
            Conversion::MoveIn { from, .. } => Some(from),
            _ => None,
        }
    }

    pub fn check_placement_filesystems(&self) -> Result<()> {
        placement(&self.workspace_dir, &self.conversion).map(|_| ())
    }
}

/// Do the filesystem work for a validated plan, without persisting anything.
///
/// The caller must already have quiesced the session when
/// [`AttachPlan::moves_session`] is set.
#[cfg(test)]
fn execute(instance: &super::Instance, plan: AttachPlan) -> Result<PreparedAttach> {
    execute_with_intent(instance, plan, |_| Ok(()))
}

fn execute_with_intent(
    instance: &super::Instance,
    plan: AttachPlan,
    record_intent: impl FnOnce(PendingAttachMove) -> Result<()>,
) -> Result<PreparedAttach> {
    let AttachPlan {
        conversion,
        workspace_dir,
        added_name: repo_name,
        added_main_repo: main_repo_path,
        added_branch: plan,
        added_worktree,
        init_submodules,
        ..
    } = plan;
    let git_wt = GitWorktree::new(main_repo_path.clone())?.with_init_submodules(init_submodules);

    let workspace_error = |error: anyhow::Error| {
        rollback_error(error, Vec::new(), true).context(format!(
            "could not prepare the workspace {}",
            workspace_dir.display()
        ))
    };
    let portable = placement(&workspace_dir, &conversion).map_err(workspace_error)?;
    let original_checkout = portable
        .then(|| {
            let path = PathBuf::from(&instance.project_path);
            AnchoredDir::open_traversal(&path).map(|directory| (path, directory))
        })
        .transpose()
        .map_err(workspace_error)?;
    let owned_workspace = if matches!(conversion, Conversion::Append { .. }) {
        None
    } else if portable {
        let parent = workspace_dir
            .parent()
            .context("workspace needs a parent directory")?;
        std::fs::create_dir_all(parent).map_err(|error| workspace_error(error.into()))?;
        Some(reserve_private_directory(parent, &workspace_dir).map_err(workspace_error)?)
    } else {
        Some(prepare_workspace_directory(&workspace_dir).map_err(workspace_error)?)
    };
    let workspace_dir = owned_workspace
        .as_ref()
        .map_or(workspace_dir, |directory| directory.path().to_path_buf());
    let worktree_path = workspace_dir.join(
        added_worktree
            .file_name()
            .context("missing checkout name")?,
    );
    let mut undo = Undo {
        workspace_dir: owned_workspace.map(|directory| (workspace_dir.clone(), directory)),
        original_checkout,
        retain_paths: portable,
        ..Undo::default()
    };

    // `moved_to` is the session's new working directory, which is the workspace root, not the
    // primary's worktree inside it: that is where a session created multi-repo starts, and it is
    // what `attach_planned` persists as `project_path`.
    let moved_to = (!matches!(conversion, Conversion::Append { .. }))
        .then(|| workspace_dir.to_string_lossy().to_string());

    let mut move_warning = None;
    let primary = match &conversion {
        Conversion::Append { .. } => None,
        Conversion::MoveIn { primary, .. } if portable => {
            let mut primary = primary.clone();
            primary.worktree_path = workspace_dir
                .join(&primary.name)
                .to_string_lossy()
                .into_owned();
            Some(primary)
        }
        Conversion::MoveIn { primary, from, .. } => {
            let to = PathBuf::from(&primary.worktree_path);
            let moved = (|| -> Result<_> {
                let original = AnchoredDir::open_traversal(from)?;
                let primary_git = GitWorktree::new(PathBuf::from(&primary.main_repo_path))?;
                let (placed, warning) = move_owned_checkout(&primary_git, from, &to, &original)?;
                Ok((placed, warning))
            })();
            match moved {
                Ok((placed, warning)) => {
                    move_warning = warning;
                    undo.moved_primary =
                        Some((primary.main_repo_path.clone(), to, from.clone(), placed));
                }
                Err(e) => {
                    return Err(undo.rejection(e, true)).with_context(|| {
                        format!(
                            "could not move this session's worktree into {}",
                            workspace_dir.display()
                        )
                    });
                }
            }
            Some(primary.clone())
        }
        Conversion::WorktreePrimary {
            primary,
            create_branch,
            base,
            ..
        } => {
            let to = workspace_dir.join(
                Path::new(&primary.worktree_path)
                    .file_name()
                    .context("missing checkout name")?,
            );
            let primary_git = GitWorktree::new(PathBuf::from(&primary.main_repo_path))
                .map_err(|error| undo.rejection(error.into(), true))?
                .with_init_submodules(init_submodules);
            if let Err(error) = create_attach_worktree(
                &primary_git,
                Path::new(&primary.main_repo_path),
                (&to, portable),
                &primary.branch,
                *create_branch,
                base.as_deref(),
                &mut undo.created_primary,
            ) {
                return Err(undo.rejection(error, true)).with_context(|| {
                    format!(
                        "could not create a worktree for this session's own repo in {}",
                        workspace_dir.display()
                    )
                });
            }
            let mut primary = primary.clone();
            primary.worktree_path = undo
                .created_primary
                .as_ref()
                .expect("prepared primary checkout")
                .path
                .to_string_lossy()
                .into_owned();
            Some(primary)
        }
    };

    let mut warnings = match create_attach_worktree(
        &git_wt,
        &main_repo_path,
        (&worktree_path, portable),
        &plan.branch,
        plan.create,
        plan.base.as_deref(),
        &mut undo.added,
    ) {
        Ok(w) => w,
        Err(error) => {
            return Err(undo.rejection(error, true))
                .with_context(|| format!("could not create a worktree for '{repo_name}'"));
        }
    };
    warnings.extend(move_warning);

    if let Some((path, original)) = &undo.original_checkout {
        if let Err(error) = confirm_checkout_at(path, original) {
            return Err(undo.rejection(error, true));
        }
    }
    if let Err(error) = undo.publish_branches() {
        return Err(undo.rejection(error, true));
    }
    if portable {
        if let Conversion::MoveIn {
            primary: planned,
            from,
            ..
        } = &conversion
        {
            let to = PathBuf::from(&primary.as_ref().expect("prepared primary").worktree_path);
            let (_, original) = undo.original_checkout.as_ref().expect("original checkout");
            let (_, private) = undo.workspace_dir.as_ref().expect("reserved workspace");
            let (source, git, intent) = (|| -> Result<_> {
                let source = CheckoutSlot::new(from)?;
                let main_repo = PathBuf::from(&planned.main_repo_path);
                let git = GitWorktree::new(main_repo.clone())?;
                let intent = PendingAttachMove {
                    from: from.clone(),
                    to,
                    primary: original.directory_identity()?,
                    source_parent: source.parent.directory_identity()?,
                    workspace: private.directory_identity()?,
                    main_repo,
                    repair: git.capture_attachment_repair(from)?,
                };
                Ok((source, git, intent))
            })()
            .map_err(|error| undo.rejection(error, true))?;
            record_intent(intent.clone())
                .and_then(|()| {
                    move_into_private_workspace(&git, &source, &intent, original, private)
                })
                .with_context(|| {
                    undo.retained_paths()
                        .chain(undo.published_branches())
                        .collect::<Vec<_>>()
                        .join("; ")
                })?;
        }
    }

    let repo = WorkspaceRepo {
        name: repo_name,
        source_path: main_repo_path.to_string_lossy().to_string(),
        branch: plan.branch.clone(),
        worktree_path: undo
            .added
            .as_ref()
            .expect("prepared added checkout")
            .path
            .to_string_lossy()
            .into_owned(),
        main_repo_path: main_repo_path.to_string_lossy().to_string(),
        managed_by_aoe: true,
        // True when the branch was already there and the caller opted into
        // reusing it, so deleting the session leaves the user's branch alone.
        branch_preexisting: !plan.create,
        // Recorded only when aoe forked the branch from this base; an
        // attach-existing-branch repo has no base of its own.
        base_branch: plan.create.then(|| plan.base.clone()).flatten(),
        base_branch_override: None,
        diff_base_generation: 0,
    };

    // The repo list the session ends up with: whatever it already had, then the
    // session's own repo when this converted it, then the new one.
    let mut repos: Vec<WorkspaceRepo> = instance.all_repos().to_vec();
    repos.extend(primary);
    repos.push(repo.clone());

    let workspace_info = WorkspaceInfo {
        branch: session_branch(instance)
            .map(str::to_string)
            .unwrap_or_else(|| repos[0].branch.clone()),
        workspace_dir: workspace_dir.to_string_lossy().to_string(),
        repos,
        created_at: instance
            .workspace_info
            .as_ref()
            .map(|ws| ws.created_at)
            .unwrap_or_else(Timestamp::now),
        cleanup_on_delete: true,
    };

    Ok(PreparedAttach {
        outcome: AttachOutcome {
            repo,
            warnings,
            moved_to,
            workspace_info,
        },
        undo,
    })
}

fn reserve_private_directory(parent: &Path, preferred: &Path) -> Result<AnchoredDir> {
    let name = preferred
        .file_name()
        .context("missing directory name")?
        .to_string_lossy();
    // Leave room for the delimiter and six random bytes under NAME_MAX (255).
    let prefix = format!("{}-", &name[..name.floor_char_boundary(248)]);
    let path = attachment_tempdir(std::ffi::OsStr::new(&prefix), parent)?.keep();
    let anchor = AnchoredDir::open_traversal(&path)?;
    if let Err(error) = anchor.check_owner_only() {
        let _ = std::fs::remove_dir(&path);
        return Err(error);
    }
    Ok(anchor)
}

fn attachment_tempdir(prefix: &std::ffi::OsStr, parent: &Path) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    Ok(tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?)
}

fn placement(workspace: &Path, conversion: &Conversion) -> Result<bool> {
    let append = matches!(conversion, Conversion::Append { .. });
    let parent = if append {
        workspace
    } else {
        anyhow::ensure!(
            !workspace.try_exists()?,
            "workspace already exists at {}",
            workspace.display()
        );
        let mut parent = workspace
            .parent()
            .context("workspace needs a parent directory")?;
        while !parent.try_exists()? {
            parent = parent
                .parent()
                .context("workspace has no existing ancestor")?;
        }
        parent
    };
    let destination = AnchoredDir::open_reference(parent)?;
    let mut portable = !supports_exclusive_placement(&destination)?;
    if let Conversion::MoveIn { from, .. } = conversion {
        let source = AnchoredDir::open_traversal(from)?;
        let source_parent = from
            .parent()
            .context("primary checkout needs a parent directory")?;
        anyhow::ensure!(
            source.directory_identity()?.dev == destination.directory_identity()?.dev,
            "cannot move {} into {} across filesystems",
            from.display(),
            workspace.display()
        );
        if !portable {
            portable = !supports_exclusive_placement(&AnchoredDir::open_reference(source_parent)?)?;
        }
    }
    if portable {
        let probe = CheckoutStaging::new(&destination)?;
        probe.slot.parent.check_owner_only()?;
    }
    Ok(portable)
}

fn supports_exclusive_placement(parent: &AnchoredDir) -> Result<bool> {
    let staging = CheckoutStaging::new(parent)?;
    std::fs::create_dir(staging.path())?;
    let destination = CheckoutSlot::new(&staging.slot.parent.path().join("probe"))?;
    let result = staging.slot.move_to(&destination);
    let slot = if result.is_ok() {
        &destination
    } else {
        &staging.slot
    };
    slot.parent.remove_empty_dir(&slot.leaf)?;
    match result {
        Ok(()) => Ok(true),
        Err(error) if exclusive_rename_unsupported(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn prepare_workspace_directory(path: &Path) -> Result<AnchoredDir> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let destination = CheckoutSlot::new(path)?;
    let staging = CheckoutStaging::new(&destination.parent)?;
    std::fs::create_dir(staging.path())?;
    let created = staging.slot.parent.child(&staging.slot.leaf)?;
    match staging.publish(&destination, &created) {
        Ok(placed) => Ok(placed),
        Err(error) if !error.is::<AttachRollbackIncomplete>() => {
            staging.slot.parent.remove_empty_dir(&staging.slot.leaf)?;
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn create_attach_worktree(
    git: &GitWorktree,
    repo: &Path,
    (path, portable): (&Path, bool),
    branch: &str,
    create_branch: bool,
    base: Option<&str>,
    undo: &mut Option<CreatedCheckout>,
) -> Result<Vec<String>> {
    if portable {
        return create_reserved_worktree(git, repo, path, branch, create_branch, base, undo);
    }
    match path.symlink_metadata() {
        Ok(_) => {
            return Err(crate::git::error::GitError::WorktreeAlreadyExists(path.into()).into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let destination = CheckoutSlot::new(path)?;
    let staging = CheckoutStaging::new(&destination.parent)?;
    let staged = staging.path();
    let mut created = crate::git::WorktreeCreation::default();
    let result =
        git.prepare_attachment_worktree(branch, &staged, create_branch, base, &mut created, false);
    if created.checkout_uncertain {
        return Err(result
            .err()
            .map(anyhow::Error::new)
            .unwrap_or_else(|| anyhow::anyhow!("git worktree add did not succeed"))
            .context(AttachRollbackIncomplete(format!(
                "could not establish ownership of {}",
                staged.display(),
            ))));
    }
    let cleanup_private = |error: anyhow::Error| {
        if created.checkout_created {
            if let Err(cleanup) = git.remove_worktree(&staged, true) {
                return error.context(AttachRollbackIncomplete(format!(
                    "checkout retained at {}: {cleanup}",
                    staged.display()
                )));
            }
        }
        error
    };
    let (mut warnings, deferred_tip) = result.map_err(|error| cleanup_private(error.into()))?;
    let directory = staging
        .slot
        .parent
        .child(&staging.slot.leaf)
        .with_context(|| {
            AttachRollbackIncomplete(format!(
                "could not verify created checkout {}",
                staged.display()
            ))
        })?;
    let mut placement = None;
    let moved = git.relocate_attachment_checkout(&staged, path, || {
        placement = Some(staging.publish(&destination, &directory)?);
        Ok(())
    });
    let moved = match moved {
        Ok(moved) => moved,
        Err(error) if !error.is::<AttachRollbackIncomplete>() => {
            return Err(cleanup_private(error))
        }
        Err(error) => return Err(error),
    };
    let placed = placement.expect("relocated checkout has a placement");
    confirm_checkout_at(path, &placed)?;
    warnings.extend(moved.into_warning());
    *undo = Some(CreatedCheckout {
        path: path.to_path_buf(),
        main_repo_path: repo.to_path_buf(),
        directory: placed,
        branch: deferred_tip.map(|tip| NewBranch::Pending(branch.to_owned(), tip)),
    });
    Ok(warnings)
}

fn create_reserved_worktree(
    git: &GitWorktree,
    repo: &Path,
    path: &Path,
    branch: &str,
    create_branch: bool,
    base: Option<&str>,
    undo: &mut Option<CreatedCheckout>,
) -> Result<Vec<String>> {
    let directory =
        reserve_private_directory(path.parent().context("missing checkout parent")?, path)?;
    let path = directory.path().to_path_buf();
    let mut created = crate::git::WorktreeCreation::default();
    let result =
        git.prepare_attachment_worktree(branch, &path, create_branch, base, &mut created, true);
    if created.checkout_uncertain {
        return Err(result
            .err()
            .map(anyhow::Error::new)
            .unwrap_or_else(|| anyhow::anyhow!("could not confirm Git registration"))
            .context(AttachRollbackIncomplete(format!(
                "checkout retained at {}",
                path.display()
            ))));
    }
    if created.checkout_created {
        confirm_checkout_at(&path, &directory)?;
        let branch = result
            .as_ref()
            .ok()
            .and_then(|(_, tip)| *tip)
            .map(|tip| NewBranch::Pending(branch.to_owned(), tip));
        *undo = Some(CreatedCheckout {
            path,
            main_repo_path: repo.to_owned(),
            directory,
            branch,
        });
    } else {
        return result.map(|(warnings, _)| warnings).with_context(|| {
            format!(
                "reserved checkout path was left in place: {}",
                path.display()
            )
        });
    }
    result.map(|(warnings, _)| warnings).map_err(Into::into)
}

enum NewBranch {
    Pending(String, git2::Oid),
    Published(String),
}

struct CreatedCheckout {
    path: PathBuf,
    main_repo_path: PathBuf,
    directory: AnchoredDir,
    branch: Option<NewBranch>,
}

impl CreatedCheckout {
    fn publish_branch(&mut self) -> Result<()> {
        let Some(NewBranch::Pending(name, tip)) = &self.branch else {
            return Ok(());
        };
        verify_checkout(&self.path, &self.directory)?;
        let repo = crate::git::open_repo_at(&self.path)?;
        anyhow::ensure!(
            repo.head_detached()? && repo.head()?.target() == Some(*tip),
            "checkout at {} no longer has the prepared base",
            self.path.display()
        );
        let tip = *tip;
        let name = name.clone();
        let reference = format!("refs/heads/{name}");
        repo.branch(&name, &repo.find_commit(tip)?, false)
            .with_context(|| {
                format!(
                    "could not create branch '{name}' in {}",
                    self.main_repo_path.display()
                )
            })?;

        self.branch = Some(NewBranch::Published(name));
        // The prepared working tree already contains this commit. Only change HEAD.
        verify_checkout(&self.path, &self.directory)?;
        repo.set_head(&reference)?;
        anyhow::ensure!(
            repo.head()?.target() == Some(tip),
            "branch {reference} changed during attachment"
        );
        confirm_checkout_at(&self.path, &self.directory)
    }
}

fn verify_checkout(path: &Path, original: &AnchoredDir) -> Result<()> {
    anyhow::ensure!(
        AnchoredDir::open_traversal(path)?.same_directory(original)?,
        "checkout at {} changed during attachment",
        path.display()
    );
    Ok(())
}

fn confirm_checkout_at(path: &Path, original: &AnchoredDir) -> Result<()> {
    verify_checkout(path, original).with_context(|| {
        AttachRollbackIncomplete(format!(
            "could not confirm checkout identity at {}",
            path.display()
        ))
    })
}

#[cfg(test)]
thread_local! {
    static BEFORE_CHECKOUT_CLAIM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, debug_assertions))]
thread_local! {
    static CHECKOUT_RENAME_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    static FAIL_PORTABLE_ATTACHMENT_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RECOVERY_CAN_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const STAGED_CHECKOUT: &str = "checkout";

struct CheckoutSlot {
    parent: AnchoredDir,
    leaf: PathBuf,
}

impl CheckoutSlot {
    fn new(path: &Path) -> Result<Self> {
        Ok(Self {
            parent: AnchoredDir::open_reference(path.parent().context("checkout needs a parent")?)?,
            leaf: path.file_name().context("checkout needs a name")?.into(),
        })
    }

    fn move_to(&self, destination: &Self) -> Result<()> {
        #[cfg(any(test, debug_assertions))]
        if let Some(errno) = CHECKOUT_RENAME_ERROR.get() {
            return Err(std::io::Error::from_raw_os_error(errno).into());
        }
        self.parent
            .rename_child_exclusive(&self.leaf, &destination.parent, &destination.leaf)
    }

    fn path(&self) -> PathBuf {
        self.parent.path().join(&self.leaf)
    }
}

fn exclusive_rename_unsupported(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(crate::process::exchange_unsupported)
}

struct CheckoutStaging {
    slot: CheckoutSlot,
}

impl CheckoutStaging {
    fn new(parent: &AnchoredDir) -> Result<Self> {
        let staging = attachment_tempdir(std::ffi::OsStr::new(".aoe-attach-"), parent.path())?;
        let parent = AnchoredDir::open_traversal(staging.path())?;
        let _ = staging.keep();
        Ok(Self {
            slot: CheckoutSlot {
                parent,
                leaf: STAGED_CHECKOUT.into(),
            },
        })
    }

    fn path(&self) -> PathBuf {
        self.slot.path()
    }

    fn publish(&self, destination: &CheckoutSlot, original: &AnchoredDir) -> Result<AnchoredDir> {
        self.slot.move_to(destination)?;
        let path = destination.path();
        let placed = destination
            .parent
            .child(&destination.leaf)
            .with_context(|| {
                AttachRollbackIncomplete(format!("could not open {}", path.display()))
            })?;
        confirm_checkout_at(&path, original)?;
        Ok(placed)
    }
}

impl Drop for CheckoutStaging {
    fn drop(&mut self) {
        // A checkout left here needs recovery, not recursive cleanup.
        let _ = std::fs::remove_dir(self.slot.parent.path());
    }
}

struct HeldCheckout {
    staging: CheckoutStaging,
    source: CheckoutSlot,
}

impl HeldCheckout {
    fn take(path: &Path, original: &AnchoredDir) -> Result<Self> {
        verify_checkout(path, original).with_context(|| {
            AttachRollbackIncomplete(format!("could not prove ownership of {}", path.display()))
        })?;
        let source = CheckoutSlot::new(path)?;
        let staging = CheckoutStaging::new(&source.parent)?;
        let held = Self { staging, source };

        #[cfg(test)]
        BEFORE_CHECKOUT_CLAIM.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });

        if let Err(error) = held.source.move_to(&held.staging.slot) {
            return Err(match verify_checkout(path, original) {
                Ok(()) => error,
                Err(probe) => error.context(AttachRollbackIncomplete(format!("{probe:#}"))),
            });
        }
        let slot = &held.staging.slot;
        let identity = slot.parent.child(&slot.leaf).and_then(|directory| {
            anyhow::ensure!(
                directory.same_directory(original)?,
                "staged checkout is not the prepared checkout"
            );
            Ok(())
        });
        if let Err(error) = identity {
            return Err(held
                .return_to_source(error)
                .context(AttachRollbackIncomplete(format!(
                    "checkout at {} changed during attachment",
                    path.display()
                ))));
        }
        Ok(held)
    }

    fn return_to_source(&self, error: anyhow::Error) -> anyhow::Error {
        match self.staging.slot.move_to(&self.source) {
            Ok(()) => error,
            Err(return_error) => error.context(AttachRollbackIncomplete(format!(
                "could not put the checkout at {} back at its source: {return_error:#}",
                self.staging.path().display()
            ))),
        }
    }

    fn publish(&self, to: &CheckoutSlot, original: &AnchoredDir) -> Result<AnchoredDir> {
        self.staging.publish(to, original).map_err(|error| {
            if error.is::<AttachRollbackIncomplete>() {
                error
            } else {
                self.return_to_source(error)
            }
        })
    }
}

fn move_owned_checkout(
    git: &GitWorktree,
    from: &Path,
    to: &Path,
    original: &AnchoredDir,
) -> Result<(AnchoredDir, Option<String>)> {
    verify_checkout(from, original).with_context(|| {
        AttachRollbackIncomplete(format!("could not prove ownership of {}", from.display()))
    })?;
    let destination = CheckoutSlot::new(to)?;
    if destination.parent.entry_stat(&destination.leaf)?.is_some() {
        return Err(crate::git::error::GitError::WorktreeAlreadyExists(to.into()).into());
    }
    let mut placement = None;
    let moved = git.relocate_attachment_checkout(from, to, || {
        let held = HeldCheckout::take(from, original).context(AttachMoveFailed)?;
        placement = Some(
            held.publish(&destination, original)
                .context(AttachMoveFailed)?,
        );
        Ok(())
    })?;
    let placed = placement.expect("relocated checkout has a placement");
    confirm_checkout_at(to, &placed)?;
    Ok((placed, moved.into_warning()))
}

fn move_into_private_workspace(
    git: &GitWorktree,
    source: &CheckoutSlot,
    intent: &PendingAttachMove,
    original: &AnchoredDir,
    workspace: &AnchoredDir,
) -> Result<()> {
    confirm_checkout_at(&intent.from, original)?;
    let target = CheckoutSlot::new(&intent.to)?;
    anyhow::ensure!(
        source
            .parent
            .child(&source.leaf)?
            .same_directory(original)?,
        "original checkout changed"
    );
    anyhow::ensure!(
        target.parent.same_directory(workspace)?,
        "private workspace changed"
    );
    workspace.sync()?;
    CheckoutSlot::new(workspace.path())?.parent.sync()?;
    source
        .parent
        .rename_into_private_dir(&source.leaf, workspace, target.leaf.as_os_str())
        .context(AttachMoveFailed)?;
    let placed = intent.verify_moved_checkout()?;
    git.recover_attachment_repair(&intent.to, &placed, &intent.repair)
}

fn remove_created_checkout(git: &GitWorktree, path: &Path, original: &AnchoredDir) -> Result<()> {
    let held = HeldCheckout::take(path, original)?;
    let staged = held.staging.path();
    (|| -> Result<()> {
        git.repair_worktree(&staged)?;
        git.remove_worktree(&staged, true)?;
        Ok(())
    })()
    .with_context(|| format!("checkout retained at {}", staged.display()))
}

/// Filesystem work done before committing the attachment.
///
/// Record only resources this attachment owns, even when creation fails partway.
#[derive(Default)]
struct Undo {
    original_checkout: Option<(PathBuf, AnchoredDir)>,
    retain_paths: bool,
    /// Only set for a newly created workspace, so an append
    /// never removes the directory the session already lives in.
    workspace_dir: Option<(PathBuf, AnchoredDir)>,
    /// `(main_repo, moved_to, previous_path, checkout_at_destination)`.
    moved_primary: Option<(String, PathBuf, PathBuf, AnchoredDir)>,
    created_primary: Option<CreatedCheckout>,
    added: Option<CreatedCheckout>,
}

impl Undo {
    fn publish_branches(&mut self) -> Result<()> {
        for checkout in [self.created_primary.as_ref(), self.added.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(NewBranch::Pending(branch, _)) = &checkout.branch {
                let git = GitWorktree::new(checkout.main_repo_path.clone())?;
                if git.branch_exists(branch)? {
                    return Err(AttachBranchExists(branch.clone()).into());
                }
                check_branch_namespace(&git, branch).with_context(|| {
                    format!(
                        "branch namespace conflict in {}",
                        checkout.main_repo_path.display()
                    )
                })?;
            }
        }
        for checkout in [self.created_primary.as_mut(), self.added.as_mut()]
            .into_iter()
            .flatten()
        {
            checkout.publish_branch()?;
        }
        Ok(())
    }

    fn rejection(&self, mut error: anyhow::Error, confirm: bool) -> anyhow::Error {
        let warnings = self.run();
        for message in self.published_branches() {
            error = error.context(message);
        }
        if let Some((path, original)) = &self.original_checkout {
            if let Err(identity) = confirm_checkout_at(path, original) {
                error = error.context(AttachRollbackIncomplete(format!("{identity:#}")));
            }
        }
        if self.retain_paths {
            let retained = self.retained_paths().collect::<Vec<_>>();
            if !retained.is_empty() {
                error = error.context(retained.join("; "));
            }
            if confirm && !error.is::<AttachRollbackIncomplete>() {
                return error.context(AttachRefusedWithRetainedPaths);
            }
            return error;
        }
        rollback_error(error, warnings, confirm)
    }

    fn published_branches(&self) -> impl Iterator<Item = String> + '_ {
        // A published ref can be adopted concurrently, so rollback never deletes it.
        self.created_primary
            .iter()
            .chain(self.added.iter())
            .filter_map(|checkout| {
                let Some(NewBranch::Published(branch)) = &checkout.branch else {
                    return None;
                };
                Some(format!(
                    "published branch '{branch}' was retained in {}",
                    checkout.main_repo_path.display()
                ))
            })
    }

    fn retained_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.created_primary
            .iter()
            .chain(self.added.iter())
            .map(|checkout| format!("checkout retained at {}", checkout.path.display()))
            .chain(
                self.workspace_dir
                    .iter()
                    .map(|(path, _)| format!("workspace retained at {}", path.display())),
            )
    }

    fn restore_primary(&self) -> Result<()> {
        let Some((main_repo, from, to, original)) = &self.moved_primary else {
            return Ok(());
        };
        (|| -> Result<()> {
            let git = GitWorktree::new(PathBuf::from(main_repo))?;
            let warning = move_owned_checkout(&git, from, to, original)?.1;
            if let Some(warning) = warning {
                bail!("{warning}");
            }
            Ok(())
        })()
        .with_context(|| {
            format!(
                "could not confirm a return from {} to {}",
                from.display(),
                to.display()
            )
        })
    }

    /// Best effort, reporting each failed inverse rather than claiming rollback.
    fn run(&self) -> Vec<String> {
        if self.retain_paths {
            return Vec::new();
        }
        let mut warnings = Vec::new();
        for created in [self.added.as_ref(), self.created_primary.as_ref()]
            .into_iter()
            .flatten()
        {
            match GitWorktree::new(created.main_repo_path.clone()) {
                Ok(git) => {
                    if let Err(error) =
                        remove_created_checkout(&git, &created.path, &created.directory)
                    {
                        warnings.push(format!(
                            "could not remove {}: {error:#}",
                            created.path.display()
                        ));
                    }
                }
                Err(error) => warnings.push(format!(
                    "could not open {} for attachment cleanup: {error}",
                    created.main_repo_path.display()
                )),
            }
        }
        if let Err(error) = self.restore_primary() {
            warnings.push(format!("{error:#}"));
        }
        if let Some((path, original)) = &self.workspace_dir {
            let removed = (|| -> Result<()> {
                anyhow::ensure!(
                    original.read_dir_complete(Path::new(""), 1)?.is_empty(),
                    "workspace is not empty"
                );
                let held = HeldCheckout::take(path, original)?;
                let slot = &held.staging.slot;
                slot.parent
                    .remove_empty_dir(&slot.leaf)
                    .map_err(|error| held.return_to_source(error))?;
                Ok(())
            })();
            if let Err(error) = removed {
                warnings.push(format!(
                    "could not remove attachment workspace {}: {error:#}",
                    path.display()
                ));
            }
        }
        warnings
    }
}

#[derive(Debug, thiserror::Error)]
#[error("attachment filesystem cleanup was incomplete: {0}")]
pub struct AttachRollbackIncomplete(String);

#[derive(Debug, thiserror::Error)]
#[error("no project was attached; before retrying, inspect the primary checkout at {} or its original path {}", moved.display(), old.display())]
pub struct AttachPrimaryRecoveryRequired {
    moved: PathBuf,
    old: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("no project was attached; the original checkout is ready at {}", .0.display())]
pub struct AttachPrimaryRecovered(PathBuf);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingAttachMove {
    from: PathBuf,
    to: PathBuf,
    primary: super::DirectoryIdentity,
    source_parent: super::DirectoryIdentity,
    workspace: super::DirectoryIdentity,
    main_repo: PathBuf,
    repair: crate::git::AttachmentRepair,
}

impl PendingAttachMove {
    pub fn paths(&self) -> (&Path, &Path) {
        (&self.from, &self.to)
    }

    fn verify_moved_checkout(&self) -> Result<AnchoredDir> {
        let source = CheckoutSlot::new(&self.from)?;
        let target = CheckoutSlot::new(&self.to)?;
        target.parent.check_owner_only()?;
        anyhow::ensure!(
            source.parent.directory_identity()? == self.source_parent
                && target.parent.directory_identity()? == self.workspace,
            "attachment parent directory changed"
        );
        let directory = target.parent.child(&target.leaf)?;
        anyhow::ensure!(
            directory.directory_identity()? == self.primary,
            "primary checkout at the recovery path changed"
        );
        // Both names and the newly created containing directory precede the store commit.
        source.parent.sync()?;
        target.parent.sync()?;
        CheckoutSlot::new(target.parent.path())?.parent.sync()?;
        Ok(directory)
    }

    fn recovery_error(&self) -> AttachPrimaryRecoveryRequired {
        AttachPrimaryRecoveryRequired {
            moved: self.to.clone(),
            old: self.from.clone(),
        }
    }

    fn matches(&self, row: &super::Instance) -> bool {
        row.pending_attach_move.as_deref() == Some(self)
            && row.lifecycle_reservation_is_owned(
                super::LifecycleOperation::Attach,
                row.lifecycle_generation,
            )
            && Path::new(&row.project_path) == self.from
            && row.workspace_info.is_none()
            && row.worktree_info.as_ref().is_some_and(|info| {
                info.managed_by_aoe && canonical(Path::new(&info.main_repo_path)) == self.main_repo
            })
    }
}

/// Caller holds the session identity and lifecycle locks. Never replays the move.
fn recover_pending_move_locked(
    storage: &dyn super::SessionStore,
    id: &str,
    expected: Option<&PendingAttachMove>,
) -> Result<Option<PathBuf>> {
    let rows = storage.load()?;
    let Some(row) = rows.iter().find(|row| row.id == id) else {
        return Ok(None);
    };
    let Some(intent) = row.pending_attach_move.as_deref() else {
        return Ok(None);
    };
    let recovered = (|| -> Result<_> {
        anyhow::ensure!(
            intent.matches(row) && expected.is_none_or(|expected| expected == intent),
            "attachment recovery no longer owns the session"
        );
        let primary_at_source =
            verify_restore_target(&intent.from, &intent.from, Some(intent.primary)).is_ok();
        if primary_at_source {
            // The forward rename did not happen. Nothing on disk needs repair.
            storage
                .commit_attachment(&mut |rows, _| finish_pending_move(rows, id, intent, None))?;
            return Ok(None);
        }
        let checkout = intent.verify_moved_checkout()?;
        let path = intent.to.canonicalize()?;
        ensure_recovery_path_unclaimed(&rows, Some(id), &path)?;
        for profile in super::list_profiles()? {
            if profile != storage.storage().profile() {
                match super::Storage::open_unwatched(&profile).and_then(|store| store.load()) {
                    Ok(peers) => ensure_recovery_path_unclaimed(&peers, None, &path)?,
                    Err(error) => tracing::warn!(
                        target: "session.attach", %profile, %error,
                        "peer profile unreadable during recovery of the verified checkout"
                    ),
                }
            }
        }
        let git = GitWorktree::new(intent.main_repo.clone())?;
        git.recover_attachment_repair(&intent.to, &checkout, &intent.repair)?;
        let recorded = intent
            .to
            .to_str()
            .context("recovery checkout path is not UTF-8")?;
        storage.commit_attachment(&mut |rows, _| {
            verify_restore_target(&intent.to, &intent.to, Some(intent.primary))?;
            ensure_recovery_path_unclaimed(rows, Some(id), &path)?;
            finish_pending_move(rows, id, intent, Some(recorded))
        })?;
        Ok(Some(intent.to.clone()))
    })();
    recovered.with_context(|| intent.recovery_error())
}

fn ensure_recovery_path_unclaimed(
    rows: &[super::Instance],
    id: Option<&str>,
    path: &Path,
) -> Result<()> {
    for row in rows.iter().filter(|row| Some(row.id.as_str()) != id) {
        let paths = std::iter::once(row.project_path.as_str()).chain(
            row.all_repos()
                .iter()
                .map(|repo| repo.worktree_path.as_str()),
        );
        anyhow::ensure!(
            !paths.map(Path::new).any(|checkout| {
                checkout == path || checkout.canonicalize().is_ok_and(|found| found == path)
            }),
            "the recovery checkout is already used by another session"
        );
    }
    Ok(())
}

fn record_pending_move(
    storage: &dyn super::SessionStore,
    fresh: &super::Instance,
    intent: &PendingAttachMove,
) -> Result<u64> {
    let mut generation = fresh.lifecycle_generation;
    storage.commit_attachment(&mut |rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == fresh.id)
            .context(super::SessionGone)?;
        anyhow::ensure!(
            row.lifecycle_generation == fresh.lifecycle_generation
                && row.lifecycle_reservation.is_none()
                && row.project_path == fresh.project_path
                && row.workspace_info.is_none()
                && row.worktree_info == fresh.worktree_info
                && !conversation_cannot_follow(row)
                && diff_base_state(row) == diff_base_state(fresh),
            "session changed before recording the attachment move"
        );
        generation = row.try_acquire_lifecycle_reservation(
            super::LifecycleOperation::Attach,
            super::Instance::LIFECYCLE_RESERVATION_TTL,
            Timestamp::now(),
        )?;
        row.pending_attach_move = Some(Box::new(intent.clone()));
        Ok(())
    })?;
    Ok(generation)
}

fn finish_pending_move(
    rows: &mut [super::Instance],
    id: &str,
    intent: &PendingAttachMove,
    recovered_path: Option<&str>,
) -> Result<()> {
    let row = rows
        .iter_mut()
        .find(|row| row.id == id)
        .context(super::SessionGone)?;
    anyhow::ensure!(
        intent.matches(row),
        "attachment recovery no longer owns the session"
    );
    if let Some(path) = recovered_path {
        row.project_path = path.to_owned();
        row.status = super::Status::Stopped;
    }
    row.pending_attach_move = None;
    row.lifecycle_reservation = None;
    Ok(())
}

fn portable_refusal(
    storage: &dyn super::SessionStore,
    id: &str,
    intent: &PendingAttachMove,
    error: anyhow::Error,
) -> anyhow::Error {
    match recover_pending_move_locked(storage, id, Some(intent)) {
        Ok(Some(path)) => error.context(AttachPrimaryRecovered(path)),
        Ok(None) => match verify_restore_target(&intent.from, &intent.from, Some(intent.primary)) {
            Ok(()) => error.context(AttachRefusedWithRetainedPaths),
            Err(recovery) => error
                .context(format!("{recovery:#}"))
                .context(intent.recovery_error()),
        },
        Err(recovery) => error
            .context(format!("attachment recovery remains pending: {recovery:#}"))
            .context(intent.recovery_error()),
    }
}

/// Drop the selected session without interpreting either checkout path as a cleanup target.
pub fn abandon_pending_move(
    storage: &dyn super::SessionStore,
    selected: &super::Instance,
) -> Result<super::Instance> {
    let _identity = super::storage::acquire_session_identity_lock()?;
    let _title = super::acquire_session_title_lock(&selected.id)?;
    let _lifecycle = storage
        .storage()
        .acquire_instance_lifecycle_lock(&selected.id)?;
    storage.update(|rows, _| {
        let index = rows
            .iter()
            .position(|row| row.id == selected.id)
            .context(super::SessionGone)?;
        let row = &rows[index];
        anyhow::ensure!(
            row.lifecycle_reservation_is_owned(
                super::LifecycleOperation::Attach,
                selected.lifecycle_generation
            ) && row.project_path == selected.project_path
                && row.pending_attach_move.is_some()
                && row.pending_attach_move == selected.pending_attach_move,
            super::LifecycleReservationError::Superseded
        );
        let mut removed = rows.remove(index);
        removed.source_profile = storage.storage().profile().to_owned();
        Ok(removed)
    })
}

pub fn recover_pending_move(storage: &dyn super::SessionStore, id: &str) -> Result<()> {
    let _identity = super::storage::acquire_session_identity_lock()?;
    let _lifecycle = storage.storage().acquire_instance_lifecycle_lock(id)?;
    recover_pending_move_locked(storage, id, None)?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("attachment rolled back; no project was attached")]
pub struct AttachRolledBack;

#[derive(Debug, thiserror::Error)]
#[error("no project was attached; reserved paths were retained")]
pub struct AttachRefusedWithRetainedPaths;

#[derive(Debug, thiserror::Error)]
#[error("attachment refused during revalidation; no project was attached")]
pub struct AttachReplanRefused;

/// The move of the session's own worktree failed, not a step before or after it.
#[derive(Debug, thiserror::Error)]
#[error("the session's worktree could not be moved")]
pub struct AttachMoveFailed;

/// The attach failed, but a sandbox container was already lost.
#[derive(Debug, thiserror::Error)]
pub enum PinnedContainerRemoved {
    #[error(
        "The sandbox container this session was using on {0} has been removed, with the files the \
         session wrote outside its mounted folders"
    )]
    Container(&'static str),
    #[error("{}", super::worktree_edit::RECORDED_ASIDE_REMOVED_NOTICE)]
    Aside,
}

fn rollback_error(error: anyhow::Error, warnings: Vec<String>, confirm: bool) -> anyhow::Error {
    if !warnings.is_empty() {
        error.context(AttachRollbackIncomplete(warnings.join("; ")))
    } else if confirm && !error.is::<AttachRollbackIncomplete>() {
        error.context(AttachRolledBack)
    } else {
        error
    }
}

/// A created worktree that has not been recorded on the session yet.
///
/// Holds what [`Self::rollback`] needs, so a caller whose persist fails can
/// attempt filesystem cleanup and report every failed inverse operation.
pub struct PreparedAttach {
    pub outcome: AttachOutcome,
    undo: Undo,
}

impl PreparedAttach {
    /// Attempt each inverse filesystem operation, returning cleanup warnings.
    ///
    /// For the caller whose own persist failed: without this, a session record
    /// could still name the old `project_path` while the worktree has already
    /// moved into the workspace.
    pub fn rollback(&self) -> Vec<String> {
        let mut warnings = self.undo.run();
        if self.undo.retain_paths {
            warnings.extend(self.undo.retained_paths());
        }
        warnings
    }
}

/// Attach `repo_path` to the session identified by `session_id`.
///
/// Creates the worktree first, then persists. A precommit failure attempts
/// filesystem cleanup and reports any partial effects that remain.
pub fn attach(
    storage: &Storage,
    profile: &str,
    session_id: &str,
    repo_path: &Path,
    on_existing: ExistingBranch,
) -> Result<AttachOutcome> {
    let instances = storage.load()?;
    let instance = instances
        .iter()
        .find(|i| i.id == session_id)
        .with_context(|| format!("session not found: {session_id}"))?;

    let plan = plan(instance, profile, repo_path, on_existing)?;
    attach_planned(storage, session_id, instance, plan, None, false)
}

/// Revalidate and persist an attachment under identity then lifecycle exclusion.
/// Caller must quiesce any runtime whose worktree or mount set changes and pass
/// `quiesced.lifecycle_generation` here: that Stop was committed by this
/// conversion, so `fresh` is allowed to carry it, and nothing else. A rejected
/// precommit attempts filesystem cleanup. A committed adoption failure does not.
#[derive(Debug, thiserror::Error)]
#[error("project attachment metadata could not be persisted")]
pub struct AttachPersistFailed;

#[derive(Debug, thiserror::Error)]
#[error("could not confirm attachment metadata; filesystem effects were not rolled back")]
pub struct AttachMetadataUnconfirmed;

type DiffBaseState<'a> = (Option<&'a str>, u64, Vec<(&'a str, Option<&'a str>, u64)>);

/// The diff-base override and generation of the session and each workspace repo.
fn diff_base_state(inst: &super::Instance) -> DiffBaseState<'_> {
    let repos = inst.workspace_info.iter().flat_map(|w| &w.repos);
    (
        inst.base_branch_override.as_deref(),
        inst.diff_base_generation,
        repos
            .map(|r| {
                (
                    r.name.as_str(),
                    r.base_branch_override.as_deref(),
                    r.diff_base_generation,
                )
            })
            .collect(),
    )
}

pub fn attach_planned(
    storage: &dyn super::SessionStore,
    session_id: &str,
    instance: &super::Instance,
    plan: AttachPlan,
    owned_generation: Option<u64>,
    remove_container: bool,
) -> Result<AttachOutcome> {
    let _identity = super::storage::acquire_session_identity_lock()?;
    let _lifecycle = storage
        .storage()
        .acquire_instance_lifecycle_lock(session_id)?;
    let mut fresh = storage
        .load()?
        .into_iter()
        .find(|row| row.id == session_id)
        .with_context(|| format!("session not found: {session_id}"))?;
    // A pin the user agreed to leave behind is dropped from the caller's row, not yet from disk.
    fresh.sandbox_pin.clone_from(&instance.sandbox_pin);
    anyhow::ensure!(
        fresh.lifecycle_reservation.is_none()
            && fresh.project_path == instance.project_path
            && fresh.lifecycle_generation
                == owned_generation.unwrap_or(instance.lifecycle_generation),
        "session changed while preparing project attachment"
    );
    let refreshed = self::plan(
        &fresh,
        storage.storage().profile(),
        &plan.added_main_repo,
        plan.on_existing,
    )
    .context(AttachReplanRefused)?;
    anyhow::ensure!(
        refreshed.moves_session == plan.moves_session
            && refreshed.added_worktree == plan.added_worktree
            && refreshed.added_branch.branch == plan.added_branch.branch,
        "attachment target changed while preparing project attachment"
    );
    // A publication that has not been drained yet would be flushed after the
    // move with the stale cwd, re-qualifying the old directory after the
    // commit. Flush it first so the durable recheck sees the row as it will
    // stand at the commit.
    if refreshed.moves_session {
        match fresh.flush_published_conversation(storage) {
            Some(crate::session::SidWrite::Applied) | None => {}
            // The flush read this row's own publication and the owner keeps the
            // sid, so the refusal is final: no publication of ours is waiting.
            // (What the poller still has queued is invisible here: the callers
            // hand `attach_planned` an instance loaded from disk, which carries
            // no poller.)
            Some(crate::session::SidWrite::OwnershipConflict) => {
                tracing::debug!(
                    target: "session.attach",
                    instance = %instance.id,
                    "converting with a sid another row owns",
                );
            }
            Some(outcome) => anyhow::bail!(
                "'{}' has an undrained conversation publication ({outcome:?}); drain it or \
                 clear the resume target before converting",
                fresh.title
            ),
        }
    }
    if remove_container {
        // Only now: a refusal above keeps the container.
        set_aside_sandbox_container(storage, &fresh, true).context(AttachReplanRefused)?;
    }
    let id = session_id;
    let mut pending = None;
    let mut generation = fresh.lifecycle_generation;
    let prepared = match execute_with_intent(&fresh, refreshed, |intent| {
        pending = Some(intent);
        generation = record_pending_move(storage, &fresh, pending.as_ref().expect("pending move"))?;
        Ok(())
    }) {
        Ok(prepared) => prepared,
        Err(error) => {
            return Err(match &pending {
                Some(intent) => portable_refusal(storage, id, intent, error),
                None => error,
            });
        }
    };
    let mut workspace = Some(prepared.outcome.workspace_info.clone());
    let mut moved_to = prepared.outcome.moved_to.clone();
    let mut staged = false;
    #[cfg(any(test, debug_assertions))]
    let failed_write = FAIL_PORTABLE_ATTACHMENT_COMMIT
        .replace(false)
        .then(|| storage.storage().fail_writes_for_test());
    let persisted = storage.commit_attachment(&mut |instances, _groups| {
        let inst = instances
            .iter_mut()
            .find(|i| i.id == id)
            .with_context(|| format!("session not found: {id}"))?;
        anyhow::ensure!(
            moved_to.is_none() || !conversation_cannot_follow(inst),
            "'{}' now resumes a conversation bound to its current working directory; \
             conversion cannot be committed",
            inst.title
        );
        // `set-base` takes neither lock; installing the workspace built from
        // `fresh` would revert a newer base and re-arm a consumed token.
        anyhow::ensure!(
            diff_base_state(inst) == diff_base_state(&fresh),
            "diff base changed while preparing project attachment"
        );
        if let Some(intent) = &pending {
            verify_restore_target(&intent.to, &intent.to, Some(intent.primary))?;
            anyhow::ensure!(
                inst.lifecycle_generation == generation && intent.matches(inst),
                "attachment move no longer owns the session"
            );
            inst.pending_attach_move = None;
            inst.lifecycle_reservation = None;
        }
        inst.workspace_info = workspace.take();
        if let Some(new_project_path) = moved_to.take() {
            inst.project_path = new_project_path;
            inst.worktree_info = None;
        }
        staged = true;
        Ok(())
    });

    #[cfg(any(test, debug_assertions))]
    let _failed_write = failed_write.filter(|_| !RECOVERY_CAN_WRITE.replace(false));

    if let Err(e) = persisted {
        let e = if let Some((_, path, _, _)) = &prepared.undo.moved_primary {
            e.context(format!("primary checkout was moved to {}", path.display()))
        } else {
            e
        };
        if e.is::<super::SessionCommitApplied>() {
            return Err(e).context("attached project metadata is durable, but canonical publication failed; filesystem effects were not rolled back");
        }
        if e.is::<super::NativeStoreUnavailable>() {
            return Err(e).context("could not verify session placement for attachment rollback");
        }
        if staged {
            // Bypass the runtime cache, not the bound store or the lifecycle lock.
            let unchanged = match storage.storage().load_complete_with_groups() {
                Ok((rows, _)) => rows.iter().any(|row| {
                    row.id == id
                        && row.lifecycle_generation == generation
                        && match &pending {
                            Some(intent) => intent.matches(row),
                            None => row.lifecycle_reservation.is_none(),
                        }
                        && row.project_path == fresh.project_path
                        && row.worktree_info == fresh.worktree_info
                        && row.all_repos() == fresh.all_repos()
                        && row.workspace_info.as_ref().map(|ws| &ws.workspace_dir)
                            == fresh.workspace_info.as_ref().map(|ws| &ws.workspace_dir)
                }),
                Err(read_error) => {
                    tracing::warn!(target: "session.attach", session = %id,
                        error = %format_args!("{read_error:#}"), "could not verify session placement after attachment write failed");
                    false
                }
            };
            if !unchanged {
                return Err(e).context(AttachMetadataUnconfirmed);
            }
        }
        let rejected = match &pending {
            Some(intent) => portable_refusal(storage, id, intent, e),
            None => prepared.undo.rejection(e, true),
        };
        return Err(rejected).context(AttachPersistFailed).with_context(|| {
            format!(
                "could not record the attached repo; its checkout was prepared at {}",
                prepared.outcome.repo.worktree_path
            )
        });
    }

    Ok(prepared.outcome)
}

/// Whether an attach has to stop the session before it can land.
///
/// Only the shape that leaves the session exactly where it is, in a container
/// whose mount set does not change, needs nothing stopped: the new worktree just
/// appears inside the directory the agent is already working in.
pub fn needs_restart(plan: &AttachPlan, is_sandboxed: bool) -> bool {
    // A sandboxed session always does: the container's mounts are baked in at creation, and
    // `compute_workspace_volume_paths` mounts the workspace dir plus each main repo individually,
    // so a repo from elsewhere on disk adds a mount even when nothing moves.
    plan.moves_session || is_sandboxed
}

/// Resources stopped by conversion and restored when it completes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Quiesced {
    /// The structured worker was stopped; its restart marker is committed after the move.
    pub worker_was_running: bool,
    /// Generation of the stopped worker, so the restart marker written after
    /// the move authorizes only that runner's respawn.
    pub worker_generation: u64,
    /// The tmux session was killed, so the pane has to be recreated. Recreated
    /// rather than left alone because the pane's shell (and the agent in it) was
    /// launched in the directory the conversion moves.
    pub pane_was_live: bool,
    /// Lifecycle generation committed by this conversion's own pane stop.
    /// `None` when no pane was stopped; never inferred from a later reload.
    pub lifecycle_generation: Option<u64>,
    pub original_identity: Option<super::DirectoryIdentity>,
    /// The session's container was set aside, to come back if the attach fails.
    pub container_aside: bool,
}

/// Stop everything holding the session's current working directory.
///
/// Order is load-bearing. The worker and the pane come down first, because
/// removing a container out from under a live agent kills it mid-turn; the
/// container comes down last, because its bind mount is what makes `rename(2)`
/// on the worktree fail `EBUSY`.
///
/// [`resume_after_conversion`] writes the restart marker only after the new path
/// is durable, so the reconciler cannot respawn the worker in the old directory.
///
/// BLOCKING: kills a tmux session and shells out to the container runtime.
pub fn quiesce_for_conversion(
    storage: &dyn super::SessionStore,
    instance: &super::Instance,
    original_identity: Option<super::DirectoryIdentity>,
    remove_container: bool,
) -> Result<Quiesced> {
    let path = Path::new(&instance.project_path);
    verify_restore_target(path, path, original_identity)?;
    let mut quiesced = Quiesced {
        original_identity,
        ..Quiesced::default()
    };

    // The worker registry only exists in a build with the structured view, and
    // without it there is no ACP worker to stop.
    match crate::process::worker_registry::load(&instance.id) {
        Ok(Some(record)) => {
            if let Err(error) = crate::process::worker_registry::delete(&instance.id) {
                tracing::warn!(target: "session.attach", session = %instance.id, %error, "quiesce: worker record delete failed");
            }
            crate::process::worker::terminate_process_group(record.pid);
            quiesced.worker_was_running = true;
            quiesced.worker_generation = record.generation;
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(target: "session.attach", session = %instance.id, %error, "quiesce: worker record load failed");
        }
    }

    if instance.tmux_session().is_ok_and(|s| s.exists()) {
        let generation = instance.kill_clean_in(storage).with_context(|| {
            format!(
                "could not stop '{}' before moving it into a workspace",
                instance.title
            )
        })?;
        quiesced.lifecycle_generation = Some(generation);
        quiesced.pane_was_live = true;
    }

    if remove_container {
        // `attach_planned` removes it, once it has checked the attach again.
        super::worktree_edit::stop_sandbox_container(
            &instance.id,
            instance.is_sandboxed(),
            instance.sandbox_pin.as_ref(),
        )?;
    } else {
        quiesced.container_aside = set_aside_sandbox_container(storage, instance, false)?;
    }
    Ok(quiesced)
}

/// Start the session again, in whatever directory it now has.
///
/// Reads the instance back from disk rather than taking one from the caller: by
/// this point the persist has moved `project_path`, and the start cascade has to
/// use the new one. Report restart failures separately from non-fatal warnings.
pub fn resume_after_conversion(
    storage: &dyn super::SessionStore,
    session_id: &str,
    quiesced: Quiesced,
    original_path: Option<&Path>,
) -> (Vec<String>, Option<String>) {
    let mut warnings = Vec::new();
    let mut failure = None;
    let load = || {
        let rows = storage.load().ok()?;
        rows.into_iter().find(|row| row.id == session_id)
    };

    if original_path.is_none() && load().is_some_and(|row| row.is_sandboxed()) {
        // One that an earlier launch set aside has outdated mounts now too.
        let mut container = crate::containers::DockerContainer::from_session_id(session_id);
        if let Err(error) = container.retire() {
            warnings.push(format!(
                "the outdated sandbox container could not be put out of use ({error})"
            ));
        }
    } else if quiesced.container_aside {
        // Its mounts are valid only while the session is still where it was.
        let unmoved = original_path.is_some_and(|path| {
            load().is_some_and(|row| {
                let current = Path::new(&row.project_path);
                verify_restore_target(current, path, quiesced.original_identity).is_ok()
            })
        });
        if unmoved {
            let container = crate::containers::DockerContainer::from_session_id(session_id);
            if let Err(error) = container.restore_after_failed_change() {
                warnings.push(format!(
                    "the sandbox container could not be taken back ({error})"
                ));
            }
        }
    }

    if quiesced.pane_was_live || original_path.is_some() && quiesced.worker_was_running {
        match load() {
            Some(instance) => {
                if let Some(path) = original_path {
                    if let Err(error) = verify_restore_target(
                        Path::new(&instance.project_path),
                        path,
                        quiesced.original_identity,
                    ) {
                        return (warnings, Some(format!("{error:#}")));
                    }
                }
                if !quiesced.pane_was_live {
                    crate::process::worker_registry::mark_restart_pending(
                        session_id,
                        quiesced.worker_generation,
                    );
                    return (warnings, None);
                }
                let before = instance.clone();
                let mut after = instance;
                let outcome = {
                    let _scope = super::recovery::HookTimeoutScope::new(
                        super::recovery::recovery_hook_timeout(),
                    );
                    after.orchestrate_resume_launch_in(
                        storage,
                        None,
                        false,
                        super::ResumeLaunchOptions {
                            resume_policy: super::ResumeAttemptPolicy::HonorAutoResumeSetting,
                            restart: true,
                            old_container: crate::session::OldContainer::Keep,
                            conversation_carry: None,
                        },
                    )
                };
                match outcome {
                    Ok(outcome) => {
                        failure = match outcome {
                            super::StartOutcome::Indeterminate { cause } => Some(format!(
                                "the session's restart in its new directory is unconfirmed: {}",
                                cause.message()
                            )),
                            super::StartOutcome::ResumeFailed { .. } => Some(
                                "the pane stopped during resume; the conversation was preserved"
                                    .into(),
                            ),
                            _ => None,
                        };
                        let id = session_id.to_string();
                        // Preserve a concurrent peer edit while merging the restart result.
                        if let Err(e) = storage.update(|instances, _groups| {
                            if let Some(slot) = instances.iter_mut().find(|i| i.id == id) {
                                slot.merge_post_restart_with_baseline(&before, &after);
                            }
                            Ok(())
                        }) {
                            warnings.push(format!(
                                "the session's restart state could not be recorded ({e:#})"
                            ));
                        }
                    }
                    Err(e) => {
                        failure = Some(format!(
                            "the session could not be started again in its new directory ({e}); \
                             start it from the session list"
                        ));
                    }
                }
            }
            None => {
                failure = Some("the session disappeared before it could be started again".into())
            }
        }
    }

    if quiesced.worker_was_running {
        crate::process::worker_registry::mark_restart_pending(
            session_id,
            quiesced.worker_generation,
        );
    }

    (warnings, failure)
}

pub fn verify_restore_target(
    current: &Path,
    original: &Path,
    identity: Option<super::DirectoryIdentity>,
) -> Result<()> {
    anyhow::ensure!(
        current == original
            && identity.is_some_and(|expected| {
                AnchoredDir::open_traversal(current)
                    .and_then(|directory| directory.directory_identity())
                    .is_ok_and(|actual| actual == expected)
            }),
        "could not verify the original checkout at {}; the agent was not restarted",
        original.display()
    );
    Ok(())
}

/// Set a sandbox session's container aside so its next start creates one that mounts the new
/// repo: mounts are fixed at creation. It stays until that one runs, and comes back when the
/// attach fails ([`resume_after_conversion`]). Clearing the create-time pins lets the workdir
/// and container id be re-derived. `true` when there was a container. With `remove`, it is
/// deleted instead.
///
/// The caller must have stopped any worker running inside the container first.
fn set_aside_sandbox_container(
    storage: &dyn super::SessionStore,
    instance: &super::Instance,
    remove: bool,
) -> Result<bool> {
    if !instance.is_sandboxed() {
        return Ok(false);
    }
    let session_id = instance.id.as_str();
    let mut container = crate::containers::DockerContainer::from_session_id(session_id);
    // First, so a failure there leaves nothing to put back here.
    let elsewhere = super::worktree_edit::pinned_elsewhere(instance.sandbox_pin.as_ref());
    // Which runtime deleted a container, for a failure after that.
    let mut removed_from = None;
    if let Some(pin) = &elsewhere {
        let route = &pin.runtime;
        route.exists_under_any_name(&container.name)?;
        route.stop_container_elsewhere(
            &pin.container_id,
            std::time::Instant::now() + crate::containers::RECORDED_STOP_BUDGET,
        )?;
        let mut aside_removed = false;
        let released = route.release_stopped_slot(
            &container.name,
            &pin.container_id,
            true,
            remove,
            &mut aside_removed,
        );
        let released = if aside_removed {
            released.context(PinnedContainerRemoved::Aside)?
        } else {
            released?
        };
        if released {
            super::worktree_edit::forget_deleted_pin(storage, session_id, &pin.container_id);
            // Not `place()`: an endpoint can be a path on this host.
            removed_from = Some(route.kind.binary());
        }
    }
    let set_aside = (|| -> Result<bool> {
        if container.is_running()? {
            container.stop()?;
        }
        let mut removed = false;
        let set_aside = container.set_aside_for_new_mounts(remove, &mut removed);
        if removed {
            removed_from.get_or_insert(container.runtime().display_name());
        }
        if let (true, None, Some(pin)) = (remove, &elsewhere, &instance.sandbox_pin) {
            if set_aside.is_ok()
                || super::worktree_edit::confirmed_gone(&container, &pin.container_id)
            {
                super::worktree_edit::forget_deleted_pin(storage, session_id, &pin.container_id);
                removed_from = Some(pin.runtime.kind.binary());
            }
        }
        let set_aside = set_aside?;
        let id = session_id.to_string();
        let cleared = storage.update(|instances, _groups| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                if let Some(sandbox) = inst.sandbox_info.as_mut() {
                    sandbox.container_id = None;
                    sandbox.container_workdir = None;
                }
            }
            Ok(())
        });
        if let Err(error) = cleared {
            if set_aside {
                container.restore_after_failed_change()?;
            }
            return Err(error.context("could not record that the sandbox container is outdated"));
        }
        Ok(set_aside)
    })();
    set_aside.map_err(|error| match removed_from {
        Some(place) => error.context(PinnedContainerRemoved::Container(place)),
        None => error,
    })
}

#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::*;
    use crate::session::{Instance, WorktreeInfo};

    pub(super) fn git_in(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repo with one commit, so branches and worktrees can be created.
    pub(super) fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).expect("create repo dir");
        git_in(path, &["init", "-q"]);
        git_in(path, &["config", "user.email", "test@example.com"]);
        git_in(path, &["config", "user.name", "Test"]);
        std::fs::write(path.join("README.md"), "x").expect("seed file");
        git_in(path, &["add", "."]);
        git_in(path, &["commit", "-qm", "init"]);
    }

    pub(super) struct PortablePlacement;

    impl PortablePlacement {
        pub(super) fn new() -> Self {
            CHECKOUT_RENAME_ERROR.set(Some(libc::EINVAL));
            Self
        }
    }

    impl Drop for PortablePlacement {
        fn drop(&mut self) {
            CHECKOUT_RENAME_ERROR.set(None);
        }
    }

    /// On this thread, place checkouts portably and fail the next attachment commit, so that
    /// neither the commit nor the recovery of the moved checkout can be stored.
    pub fn fail_next_portable_attachment_commit() {
        CHECKOUT_RENAME_ERROR.set(Some(libc::EINVAL));
        FAIL_PORTABLE_ATTACHMENT_COMMIT.set(true);
    }

    /// As [`fail_next_portable_attachment_commit`], but the recovery of the moved checkout is
    /// stored.
    pub fn fail_only_next_portable_attachment_commit() {
        fail_next_portable_attachment_commit();
        RECOVERY_CAN_WRITE.set(true);
    }

    /// A saved session whose pending attachment finds neither of its two paths as it left them.
    pub fn prepare_unverifiable_attachment(root: &Path) -> Instance {
        let _fallback = PortablePlacement::new();
        let profile = "default";
        let primary = root.join("primary");
        let incoming = root.join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        let old = root.join("original");
        let git = GitWorktree::new(primary.clone()).unwrap();
        git.create_worktree("feature", &old, true, None).unwrap();
        std::fs::write(old.join("work"), "keep").unwrap();
        let mut row = Instance::new("Feature", old.to_str().unwrap());
        row.worktree_info = Some(WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: primary.to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        let store = Storage::new_unwatched(profile).unwrap();
        store
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let plan = plan(&row, profile, &incoming, ExistingBranch::Refuse).unwrap();
        FAIL_PORTABLE_ATTACHMENT_COMMIT.set(true);
        assert!(attach_planned(&store, &row.id, &row, plan, None, false)
            .unwrap_err()
            .is::<AttachPrimaryRecoveryRequired>());
        let mut saved = store.load().unwrap().remove(0);
        saved.source_profile = profile.into();
        let intent = saved.pending_attach_move.as_deref().unwrap();
        std::fs::rename(&intent.to, root.join("manually-moved")).unwrap();
        std::fs::create_dir(&old).unwrap();
        assert!(recover_pending_move(&store, &row.id).is_err());
        saved
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{git_in, init_repo, PortablePlacement};
    use super::*;
    use crate::session::{Instance, Status, WorkspaceInfo, WorkspaceRepo, WorktreeInfo};

    /// A new repo needs new mounts, so the container is set aside. A failed attach gives it back.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_attach_keeps_the_container_until_a_new_one_runs() {
        use crate::containers::DockerContainer;
        use crate::session::test_support::{container_file_names, container_files_runtime};
        // (the container before, whether the user agreed to remove it, whether the attach
        // succeeds, the container after).
        for (before, remove, attached, after) in [
            ("", false, true, Some("moved-")),
            ("", false, false, Some("")),
            ("tool-0-", false, true, Some("moved-")),
            ("tool-0-", false, false, Some("tool-0-")),
            ("", true, true, None),
            // Refused before the removal, so the container is still there.
            ("", true, false, Some("")),
        ] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let root = tempfile::tempdir().unwrap();
            let (_path, containers) = container_files_runtime(root.path(), ":");
            let project = root.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = Instance::new("Attach", project.to_str().unwrap());
            let name = DockerContainer::generate_name(&instance.id);
            instance.sandbox_info = Some(
                serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "fixture", "container_name": name,
                }))
                .unwrap(),
            );
            let running = before.is_empty().to_string();
            std::fs::write(containers.join(format!("{before}{name}")), running).unwrap();
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let identity = AnchoredDir::open_traversal(&project)
                .and_then(|directory| directory.directory_identity())
                .unwrap();

            let quiesced =
                quiesce_for_conversion(&storage, &instance, Some(identity), remove).unwrap();
            assert_eq!(quiesced.container_aside, before.is_empty() && !remove);
            if remove && attached {
                set_aside_sandbox_container(&storage, &instance, true).unwrap();
            }
            let original = (!attached).then_some(project.as_path());
            let (warnings, failure) =
                resume_after_conversion(&storage, &instance.id, quiesced, original);
            assert_eq!((warnings, failure), (Vec::new(), None));
            assert_eq!(
                container_file_names(&containers),
                Vec::from_iter(after.map(|after| format!("{after}{name}"))),
                "{before} remove={remove} attached={attached}"
            );
        }
    }

    /// The pinned container is deleted, then the configured runtime refuses its own removal.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_later_refusal_still_forgets_the_deleted_pinned_container() {
        use crate::session::test_support::{container_file_names, container_files_runtime};
        let _app = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let (_, pinned) = container_files_runtime(&root.path().join("pinned"), ":");
        let (_path, containers) = container_files_runtime(root.path(), "exit 1");
        let mut row = Instance::new("Attach", "/tmp/p");
        let name = crate::containers::DockerContainer::generate_name(&row.id);
        std::fs::write(pinned.join(&name), "false").unwrap();
        std::fs::write(containers.join(&name), "false").unwrap();
        row.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "fixture", "container_name": name,
            }))
            .unwrap(),
        );
        let (mut pin, _) =
            crate::session::test_support::fake_sandbox_pin(root.path(), &name, 0, "");
        pin.runtime.program = root.path().join("pinned/runtime-bin/docker");
        row.sandbox_pin = Some(pin);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();

        let error = set_aside_sandbox_container(&storage, &row, true).unwrap_err();
        // The survivor must not hide what was lost.
        assert!(error.is::<PinnedContainerRemoved>(), "{error:#}");
        assert!(container_file_names(&pinned).is_empty());
        assert_eq!(container_file_names(&containers), [name.as_str()]);
        assert_eq!(storage.load().unwrap()[0].sandbox_pin, None);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn failed_retired_cleanup_preserves_configured_container_loss_for_attach() -> anyhow::Result<()>
    {
        use crate::session::test_support::{container_file_names, container_files_runtime};
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })?;
        let root = tempfile::tempdir()?;
        let mut row = Instance::new("Attach", root.path().to_str().unwrap());
        let name = crate::containers::DockerContainer::generate_name(&row.id);
        let retired = format!("moved-{name}");
        let (_runtime, containers) = container_files_runtime(
            root.path(),
            &format!(
                r#"if [ "$target" = '{retired}' ]; then printf 'Could not remove %s/%s\n' "$PWD" "$target" >&2; exit 1; fi"#
            ),
        );
        std::fs::write(containers.join(&name), "false")?;
        std::fs::write(containers.join(&retired), "false")?;
        row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "fixture", "container_name": name,
        }))?);
        let storage = crate::session::Storage::new_unwatched("default")?;

        let error = set_aside_sandbox_container(&storage, &row, true).unwrap_err();
        let notice = error
            .downcast_ref::<PinnedContainerRemoved>()
            .expect("confirmed loss");
        assert!(notice.to_string().contains("outside its mounted folders"));
        assert!(!notice.to_string().contains('/'));
        assert_eq!(container_file_names(&containers), [retired.as_str()]);
        Ok(())
    }

    fn workspace_instance() -> Instance {
        let mut inst = Instance::new("WS", "/tmp/ws");
        inst.workspace_info = Some(WorkspaceInfo {
            branch: "feature/abc".to_string(),
            workspace_dir: "/tmp/ws".to_string(),
            repos: vec![WorkspaceRepo {
                name: "backend".to_string(),
                source_path: "/tmp/src/backend".to_string(),
                branch: "feature/abc".to_string(),
                worktree_path: "/tmp/ws/backend".to_string(),
                main_repo_path: "/tmp/src/backend".to_string(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: Timestamp::now(),
            cleanup_on_delete: true,
        });
        inst
    }

    /// The lifecycle refusals live at the shared choke point, so the CLI and the
    /// REST endpoint cannot attach into a window the pickers already refuse.
    /// `Deleting` is the one with teeth: the deletion pass has already read the
    /// repo list, so a worktree created here is orphaned with its record about
    /// to be dropped. The path is not a repo either, which is the point: each
    /// refusal has to win over the not-a-git-repo error so the user is told the
    /// real reason. A scratch session is refused for the same reason it has no
    /// repo to sit beside: its cwd is a throwaway directory under the app dir
    /// that deletion drops whole.
    #[test]

    fn plan_refuses_states_that_are_never_attachable() {
        use super::super::Status;
        type Setup = fn(&mut Instance);
        // Each refusal must win over the not-a-git-repo error; a Running session reaches it.
        let cases: [(Setup, &str); 6] = [
            (|i| i.scratch = true, "scratch session"),
            (
                |i| i.status = Status::Creating,
                "being created or is being deleted",
            ),
            (
                |i| i.status = Status::Deleting,
                "being created or is being deleted",
            ),
            (|i| i.trashed_at = Some(Timestamp::now()), "in the trash"),
            (|i| i.archived_at = Some(Timestamp::now()), "archived"),
            (|i| i.status = Status::Running, "not a git repository"),
        ];
        for (setup, want) in cases {
            let mut inst = Instance::new("Attach", "/tmp/attach");
            setup(&mut inst);
            let Err(err) = plan(
                &inst,
                "default",
                Path::new("/tmp/definitely-not-a-repo"),
                ExistingBranch::Refuse,
            ) else {
                panic!("{want}: must be refused");
            };
            let msg = format!("{err:#}");
            assert!(msg.contains(want), "{want}: {msg}");
        }
    }

    /// An isolated app dir plus an empty profile, so the config and base-branch
    /// lookups `plan` does resolve against test state rather than the developer's.
    fn isolated_profile(temp: &Path, name: &str) -> crate::session::test_support::AppDirGuard {
        let guard = crate::session::test_support::isolate_app_dir_at(temp);
        crate::session::create_profile(name).expect("profile");
        guard
    }

    /// A session that is already a workspace gains the new repo inside the
    /// workspace it has. Nothing moves, which is the one shape that needs no
    /// stop-and-start, so `moves_session` has to stay false and the recorded
    /// `project_path` has to be left for the caller to keep.
    #[test]
    #[serial_test::serial]
    fn appending_to_an_existing_workspace_moves_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-append");

        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        let workspace = temp.path().join("ws");
        init_repo(&backend);
        init_repo(&frontend);
        std::fs::create_dir_all(&workspace).unwrap();
        let backend_wt = workspace.join("backend");
        git_in(
            &backend,
            &[
                "worktree",
                "add",
                "-b",
                "featx",
                backend_wt.to_str().unwrap(),
            ],
        );

        let mut inst = Instance::new("Workspace", workspace.to_str().unwrap());
        inst.workspace_info = Some(WorkspaceInfo {
            branch: "featx".to_string(),
            workspace_dir: workspace.to_string_lossy().to_string(),
            repos: vec![WorkspaceRepo {
                name: "backend".to_string(),
                source_path: backend.to_string_lossy().to_string(),
                branch: "featx".to_string(),
                worktree_path: backend_wt.to_string_lossy().to_string(),
                main_repo_path: backend.to_string_lossy().to_string(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: Timestamp::now(),
            cleanup_on_delete: true,
        });
        // A single-repo workspace with a bound conversation still appends: its
        // cwd is already the workspace dir, so the conversation stays resumable.
        inst.agent_session_id = Some("conversation".to_string());
        inst.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: "conversation".into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: workspace.clone(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        assert!(conversation_cannot_follow(&inst));

        let plan = plan(&inst, "attach-append", &frontend, ExistingBranch::Refuse)
            .expect("attaching to a workspace session must be accepted");
        assert!(
            !plan.moves_session,
            "an existing workspace is not moved, so nothing has to be stopped"
        );
        assert_eq!(plan.workspace_dir(), workspace);

        let storage = Storage::open_unwatched("attach-append").unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let identity = super::super::storage::acquire_session_identity_lock().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let outcome = attach_planned(&storage, &inst.id, &inst, plan, None, false);
            done_tx.send(()).unwrap();
            outcome
        });
        ready_rx.recv().unwrap();
        let premature = done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        let created_during_cleanup = workspace.join("frontend").exists();
        drop(identity);
        let outcome = worker
            .join()
            .unwrap()
            .expect("the worktree must be created");
        assert!(
            !premature && !created_during_cleanup,
            "attach must not create references during cleanup exclusion"
        );
        assert!(outcome.moved_to.is_none());
        assert!(workspace.join("frontend/.git").exists());
        assert!(
            backend_wt.join(".git").exists(),
            "the repo the session already had must be untouched"
        );
        assert_eq!(
            outcome
                .workspace_info
                .repos
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["backend", "frontend"]
        );
        let third = temp.path().join("src/third");
        init_repo(&third);
        let storage = Storage::open_unwatched("attach-append").unwrap();
        let current = storage.load().unwrap().pop().unwrap();
        let pending =
            super::plan(&current, "attach-append", &third, ExistingBranch::Refuse).unwrap();
        storage
            .update(|rows, _| {
                rows[0].trashed_at = Some(Timestamp::now());
                Ok(())
            })
            .unwrap();
        let rejected = attach_planned(&storage, &current.id, &current, pending, None, false);
        assert!(
            rejected.is_err(),
            "a plan cannot attach after the durable row is trashed"
        );
        assert!(!workspace.join("third").exists());
    }

    /// Only the conversion's committed stop may supersede its original baseline.
    #[test]
    #[serial_test::serial]
    fn attaching_adopts_only_the_quiesce_it_committed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-generation");
        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        init_repo(&backend);
        init_repo(&frontend);

        let inst = Instance::new("Moving", backend.to_str().unwrap());
        let plan = plan(
            &inst,
            "attach-generation",
            &frontend,
            ExistingBranch::Refuse,
        )
        .expect("the plan must be accepted");
        assert!(plan.moves_session, "this shape stops the session");

        let storage = Storage::open_unwatched("attach-generation").unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();

        // Model a stop after a foreign lifecycle transition.
        let generation = storage
            .update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == inst.id)
                    .expect("the session row exists");
                row.lifecycle_generation += 2;
                row.status = Status::Stopped;
                row.lifecycle_reservation = None;
                Ok(row.lifecycle_generation)
            })
            .unwrap();
        let foreign_plan = self::plan(
            &inst,
            "attach-generation",
            &frontend,
            ExistingBranch::Refuse,
        )
        .unwrap();
        let rejected = attach_planned(
            &storage,
            &inst.id,
            &inst,
            foreign_plan,
            Some(generation - 1),
            false,
        );
        assert!(rejected.is_err(), "a foreign generation must be refused");
        assert!(!plan.workspace_dir().exists());

        let outcome = attach_planned(&storage, &inst.id, &inst, plan, Some(generation), false)
            .expect("the conversion's own stop must not reject its attach");
        assert!(Path::new(&outcome.repo.worktree_path).exists());
    }

    /// The in-place shape moves the session's working directory into a new
    /// workspace, and a fresh worktree of the session's own repo cannot carry
    /// uncommitted work with it. Refused rather than silently leaving that work
    /// outside the session.
    #[test]
    #[serial_test::serial]
    fn a_dirty_in_place_checkout_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-dirty");

        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        init_repo(&backend);
        init_repo(&frontend);
        std::fs::write(backend.join("wip.txt"), "unsaved").unwrap();

        let inst = Instance::new("Dirty Session", backend.to_str().unwrap());
        let Err(err) = plan(&inst, "attach-dirty", &frontend, ExistingBranch::Refuse) else {
            panic!("a dirty in-place checkout must be refused");
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("uncommitted changes") && msg.contains("Commit or stash"),
            "the refusal has to say what to do about it: {msg}"
        );
        assert_eq!(
            std::fs::read_to_string(backend.join("wip.txt")).unwrap(),
            "unsaved",
            "a refusal must not touch the checkout"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_failed_attach_moves_the_sessions_worktree_back() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-rollback");

        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        init_repo(&backend);
        init_repo(&frontend);
        let session_wt = temp.path().join("src/backend-featx");
        git_in(
            &backend,
            &[
                "worktree",
                "add",
                "-b",
                "featx",
                session_wt.to_str().unwrap(),
            ],
        );
        std::fs::write(session_wt.join("wip.txt"), "in progress").unwrap();

        let mut inst = Instance::new("Worktree Session", session_wt.to_str().unwrap());
        inst.worktree_info = Some(WorktreeInfo {
            branch: "featx".to_string(),
            main_repo_path: backend.to_string_lossy().to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });

        let plan = plan(&inst, "attach-rollback", &frontend, ExistingBranch::Refuse)
            .expect("the attach itself is valid");
        assert!(
            plan.moves_session,
            "a worktree session's directory moves, so the caller has to stop it"
        );

        // A concurrent workspace must not be adopted as the attachment's own.
        let blocker = plan.workspace_dir().join("frontend");
        std::fs::create_dir_all(&blocker).unwrap();
        std::fs::write(blocker.join("in-the-way.txt"), "x").unwrap();

        let Err(err) = execute(&inst, plan) else {
            panic!("a workspace that appeared after planning must not be adopted");
        };
        assert!(err.is::<AttachRolledBack>(), "{err:#}");
        assert!(blocker.join("in-the-way.txt").exists());
        assert!(
            format!("{err:#}").contains("workspace already exists"),
            "{err:#}"
        );
        assert!(
            session_wt.join("wip.txt").exists(),
            "the refusal must not touch the primary checkout"
        );
        assert_eq!(
            std::fs::read_to_string(session_wt.join("wip.txt")).unwrap(),
            "in progress"
        );

        std::fs::remove_file(blocker.join("in-the-way.txt")).unwrap();
        std::fs::remove_dir(&blocker).unwrap();
        std::fs::remove_dir(blocker.parent().unwrap()).unwrap();
        git_in(&frontend, &["branch", "featx"]);
        let plan =
            super::plan(&inst, "attach-rollback", &frontend, ExistingBranch::Attach).unwrap();
        let other_checkout = temp.path().join("other-frontend");
        git_in(
            &frontend,
            &["worktree", "add", other_checkout.to_str().unwrap(), "featx"],
        );
        let Err(error) = execute(&inst, plan) else {
            panic!("Git must refuse a branch that another worktree checked out");
        };
        assert!(error.is::<AttachRolledBack>(), "{error:#}");
        assert!(other_checkout.join(".git").exists());
        assert_eq!(
            GitWorktree::get_current_branch(&other_checkout).unwrap(),
            "featx"
        );
        assert_eq!(
            std::fs::read_to_string(session_wt.join("wip.txt")).unwrap(),
            "in progress"
        );

        git_in(
            &frontend,
            &["worktree", "remove", other_checkout.to_str().unwrap()],
        );
        let plan =
            super::plan(&inst, "attach-rollback", &frontend, ExistingBranch::Attach).unwrap();
        let prepared = execute(&inst, plan).unwrap();
        let attached = PathBuf::from(&prepared.outcome.repo.worktree_path);
        let concurrent_file = attached.join("concurrent");
        let concurrent_copy = concurrent_file.clone();
        let other_copy = other_checkout.clone();
        BEFORE_CHECKOUT_CLAIM.set(Some(Box::new(move || {
            GitWorktree::new(frontend.clone())
                .unwrap()
                .move_worktree(&attached, &other_copy)
                .unwrap();
            git_in(
                &frontend,
                &["worktree", "add", "--detach", attached.to_str().unwrap()],
            );
            std::fs::write(concurrent_copy, "keep").unwrap();
        })));
        let warnings = prepared.rollback();
        assert!(warnings
            .iter()
            .any(|message| message.contains("changed during attachment")));
        assert!(concurrent_file.exists() && other_checkout.join(".git").exists());
        assert_eq!(
            std::fs::read_to_string(session_wt.join("wip.txt")).unwrap(),
            "in progress"
        );
    }

    #[test]
    #[serial_test::serial]
    fn attachment_moves_primary_without_copying_and_leaves_a_concurrent_source_untouched() {
        use std::os::unix::fs::MetadataExt;
        let _fallback = PortablePlacement::new();
        let root = tempfile::tempdir().unwrap();
        let profile = "attach-portable-placement";
        let _home = isolated_profile(root.path(), profile);
        let primary = root.path().join("primary");
        let incoming = root.path().join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        let old = root.path().join("original");
        let git = GitWorktree::new(primary.clone()).unwrap();
        git.create_worktree("feature", &old, true, None).unwrap();
        std::fs::create_dir(old.join("nested")).unwrap();
        std::fs::write(old.join("nested/work"), "uncommitted").unwrap();
        let external_link = root.path().join("keep-link");
        std::fs::hard_link(old.join("nested/work"), &external_link).unwrap();
        let original_inode = std::fs::metadata(&external_link).unwrap().ino();
        let mut instance = Instance::new("Feature", old.to_str().unwrap());
        instance.worktree_info = Some(WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: primary.to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        let original_identity = AnchoredDir::open_traversal(&old)
            .unwrap()
            .directory_identity()
            .unwrap();
        let planned = plan(&instance, profile, &incoming, ExistingBranch::Refuse).unwrap();
        let preferred = planned.workspace_dir().to_owned();
        let storage = super::super::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        FAIL_PORTABLE_ATTACHMENT_COMMIT.set(true);
        let refusal =
            attach_planned(&storage, &instance.id, &instance, planned, None, false).unwrap_err();
        assert!(refusal.is::<AttachPrimaryRecoveryRequired>(), "{refusal:#}");
        let before = storage.load().unwrap().remove(0);
        let intent = before.pending_attach_move.as_deref().unwrap();
        let moved = intent.to.clone();
        let workspace = moved.parent().unwrap();
        assert_ne!(workspace, preferred);
        assert!(!old.exists());
        assert_eq!(std::fs::metadata(workspace).unwrap().mode() & 0o077, 0);
        assert_eq!(GitWorktree::get_current_branch(&moved).unwrap(), "feature");
        assert_eq!(
            std::fs::metadata(moved.join("nested/work")).unwrap().ino(),
            original_inode
        );

        // Recovery can be delayed by a full store, and the old name may be reused meanwhile.
        std::fs::create_dir(&old).unwrap();
        let occupant = AnchoredDir::open_traversal(&old).unwrap();
        assert!(verify_restore_target(&old, &old, Some(original_identity)).is_err());
        assert!(before
            .has_fresh_lifecycle_reservation(Timestamp::now() + crate::time::Duration::days(1)));
        super::super::create_profile("unreadable-attach-peer").unwrap();
        let peer = super::super::Storage::new_unwatched("unreadable-attach-peer").unwrap();
        std::fs::write(peer.sessions_path(), "unreadable profile").unwrap();
        let reopened = super::super::Storage::open_unwatched(profile).unwrap();
        recover_pending_move(&reopened, &instance.id).unwrap();
        recover_pending_move(&reopened, &instance.id).unwrap();
        assert_eq!(
            std::fs::read_to_string(peer.sessions_path()).unwrap(),
            "unreadable profile"
        );
        assert!(abandon_pending_move(&reopened, &before)
            .unwrap_err()
            .is::<super::super::LifecycleReservationError>());
        let row = reopened.load().unwrap().remove(0);
        assert_eq!(Path::new(&row.project_path), &moved);
        assert!(row.workspace_info.is_none() && row.pending_attach_move.is_none());
        assert!(row.lifecycle_reservation.is_none());
        assert_eq!(GitWorktree::get_current_branch(&moved).unwrap(), "feature");
        verify_checkout(&old, &occupant).unwrap();
        assert_eq!(
            std::fs::read_to_string(moved.join("nested/work")).unwrap(),
            "uncommitted"
        );
    }

    #[test]
    #[serial_test::serial]
    fn attachment_recovers_a_crash_before_git_repair_with_a_symlinked_source_parent() {
        let root = tempfile::tempdir().unwrap();
        let profile = "attach-restore-through-symlink";
        let _home = isolated_profile(root.path(), profile);
        let primary = root.path().join("primary");
        let incoming = root.path().join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        let directory = root.path().join("actual-worktrees");
        let link = root.path().join("worktrees");
        std::fs::create_dir(&directory).unwrap();
        std::os::unix::fs::symlink(&directory, &link).unwrap();
        let old = link.join("checkout");
        let git = GitWorktree::new(primary.clone()).unwrap();
        git.create_worktree("feature", &old, true, None).unwrap();
        std::fs::write(old.join("work"), "keep").unwrap();
        let original = AnchoredDir::open_traversal(&old).unwrap();
        let mut instance = Instance::new("Feature", old.to_str().unwrap());
        instance.worktree_info = Some(WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: primary.to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        let plan = plan(&instance, profile, &incoming, ExistingBranch::Refuse).unwrap();
        assert!(!placement(&plan.workspace_dir, &plan.conversion).unwrap());

        let storage = super::super::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let _portable = PortablePlacement::new();
        let interrupted = execute_with_intent(&instance, plan, |intent| {
            record_pending_move(&storage, &instance, &intent)?;
            Err(anyhow::anyhow!("interrupted after recording intent"))
        });
        assert!(interrupted.is_err());
        let saved = storage.load().unwrap().remove(0);
        let intent = saved.pending_attach_move.as_deref().unwrap();

        // Simulate process loss immediately after the physical rename, before Git repair.
        std::fs::rename(&intent.from, &intent.to).unwrap();
        let reopened = super::super::Storage::open_unwatched(profile).unwrap();
        recover_pending_move(&reopened, &instance.id).unwrap();
        assert_eq!(
            Path::new(&reopened.load().unwrap()[0].project_path),
            &intent.to
        );
        git.check_attachment_worktree(&intent.to).unwrap();
        verify_checkout(&intent.to, &original).unwrap();
        assert_eq!(
            std::fs::read_to_string(intent.to.join("work")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn attachment_private_move_refuses_an_occupied_or_shared_destination() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("primary");
        std::fs::create_dir(&original).unwrap();
        let holder =
            reserve_private_directory(root.path(), &root.path().join("workspace")).unwrap();
        let source = AnchoredDir::open_traversal(root.path()).unwrap();
        let checkout = AnchoredDir::open_traversal(&original).unwrap();
        let leaf = std::ffi::OsStr::new("primary");

        let occupied = holder.path().join(leaf);
        std::fs::create_dir(&occupied).unwrap();
        let occupant = AnchoredDir::open_traversal(&occupied).unwrap();
        assert!(source
            .rename_into_private_dir(Path::new(leaf), &holder, leaf)
            .is_err());
        verify_checkout(&occupied, &occupant).unwrap();

        std::fs::remove_dir(&occupied).unwrap();
        std::fs::set_permissions(holder.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(source
            .rename_into_private_dir(Path::new(leaf), &holder, leaf)
            .is_err());
        assert!(!occupied.exists());
        verify_checkout(&original, &checkout).unwrap();
    }

    #[test]
    fn attachment_reserves_long_utf8_names_without_exceeding_name_max() {
        let root = tempfile::tempdir().unwrap();
        let name = "a".repeat(247) + "é";
        let directory = reserve_private_directory(root.path(), &root.path().join(name)).unwrap();
        let leaf = directory.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(&leaf[..248], &("a".repeat(247) + "-"));
        assert!(leaf.len() <= 255);
    }

    #[test]
    fn attachment_portable_checkout_leaves_the_preferred_directory_untouched() {
        let _fallback = PortablePlacement::new();
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        init_repo(&repo);
        let git = GitWorktree::new(repo.clone()).unwrap();
        let preferred = root.path().join("incoming");
        std::fs::create_dir(&preferred).unwrap();
        std::fs::write(preferred.join("keep"), "concurrent").unwrap();
        let mut undo = Undo {
            original_checkout: Some((repo.clone(), AnchoredDir::open_traversal(&repo).unwrap())),
            retain_paths: true,
            ..Undo::default()
        };
        create_attach_worktree(
            &git,
            &repo,
            (&preferred, true),
            "feature",
            true,
            None,
            &mut undo.added,
        )
        .unwrap();
        let placed = &undo.added.as_ref().unwrap().path;
        assert_ne!(placed, &preferred);
        assert!(placed.join(".git").is_file());
        assert_eq!(
            std::fs::read_to_string(preferred.join("keep")).unwrap(),
            "concurrent"
        );
        let warnings = undo.retained_paths().collect::<Vec<_>>();
        assert_eq!(
            warnings,
            [format!("checkout retained at {}", placed.display())]
        );
        assert!(placed.join(".git").is_file());
        assert_eq!(
            std::fs::read_to_string(preferred.join("keep")).unwrap(),
            "concurrent"
        );
    }

    #[test]
    fn attachment_cleanup_keeps_a_replacement_workspace_directory() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let created = prepare_workspace_directory(&workspace).unwrap();
        let undo = Undo {
            workspace_dir: Some((workspace.clone(), created)),
            ..Undo::default()
        };
        let concurrent_file = workspace.join("keep");
        std::fs::write(&concurrent_file, "concurrent").unwrap();
        assert!(!undo.run().is_empty());
        assert_eq!(
            std::fs::read_to_string(&concurrent_file).unwrap(),
            "concurrent"
        );
        std::fs::remove_file(concurrent_file).unwrap();

        let original = root.path().join("elsewhere");
        let path = workspace.clone();
        let moved_to = original.clone();
        BEFORE_CHECKOUT_CLAIM.set(Some(Box::new(move || {
            std::fs::rename(&path, &moved_to).unwrap();
            std::fs::create_dir(&path).unwrap();
        })));

        assert!(!undo.run().is_empty());
        assert!(workspace.is_dir());
        verify_checkout(&original, &undo.workspace_dir.unwrap().1).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn attachment_rechecks_both_branch_namespaces_before_publishing() {
        let root = tempfile::tempdir().unwrap();
        let _home = isolated_profile(root.path(), "attach-namespace");
        let primary = root.path().join("primary");
        let incoming = root.path().join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        let instance = Instance::new("Feature", primary.to_str().unwrap());
        let profile = "attach-namespace";
        let planned = plan(&instance, profile, &incoming, ExistingBranch::Refuse).unwrap();
        git_in(&incoming, &["branch", "feature/topic"]);
        let Err(refusal) = plan(&instance, profile, &incoming, ExistingBranch::Refuse) else {
            panic!("must refuse a conflicting branch namespace");
        };
        assert!(format!("{refusal:#}").contains("feature/topic"));

        let Err(error) = execute(&instance, planned) else {
            panic!("must not publish the primary branch if the second namespace conflicts");
        };
        assert!(error.is::<AttachRolledBack>(), "{error:#}");
        assert!(!GitWorktree::new(primary)
            .unwrap()
            .branch_exists("feature")
            .unwrap());
        assert!(GitWorktree::new(incoming)
            .unwrap()
            .branch_exists("feature/topic")
            .unwrap());
    }

    #[test]
    fn attachment_return_never_replaces_an_occupied_original_path() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("repo");
        init_repo(&main);
        let git = GitWorktree::new(main).unwrap();
        let old = root.path().join("original");
        let moved = root.path().join("moved");
        git.create_worktree("feature", &old, true, None).unwrap();
        std::fs::write(old.join("work"), "keep").unwrap();
        let original = AnchoredDir::open_traversal(&old).unwrap();
        move_owned_checkout(&git, &old, &moved, &original).unwrap();

        std::fs::create_dir(&old).unwrap();
        let occupant = AnchoredDir::open_traversal(&old).unwrap();
        assert!(move_owned_checkout(&git, &moved, &old, &original).is_err());
        verify_checkout(&old, &occupant).unwrap();
        verify_checkout(&moved, &original).unwrap();
        assert_eq!(GitWorktree::get_current_branch(&moved).unwrap(), "feature");
        assert_eq!(std::fs::read_to_string(moved.join("work")).unwrap(), "keep");

        std::fs::remove_dir(&old).unwrap();
        std::fs::remove_file(moved.join(".git")).unwrap();
        let error = move_owned_checkout(&git, &moved, &old, &original).unwrap_err();
        assert!(format!("{error:#}").contains("not a registered worktree"));
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(moved.join("work")).unwrap(), "keep");
    }

    #[test]
    #[serial_test::serial]
    fn attachment_rollback_keeps_a_published_branch_used_by_another_checkout() {
        let root = tempfile::tempdir().unwrap();
        let _home = isolated_profile(root.path(), "attach-published-ref");
        let primary = root.path().join("primary");
        let incoming = root.path().join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        let instance = Instance::new("Feature", primary.to_str().unwrap());
        let plan = plan(
            &instance,
            "attach-published-ref",
            &incoming,
            ExistingBranch::Refuse,
        )
        .unwrap();
        let prepared = execute(&instance, plan).unwrap();
        let branch = &prepared.outcome.repo.branch;
        let concurrent = root.path().join("concurrent");
        git_in(
            &incoming,
            &[
                "worktree",
                "add",
                "--force",
                concurrent.to_str().unwrap(),
                branch,
            ],
        );
        git_in(
            &concurrent,
            &["commit", "--allow-empty", "-qm", "concurrent work"],
        );
        let repo = crate::git::open_repo_at(&concurrent).unwrap();
        let advanced = repo.head().unwrap().target().unwrap();

        let error = prepared
            .undo
            .rejection(anyhow::anyhow!("write refused"), true);
        assert!(error.is::<AttachRolledBack>(), "{error:#}");
        assert!(format!("{error:#}").contains("published branch"));
        assert!(!Path::new(&prepared.outcome.repo.worktree_path).exists());
        assert_eq!(repo.head().unwrap().target(), Some(advanced));
    }

    #[test]
    #[serial_test::serial]
    fn attachment_rolls_back_a_checkout_with_failed_submodule_setup() {
        let root = tempfile::tempdir().unwrap();
        let _home = isolated_profile(root.path(), "attach-submodule-failure");
        let primary = root.path().join("primary");
        let incoming = root.path().join("incoming");
        init_repo(&primary);
        init_repo(&incoming);
        std::fs::write(incoming.join(".gitmodules"), "not a git config\n").unwrap();
        git_in(&incoming, &["add", ".gitmodules"]);
        git_in(&incoming, &["commit", "-qm", "broken submodule config"]);

        let instance = Instance::new("Feature", primary.to_str().unwrap());
        let plan = plan(
            &instance,
            "attach-submodule-failure",
            &incoming,
            ExistingBranch::Refuse,
        )
        .unwrap();
        let branch = plan.added_branch.branch.clone();
        let workspace = plan.workspace_dir().to_path_buf();
        let Err(error) = execute(&instance, plan) else {
            panic!("the malformed submodule file must fail attachment");
        };
        assert!(error.is::<AttachRolledBack>(), "{error:#}");
        assert!(format!("{error:#}").contains("bad config"), "{error:#}");
        assert!(!workspace.exists());
        assert!(!GitWorktree::new(incoming)
            .unwrap()
            .branch_exists(&branch)
            .unwrap());
    }

    /// Converting a session into a workspace has to carry its diff base with it.
    /// Both live on the session while it is single-repo (`worktree_info` for the
    /// recorded base, `Instance::base_branch_override` for the user's pick) and
    /// neither is consulted once `workspace_info` is set, so a conversion that
    /// dropped them would silently revert the base the user chose. See #3329.
    #[test]
    #[serial_test::serial]
    fn converting_a_session_keeps_its_diff_base() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-diff-base");

        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        init_repo(&backend);
        init_repo(&frontend);
        let session_wt = temp.path().join("src/backend-featx");
        git_in(
            &backend,
            &[
                "worktree",
                "add",
                "-b",
                "featx",
                session_wt.to_str().unwrap(),
            ],
        );

        let mut inst = Instance::new("Worktree Session", session_wt.to_str().unwrap());
        inst.worktree_info = Some(WorktreeInfo {
            branch: "featx".to_string(),
            main_repo_path: backend.to_string_lossy().to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: Some("develop".to_string()),
        });
        inst.base_branch_override = Some("upstream/main".to_string());
        inst.diff_base_generation = 4;

        let plan = plan(&inst, "attach-diff-base", &frontend, ExistingBranch::Refuse)
            .expect("the attach itself is valid");
        let prepared = execute(&inst, plan).expect("the worktree must be created");

        let primary = prepared
            .outcome
            .workspace_info
            .repos
            .iter()
            .find(|r| r.name == "backend")
            .expect("the session's own repo becomes a workspace member");
        assert_eq!(primary.base_branch.as_deref(), Some("develop"));
        assert_eq!(
            primary.base_branch_override.as_deref(),
            Some("upstream/main"),
            "the override the user picked must survive the conversion"
        );
        assert_eq!(primary.diff_base_generation, 4);

        // The repo being attached has no base of its own to inherit: the
        // session's override applied to the session's checkout, not to it.
        let added = prepared
            .outcome
            .workspace_info
            .repos
            .iter()
            .find(|r| r.name == "frontend")
            .expect("the attached repo is recorded");
        assert_eq!(added.base_branch_override, None);
        assert_eq!(added.diff_base_generation, 0);
    }

    #[test]
    fn reject_duplicate_cases() {
        let workspace = workspace_instance();
        let mut own = Instance::new("WT", "/tmp/worktrees/feature");
        own.worktree_info = Some(WorktreeInfo {
            branch: "feature/abc".to_string(),
            main_repo_path: "/tmp/src/backend".to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        // (session, repo, leaf, expected error fragment; None = accepted)
        let cases = [
            (
                &workspace,
                "/tmp/src/backend",
                "backend-alias",
                Some("already attached"),
            ),
            (
                &workspace,
                "/other/src/BackEnd",
                "BackEnd",
                Some("collide on disk"),
            ),
            (
                &own,
                "/tmp/src/backend",
                "backend",
                Some("already this session's own repo"),
            ),
            (&workspace, "/tmp/src/frontend", "frontend", None),
        ];
        for (inst, repo, leaf, want) in cases {
            let got = reject_duplicate(inst, Path::new(repo), leaf)
                .err()
                .map(|e| e.to_string());
            match want {
                Some(want) => assert!(
                    got.as_deref().is_some_and(|e| e.contains(want)),
                    "{repo} {leaf}: {got:?}"
                ),
                None => assert_eq!(got, None, "{repo} {leaf}"),
            }
        }
    }
}
