//! Attach a repo to a session that already exists, by converting it into a
//! multi-repo workspace (#3103).
//!
//! Creation-time multi-repo lives in [`super::builder::create_workspace`], which
//! lays every repo out under one aoe-created workspace directory. That shape used
//! to be reachable only at creation, so realizing mid-task that you also need the
//! frontend repo meant destroying the session. This module is the post-creation
//! counterpart, and it produces the *same* shape: after attaching, a session is
//! indistinguishable from one created multi-repo, with both repos side by side in
//! one workspace directory and `workspace_info.repos` listing them.
//!
//! Converting rather than keeping a second list of "attached" repos is the whole
//! design. The alternative, leaving the session where it is and pointing the agent
//! at a worktree parked somewhere else, needs the ACP `additional_directories`
//! capability, a sandbox path-map entry per extra root, and a degradation path for
//! agents that do not advertise it, and it still leaves a session that only half
//! looks multi-repo. Landing both repos under the session `cwd` needs none of that.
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
            bail!(
                "branch '{branch}' already exists in the repo being attached and may hold \
                 unrelated commits. Re-run with --attach-existing-branch to check it out as-is, \
                 and note that aoe will then leave it alone when the session is deleted."
            );
        }
        return Ok(BranchPlan {
            branch,
            create: false,
            base: None,
        });
    }

    Ok(BranchPlan {
        branch,
        create: true,
        base,
    })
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
    /// Worktree session: create a workspace directory and `git worktree move` the
    /// session's existing worktree into it. A move, so uncommitted work travels.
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
        bail!(
            "'{}' carries a conversation bound to its current working directory; \
             moving the session into '{}' would leave that conversation \
             unresumable. Keep its current directory, or explicitly clear the \
             resume target before attaching to start a new conversation.",
            instance.title,
            conversion.workspace_dir().display()
        );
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
/// Split from [`execute`] so a caller can find out that an attach will be
/// refused *before* quiescing the session for it. The moving shapes need the
/// worker stopped and the sandbox container removed first (a container holds the
/// worktree as an active mount, so `rename(2)` on it fails `EBUSY`), and doing
/// that for an attach that then fails validation would stop a session for
/// nothing.
pub struct AttachPlan {
    /// True when the session's working directory changes, so the caller has to
    /// stop the session around [`execute`] and start it again afterwards.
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
}

/// Do the filesystem work for a validated plan, without persisting anything.
///
/// The caller must already have quiesced the session when
/// [`AttachPlan::moves_session`] is set.
pub fn execute(instance: &super::Instance, plan: AttachPlan) -> Result<PreparedAttach> {
    let AttachPlan {
        conversion,
        workspace_dir,
        added_name: repo_name,
        added_main_repo: main_repo_path,
        added_branch: plan,
        added_worktree: worktree_path,
        init_submodules,
        ..
    } = plan;
    let git_wt = GitWorktree::new(main_repo_path.clone())?.with_init_submodules(init_submodules);

    // Order matters for rollback: the workspace directory first (so there is something to clean
    // up), then the session's own repo, then the new one.
    let created_dir = !workspace_dir.exists();
    std::fs::create_dir_all(&workspace_dir)
        .with_context(|| format!("could not create the workspace {}", workspace_dir.display()))?;

    let mut undo = Undo {
        workspace_dir: created_dir.then(|| workspace_dir.clone()),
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
        Conversion::MoveIn { primary, from, .. } => {
            let to = PathBuf::from(&primary.worktree_path);
            let primary_git = GitWorktree::new(PathBuf::from(&primary.main_repo_path))?;
            match primary_git.move_worktree(from, &to) {
                Ok(moved) => move_warning = moved.into_warning(),
                Err(e) => {
                    let warnings = undo.run();
                    return Err(rollback_error(e.into(), warnings)).with_context(|| {
                        format!(
                            "could not move this session's worktree into {}",
                            workspace_dir.display()
                        )
                    });
                }
            }
            undo.moved_primary = Some((primary.main_repo_path.clone(), to, from.clone()));
            Some(primary.clone())
        }
        Conversion::WorktreePrimary {
            primary,
            create_branch,
            base,
            ..
        } => {
            let to = PathBuf::from(&primary.worktree_path);
            let primary_git = GitWorktree::new(PathBuf::from(&primary.main_repo_path))?
                .with_init_submodules(init_submodules);
            if let Err(e) =
                primary_git.create_worktree(&primary.branch, &to, *create_branch, base.as_deref())
            {
                let warnings = undo.run();
                return Err(rollback_error(e.into(), warnings)).with_context(|| {
                    format!(
                        "could not create a worktree for this session's own repo in {}",
                        workspace_dir.display()
                    )
                });
            }
            undo.created_primary = Some((
                primary.main_repo_path.clone(),
                to,
                create_branch.then(|| primary.branch.clone()),
            ));
            Some(primary.clone())
        }
    };

    let mut warnings = match git_wt.create_worktree(
        &plan.branch,
        &worktree_path,
        plan.create,
        plan.base.as_deref(),
    ) {
        Ok(w) => w,
        Err(e) => {
            let warnings = undo.run();
            return Err(rollback_error(e.into(), warnings))
                .with_context(|| format!("could not create a worktree for '{repo_name}'"));
        }
    };
    undo.added = Some((
        main_repo_path.to_string_lossy().to_string(),
        worktree_path.clone(),
        plan.create.then(|| plan.branch.clone()),
    ));
    warnings.extend(move_warning);

    let repo = WorkspaceRepo {
        name: repo_name,
        source_path: main_repo_path.to_string_lossy().to_string(),
        branch: plan.branch.clone(),
        worktree_path: worktree_path.to_string_lossy().to_string(),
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
            workspace_info: workspace_info.clone(),
        },
        workspace_info,
        undo,
    })
}

/// Filesystem work done by [`execute`], in the order it has to be undone.
///
/// Each field is `Some` only once its step actually succeeded, so [`Self::run`]
/// is safe to call at any point during the sequence.
#[derive(Default)]
struct Undo {
    /// Only set when [`execute`] created it, so appending to an existing workspace
    /// never removes the directory the session already lives in.
    workspace_dir: Option<PathBuf>,
    /// `(main_repo, moved_to, move_back_to)`.
    moved_primary: Option<(String, PathBuf, PathBuf)>,
    /// `(main_repo, worktree, branch_to_delete)`.
    created_primary: Option<(String, PathBuf, Option<String>)>,
    /// `(main_repo, worktree, branch_to_delete)`.
    added: Option<(String, PathBuf, Option<String>)>,
}

impl Undo {
    /// Best effort, reporting each failed inverse rather than claiming rollback.
    fn run(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (main_repo, worktree, branch) in [self.added.as_ref(), self.created_primary.as_ref()]
            .into_iter()
            .flatten()
        {
            match GitWorktree::new(PathBuf::from(main_repo)) {
                Ok(git) => {
                    if let Err(error) = git.remove_worktree(worktree, true) {
                        warnings.push(format!("could not remove {}: {error}", worktree.display()));
                    }
                    if let Some(branch) = branch {
                        if let Err(error) = git.delete_branch(branch) {
                            warnings.push(format!(
                                "could not delete created branch '{branch}': {error}"
                            ));
                        }
                    }
                }
                Err(error) => warnings.push(format!(
                    "could not open {main_repo} for attachment cleanup: {error}"
                )),
            }
        }
        if let Some((main_repo, from, back_to)) = &self.moved_primary {
            match GitWorktree::new(PathBuf::from(main_repo)) {
                Ok(git) => match git.move_worktree(from, back_to) {
                    Ok(moved) => warnings.extend(moved.into_warning().map(|warning| {
                        format!(
                            "{} is degraded after moving back to {}: {warning}",
                            from.display(),
                            back_to.display()
                        )
                    })),
                    Err(error) => warnings.push(format!(
                        "could not move {} back to {}: {error}",
                        from.display(),
                        back_to.display()
                    )),
                },
                Err(error) => warnings.push(format!(
                    "could not open {main_repo} to restore the primary worktree: {error}"
                )),
            }
        }
        if let Some(dir) = &self.workspace_dir {
            if let Err(error) = std::fs::remove_dir(dir) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    warnings.push(format!(
                        "could not remove attachment workspace {}: {error}",
                        dir.display()
                    ));
                }
            }
        }
        warnings
    }
}

#[derive(Debug, thiserror::Error)]
#[error("attachment filesystem cleanup was incomplete: {0}")]
pub(crate) struct AttachRollbackIncomplete(String);

fn rollback_error(error: anyhow::Error, warnings: Vec<String>) -> anyhow::Error {
    if warnings.is_empty() {
        error
    } else {
        error.context(AttachRollbackIncomplete(warnings.join("; ")))
    }
}

/// A created worktree that has not been recorded on the session yet.
///
/// Holds what [`Self::rollback`] needs, so a caller whose persist fails can
/// attempt filesystem cleanup and report every failed inverse operation.
pub struct PreparedAttach {
    pub outcome: AttachOutcome,
    /// The workspace the session becomes, ready for the caller to persist.
    pub workspace_info: WorkspaceInfo,
    undo: Undo,
}

impl PreparedAttach {
    /// Attempt each inverse filesystem operation, returning cleanup warnings.
    ///
    /// For the caller whose own persist failed: without this, a session record
    /// could still name the old `project_path` while the worktree has already
    /// moved into the workspace.
    pub fn rollback(&self) -> Vec<String> {
        self.undo.run()
    }

    /// Where the session's working directory ends up, for the caller to persist
    /// alongside `workspace_info`.
    pub fn project_path(&self) -> &str {
        &self.workspace_info.workspace_dir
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
    attach_planned(storage, session_id, instance, plan, None)
}

/// Revalidate and persist an attachment under identity then lifecycle exclusion.
/// Caller must quiesce any runtime whose worktree or mount set changes and pass
/// `quiesced.lifecycle_generation` here: that Stop was committed by this
/// conversion, so `fresh` is allowed to carry it, and nothing else. A rejected
/// precommit attempts filesystem cleanup. A committed adoption failure does not.
#[derive(Debug, thiserror::Error)]
#[error("project attachment metadata could not be persisted")]
pub(crate) struct AttachPersistFailed;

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

pub(crate) fn attach_planned(
    storage: &dyn super::SessionStore,
    session_id: &str,
    instance: &super::Instance,
    plan: AttachPlan,
    owned_generation: Option<u64>,
) -> Result<AttachOutcome> {
    let _identity = super::storage::acquire_session_identity_lock()?;
    let _lifecycle = storage
        .storage()
        .acquire_instance_lifecycle_lock(session_id)?;
    let fresh = storage
        .load()?
        .into_iter()
        .find(|row| row.id == session_id)
        .with_context(|| format!("session not found: {session_id}"))?;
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
    )?;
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
    let prepared = execute(&fresh, refreshed)?;

    let id = session_id.to_string();
    let workspace = prepared.workspace_info.clone();
    let new_project_path = prepared.project_path().to_string();
    let converted = prepared.outcome.moved_to.is_some();
    let persisted = storage.update(|instances, _groups| {
        let inst = instances
            .iter_mut()
            .find(|i| i.id == id)
            .with_context(|| format!("session not found: {id}"))?;
        anyhow::ensure!(
            !converted || !conversation_cannot_follow(inst),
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
        inst.workspace_info = Some(workspace);
        if converted {
            // The session now works in the workspace directory, and its old single-repo worktree
            // record is superseded by the entry for that same repo inside `workspace_info.repos`.
            inst.project_path = new_project_path;
            inst.worktree_info = None;
        }
        Ok(())
    });

    if let Err(e) = persisted {
        if e.is::<super::SessionCommitApplied>() {
            return Err(e).context("attached project metadata is durable, but canonical publication failed; filesystem effects were not rolled back");
        }
        let warnings = prepared.rollback();
        return Err(rollback_error(e, warnings))
            .context(AttachPersistFailed)
            .with_context(|| {
                format!(
                    "could not record the attached repo; filesystem cleanup was attempted at {}",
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
}

/// Stop everything holding the session's current working directory.
///
/// Order is load-bearing. The worker and the pane come down first, because
/// removing a container out from under a live agent kills it mid-turn; the
/// container comes down last, because its bind mount is what makes `rename(2)`
/// on the worktree fail `EBUSY`.
///
/// No restart marker is written here, unlike `aoe acp restart`. The marker is
/// what makes the daemon's reconciler respawn the worker, and a respawn between
/// here and the persist would come up in the directory the conversion is about
/// to move out from under it. [`resume_after_conversion`] writes it once the new
/// path is durable, and the reconciler honours a marker that arrives that late.
///
/// BLOCKING: kills a tmux session and shells out to `docker rm`.
pub(crate) fn quiesce_for_conversion(
    storage: &dyn super::SessionStore,
    instance: &super::Instance,
) -> Result<Quiesced> {
    let mut quiesced = Quiesced::default();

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

    reset_sandbox_container(storage, &instance.id, instance.is_sandboxed())?;
    Ok(quiesced)
}

/// Start the session again, in whatever directory it now has.
///
/// Reads the instance back from disk rather than taking one from the caller: by
/// this point the persist has moved `project_path`, and the start cascade has to
/// use the new one. Returns warnings rather than failing, because the repo is
/// already attached and durable; a session that did not come back up is
/// restartable from the session list.
pub(crate) fn resume_after_conversion(
    storage: &dyn super::SessionStore,
    session_id: &str,
    quiesced: Quiesced,
) -> Vec<String> {
    let mut warnings = Vec::new();

    if quiesced.pane_was_live {
        match storage
            .load()
            .ok()
            .and_then(|all| all.into_iter().find(|i| i.id == session_id))
        {
            Some(instance) => {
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
                        false,
                        super::ResumeLaunchOptions {
                            resume_policy: super::ResumeAttemptPolicy::HonorAutoResumeSetting,
                            restart: true,
                            conversation_carry: None,
                        },
                    )
                };
                match outcome {
                    Ok(_) => {
                        let id = session_id.to_string();
                        // Preserve a concurrent peer edit while merging the restart result.
                        if let Err(e) = storage.update(|instances, _groups| {
                            if let Some(slot) = instances.iter_mut().find(|i| i.id == id) {
                                slot.merge_post_restart_with_baseline(&before, &after);
                            }
                            Ok(())
                        }) {
                            warnings.push(format!(
                                "the session restarted but its record could not be updated ({e:#})"
                            ));
                        }
                    }
                    Err(e) => warnings.push(format!(
                        "the session could not be started again in its new directory ({e}); \
                         start it from the session list"
                    )),
                }
            }
            None => warnings
                .push("the session disappeared before it could be started again".to_string()),
        }
    }

    if quiesced.worker_was_running {
        crate::process::worker_registry::mark_restart_pending(
            session_id,
            quiesced.worker_generation,
        );
    }

    warnings
}

/// Drop a sandbox session's container so its next start mounts the new repo.
///
/// A container's bind mounts are fixed at `docker run`, and
/// [`super::Instance::get_container_for_instance`] reuses an existing container
/// by name: a stopped one is simply started again. Nothing short of removing it
/// changes the mount set, so without this the agent comes back up in a container
/// that has no idea the repo was attached. `discard` keeps the session's named
/// cache volumes, and clearing the create-time pins lets the workdir and
/// container id be re-derived against the new set.
///
/// Every surface needs it, so it lives here rather than in the daemon: the CLI
/// and the TUI bounce their worker through the registry and would otherwise
/// restart it into the stale container.
///
/// No-op for an unsandboxed session. The caller must stop any worker first.
/// Preserve verified absence when clearing the sandbox route.
pub(crate) fn reset_sandbox_container(
    storage: &dyn super::SessionStore,
    session_id: &str,
    is_sandboxed: bool,
) -> Result<()> {
    if !is_sandboxed {
        return Ok(());
    }
    let _lifecycle = storage
        .storage()
        .acquire_instance_lifecycle_lock(session_id)?;

    let selected = storage
        .load()?
        .into_iter()
        .find(|row| row.id == session_id)
        .context("session disappeared before sandbox reset")?;
    anyhow::ensure!(
        selected.lifecycle_reservation.is_none(),
        "session lifecycle changed before sandbox reset"
    );
    let pin = selected.sandbox_pin.as_ref();
    let removed = if let Some(pin) = pin {
        let info = selected
            .sandbox_info
            .as_ref()
            .context("sandbox pin without sandbox info")?;
        anyhow::ensure!(
            info.container_id.as_deref() == Some(pin.container_id.as_str()),
            "sandbox pin does not match the recorded container"
        );
        if pin.runtime.container_running(&pin.container_id)? {
            pin.runtime.stop_container(&pin.container_id)?;
        }
        let removed =
            pin.runtime
                .release_stopped_slot(&info.container_name, &pin.container_id, true)?;
        anyhow::ensure!(
            !pin.runtime.container_exists(&pin.container_id)?,
            "pinned sandbox container still exists"
        );
        if removed {
            crate::containers::Teardown::Removed
        } else {
            crate::containers::Teardown::AlreadyGone
        }
    } else {
        crate::containers::DockerContainer::from_session_id(session_id).discard()
    };
    match removed {
        crate::containers::Teardown::Removed => tracing::info!(
            target: "containers.runtime",
            session = %session_id,
            "removed the sandbox container after attaching a repo; it is recreated with the new mount set on next start"
        ),
        crate::containers::Teardown::AlreadyGone => {}
        crate::containers::Teardown::Failed(e) => {
            bail!("could not remove the old container: {e}")
        }
    }

    let cleared = storage.update(|instances, _groups| {
        let row = instances
            .iter_mut()
            .find(|row| row.id == session_id)
            .context("session disappeared during sandbox reset")?;
        anyhow::ensure!(
            row.lifecycle_generation == selected.lifecycle_generation
                && row.sandbox_pin.as_ref() == pin,
            "sandbox identity changed during reset"
        );
        if let Some(sandbox) = row.sandbox_info.as_mut() {
            sandbox.container_id = None;
            sandbox.container_workdir = None;
        }
        row.sandbox_pin = None;
        if pin.is_some() {
            row.sandbox_stop_generation = Some(row.lifecycle_generation);
        }
        Ok(())
    });
    cleared.context(
        "the old sandbox container was removed, but its durable pins could not be cleared",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Instance, Status, WorkspaceInfo, WorkspaceRepo, WorktreeInfo};
    #[test]
    #[serial_test::serial]
    fn quiescence_ignores_unreadable_worker_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = isolated_profile(temp.path(), "attach-owner");
        let storage = Storage::open_unwatched("attach-owner").unwrap();
        let instance = Instance::new("Owner", temp.path().to_str().unwrap());
        let record = crate::process::worker_registry::record_path(&instance.id).unwrap();
        std::fs::write(&record, "{").unwrap();
        // `load` is lenient: a corrupt record reads as missing, so there is
        // no worker to stop and conversion proceeds.
        let quiesced = quiesce_for_conversion(&storage, &instance).unwrap();
        assert!(!quiesced.worker_was_running);
        assert_eq!(std::fs::read_to_string(record).unwrap(), "{");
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

    /// The `is_sandboxed` short-circuit is load-bearing, not a micro-optimisation:
    /// every unsandboxed attach goes through here, and without it each one shells
    /// out to `docker rm` (and fails the attach's warning path on a host with no
    /// container runtime at all). Passing a session id that has no container and
    /// asserting `Ok` proves no runtime call is attempted.
    #[test]
    #[serial_test::serial]
    fn reset_sandbox_container_is_a_no_op_without_a_sandbox() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::create_profile("attach-noop").expect("profile");
        let storage = Storage::open_unwatched("attach-noop").expect("storage");
        assert!(
            reset_sandbox_container(&storage, "no-such-session", false).is_ok(),
            "an unsandboxed session must not touch the container runtime"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn sandbox_reset_stops_the_running_pin_and_preserves_verified_absence() {
        use crate::session::LifecycleOperation;
        use std::os::unix::fs::PermissionsExt;

        crate::tmux::test_helpers::require_tmux!();

        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        let storage = Storage::new_unwatched("attach-pin").unwrap();
        let runtime = home.path().join("runtime");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
case "$*" in
    'container inspect -f {{.State.Running}} pinned-id') cat state ;;
    'stop pinned-id') echo false > state; echo stop >> effects ;;
    'container inspect -f {{.Id}} slot') echo pinned-id ;;
    'rm -v pinned-id')
        [ "$(cat state)" = false ] || exit 3
        [ ! -f refuse-removal ] || exit 4
        touch removed; echo remove >> effects ;;
    'container inspect pinned-id')
        [ ! -f removed ] || { echo 'Error: No such container: pinned-id' >&2; exit 1; } ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut row = Instance::new("running sandbox", home.path().to_str().unwrap());
        row.status = Status::Stopped;
        row.terminal_scopes = Some(Vec::new());
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("pinned-id".into()),
            image: "fixture".into(),
            container_name: "slot".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        row.sandbox_pin = Some(crate::session::SandboxPin {
            runtime: crate::containers::RuntimeExecutionSnapshot {
                kind: crate::session::ContainerRuntimeName::Docker,
                program: runtime,
                cwd: home.path().into(),
                endpoint: "fixture".into(),
                local_mounts: true,
                routing: Vec::new(),
                global_arguments: Vec::new(),
            },
            container_id: "pinned-id".into(),
        });
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();

        let refusal = home.path().join("refuse-removal");
        std::fs::write(home.path().join("state"), "true\n").unwrap();
        std::fs::write(&refusal, "").unwrap();
        assert!(reset_sandbox_container(&storage, &row.id, true).is_err());
        let saved = storage.load().unwrap().remove(0);
        assert_eq!(saved.sandbox_pin, row.sandbox_pin);
        assert_eq!(
            saved.sandbox_info.unwrap().container_id.as_deref(),
            Some("pinned-id")
        );

        std::fs::remove_file(refusal).unwrap();
        reset_sandbox_container(&storage, &row.id, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.path().join("effects")).unwrap(),
            "stop\nremove\n"
        );
        let mut saved = storage.load().unwrap().remove(0);
        assert!(saved.sandbox_pin.is_none());
        assert_eq!(saved.sandbox_info.as_ref().unwrap().container_id, None);
        saved
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
        assert_eq!(
            saved.stop_resources_locked(&storage, false).unwrap(),
            crate::daemon::StopTerminalOutcome::AlreadyStopped
        );

        let docker = home.path().join("docker");
        std::fs::write(
            &docker,
            "#!/bin/sh\nprintf '%s\\n' 'Error: No such container' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _path = crate::session::test_support::path_prepended(home.path());
        let (_hook_guard, _hook_base, _hook_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let _docker = crate::session::test_support::EnvGuard::unset(&[
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ])
        .and_set("DOCKER_HOST", "unix:///var/run/docker.sock");
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        saved.sandbox_stop_generation = None;
        for id in [None, Some("pinned-id".to_owned())] {
            saved.sandbox_info.as_mut().unwrap().container_id = id;
            let error = saved.stop_resources_locked(&storage, false).unwrap_err();
            assert!(
                format!("{error:#}").contains("the original sandbox may still be running"),
                "{error:#}"
            );
        }
    }

    fn git_in(dir: &Path, args: &[&str]) {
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
    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).expect("create repo dir");
        git_in(path, &["init", "-q"]);
        git_in(path, &["config", "user.email", "test@example.com"]);
        git_in(path, &["config", "user.name", "Test"]);
        std::fs::write(path.join("README.md"), "x").expect("seed file");
        git_in(path, &["add", "."]);
        git_in(path, &["commit", "-qm", "init"]);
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
            let outcome = attach_planned(&storage, &inst.id, &inst, plan, None);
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
        let rejected = attach_planned(&storage, &current.id, &current, pending, None);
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
        );
        assert!(rejected.is_err(), "a foreign generation must be refused");
        assert!(!plan.workspace_dir().exists());

        let outcome = attach_planned(&storage, &inst.id, &inst, plan, Some(generation))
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

    /// The rollback that matters: for a worktree session the primary is *moved*
    /// into the new workspace, so a later failure leaves `project_path` naming a
    /// directory that no longer exists unless the move is undone. Forced by
    /// occupying the added repo's target between `plan` and `execute`, which is
    /// exactly the window the two-phase split opens.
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

        // Occupy the added repo's target so `git worktree add` fails after the
        // session's own worktree has already been moved in.
        let blocker = plan.workspace_dir().join("frontend");
        std::fs::create_dir_all(&blocker).unwrap();
        std::fs::write(blocker.join("in-the-way.txt"), "x").unwrap();

        let Err(err) = execute(&inst, plan) else {
            panic!("the added repo's worktree cannot be created over a non-empty directory");
        };
        assert!(
            format!("{err:#}").contains("frontend"),
            "the error should name the repo that failed: {err:#}"
        );
        assert!(
            session_wt.join("wip.txt").exists(),
            "the session's worktree must be moved back, with its uncommitted work"
        );
        assert_eq!(
            std::fs::read_to_string(session_wt.join("wip.txt")).unwrap(),
            "in progress"
        );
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
            .workspace_info
            .repos
            .iter()
            .find(|r| r.name == "frontend")
            .expect("the attached repo is recorded");
        assert_eq!(added.base_branch_override, None);
        assert_eq!(added.diff_base_generation, 0);
    }

    /// `set-base` takes neither attach lock, so it can commit between the load
    /// and the commit. Installing the workspace built from the older row would
    /// revert the newer base and re-arm its consumed token.
    #[test]
    #[serial_test::serial]
    fn attach_refuses_when_the_diff_base_changed_mid_prepare() {
        struct BumpsBeforeCommit(Storage);
        impl crate::session::SessionStore for BumpsBeforeCommit {
            fn storage(&self) -> &Storage {
                &self.0
            }
            fn load(&self) -> anyhow::Result<Vec<Instance>> {
                self.0.load()
            }
            fn check_available(&self) -> anyhow::Result<()> {
                self.0.check_available()
            }
            fn configuration(
                &self,
                profile: Option<&str>,
            ) -> anyhow::Result<crate::session::config::Config> {
                self.0.configuration(profile)
            }
            fn commit(
                &self,
                mutation: &mut crate::session::SessionMutation<'_>,
            ) -> anyhow::Result<()> {
                self.0.update(|rows, _| {
                    rows[0].diff_base_generation += 1;
                    Ok(())
                })?;
                self.0.commit(mutation)
            }
            fn managed_capture_store_is_exclusive(
                &self,
                current: &Instance,
                backend: crate::agents::SessionCaptureBackend,
                current_store: &Path,
            ) -> anyhow::Result<bool> {
                self.0
                    .managed_capture_store_is_exclusive(current, backend, current_store)
            }
            fn commit_sandbox_checkpoint(
                &self,
                checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<
                    '_,
                >,
            ) -> anyhow::Result<()> {
                self.0.commit_sandbox_checkpoint(checkpoint)
            }
            fn migrate_sandbox_store(
                &self,
                id: &str,
                runtime: &crate::containers::ContainerRuntime,
            ) -> anyhow::Result<()> {
                self.0.migrate_sandbox_store(id, runtime)
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = isolated_profile(temp.path(), "attach-diff-race");
        let backend = temp.path().join("src/backend");
        let frontend = temp.path().join("src/frontend");
        init_repo(&backend);
        init_repo(&frontend);
        let mut inst = Instance::new("Plain", backend.to_str().unwrap());
        inst.diff_base_generation = 4;
        let plan = plan(&inst, "attach-diff-race", &frontend, ExistingBranch::Refuse)
            .expect("the attach itself is valid");
        let storage = Storage::open_unwatched("attach-diff-race").unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();

        let racing = BumpsBeforeCommit(Storage::open_unwatched("attach-diff-race").unwrap());
        let err = attach_planned(&racing, &inst.id, &inst, plan, None)
            .expect_err("a base that moved mid-prepare must refuse the attach");
        assert!(
            format!("{err:#}").contains("diff base changed"),
            "unexpected error: {err:#}"
        );
        let row = storage.load().unwrap().remove(0);
        assert_eq!(row.diff_base_generation, 5, "the newer generation survives");
        assert!(row.workspace_info.is_none());
    }

    #[test]
    fn repo_leaf_name_uses_the_main_repo_directory() {
        assert_eq!(repo_leaf_name(Path::new("/tmp/src/frontend")), "frontend");
        assert_eq!(repo_leaf_name(Path::new("/")), "repo");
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

    /// A plain in-place session gets a branch derived from its title, never the
    /// added repo's default branch: that one is checked out in the repo itself,
    /// so `git worktree add` would refuse it and attaching to an in-place
    /// session could never succeed.
    #[test]
    fn plain_session_branch_comes_from_the_title() {
        assert_eq!(
            branch_for_plain_session("Fix the auth bug"),
            "fix-the-auth-bug"
        );
        // Never empty, so the branch name is always valid.
        assert!(!branch_for_plain_session("").is_empty());
        assert!(!branch_for_plain_session("///").is_empty());
    }

    #[test]
    fn session_branch_prefers_worktree_then_workspace() {
        assert_eq!(session_branch(&workspace_instance()), Some("feature/abc"));

        let mut wt = Instance::new("WT", "/tmp/wt");
        wt.worktree_info = Some(WorktreeInfo {
            branch: "fix/xyz".to_string(),
            main_repo_path: "/tmp/src/backend".to_string(),
            managed_by_aoe: true,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        assert_eq!(session_branch(&wt), Some("fix/xyz"));

        // A plain in-place session has no aoe-created branch to mirror.
        assert_eq!(session_branch(&Instance::new("Plain", "/tmp/plain")), None);
    }
}
