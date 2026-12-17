//! Instance creation and cleanup utilities.
//!
//! This module provides shared logic for building new session instances,
//! used by both synchronous (TUI operations) and asynchronous (background poller) code paths.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use crate::time::Timestamp;
use anyhow::{bail, Result};

use super::path_identity::CleanupProtection;
use crate::containers;
use crate::git::error::GitError;
use crate::git::GitWorktree;

use super::{civilizations, Instance, SandboxInfo, WorkspaceInfo, WorkspaceRepo, WorktreeInfo};

/// Applies per-session launch values over the config defaults for
/// `instance.tool`. Empty strings and `None` count as unset. Command priority:
/// per-session > `agent_command_override` > `custom_agents` > the value already
/// on `instance`.
pub(crate) fn apply_agent_launch_config(
    instance: &mut Instance,
    session: &super::config::SessionConfig,
    extra_args: &str,
    command_override: &str,
    yolo_mode: Option<bool>,
) {
    let extra = match extra_args {
        "" => session
            .agent_extra_args
            .get(&instance.tool)
            .map_or("", String::as_str),
        set => set,
    };
    if !extra.is_empty() {
        instance.extra_args = extra.to_string();
    }

    let command = match command_override {
        "" => session.resolve_tool_command(&instance.tool),
        set => set.to_string(),
    };
    if !command.is_empty() {
        instance.command = command;
    }

    instance.yolo_mode = yolo_mode.unwrap_or(session.yolo_mode_default);
}

/// Parameters for creating a new session instance.
#[derive(Debug, Clone)]
pub struct InstanceParams {
    pub title: String,
    /// `title` was typed by the user, so the agent may be given it as its own session name.
    pub title_typed: bool,
    /// `title` came from the first message, whose `/` is prose, not a branch namespace.
    pub titled_by_prompt: bool,
    pub path: String,
    pub group: String,
    pub tool: String,
    pub worktree_enabled: bool,
    pub worktree_branch: Option<String>,
    pub create_new_branch: bool,
    /// Branch to base a freshly-created worktree branch on. Only honored
    /// when `create_new_branch` is true. `None` falls back to the
    /// repository's detected default branch. See #948.
    pub base_branch: Option<String>,
    pub sandbox: bool,
    /// The sandbox image to use; blank resolves to the configured default.
    pub sandbox_image: String,
    pub yolo_mode: bool,
    /// Additional environment entries for the container.
    /// `KEY` = pass through from host, `KEY=VALUE` = set explicitly.
    pub extra_env: Vec<String>,
    /// Host-only env for `host_hooks.before_start`; never enters the container.
    pub before_start_hook_env: Vec<String>,
    /// Extra arguments to append after the agent binary
    pub extra_args: String,
    /// Command override for the agent binary (replaces the default binary)
    pub command_override: String,
    /// Additional repository paths for multi-repo workspace mode
    pub extra_repo_paths: Vec<String>,
    /// Create the worktree inside a workspace directory even with no
    /// `extra_repo_paths`, so more projects can be attached later without
    /// moving the session's cwd. Requires worktree mode.
    pub workspace: bool,
    /// Per-repo base branches as `(selector, base)` pairs, from
    /// `aoe add --repo-base <selector>=<ref>` or the web wizard. The
    /// selector is a repo directory name or one of the paths in `path` /
    /// `extra_repo_paths`. Outranks `base_branch`, which stays the base for
    /// every repo that no pair names. See #3329.
    pub repo_base_branches: Vec<(String, String)>,
    /// Scratch session: ignore `path`, provision a fresh directory under
    /// `<app_dir>/scratch/<id>/`, and persist `instance.scratch = true` so
    /// the deletion path removes the directory. Mutually exclusive with
    /// worktree/workspace and with non-empty `extra_repo_paths`.
    pub scratch: bool,
    /// One-shot fork seed. When `Some`, the freshly-built instance is set up
    /// to fork its parent on first launch instead of starting fresh.
    pub fork_seed: Option<crate::session::ForkSeed>,
    pub generated_name: bool,
    pub no_submodules: bool,
    pub tie_workdir_to_name: bool,
    pub worktree_path_id: Option<String>,
    /// Id to give the new instance instead of a fresh one.
    pub session_id: Option<String>,
}

/// Result of building an instance, tracking what was created for cleanup purposes.
pub struct BuildResult {
    pub instance: Instance,
    /// Owned checkout or branch from single-worktree provisioning.
    pub created_worktree: Option<CreatedWorktree>,
    /// Workspace worktrees created during build (for cleanup)
    pub created_workspace_worktrees: Vec<CreatedWorktree>,
    /// Non-fatal warnings from worktree/workspace creation. Callers should
    /// surface these to the user (stale fetches etc.).
    pub warnings: Vec<String>,
}

pub(crate) struct InstancePlan {
    pub result: BuildResult,
    provisioning: Provisioning,
}

enum Provisioning {
    None,
    Scratch,
    Worktree {
        create_new_branch: bool,
        init_submodules: bool,
    },
    Workspace(WorkspacePlan),
}

impl InstancePlan {
    pub fn provision(mut self) -> std::result::Result<BuildResult, Box<BuildFailure>> {
        let outcome = (|| -> Result<()> {
            match self.provisioning {
                Provisioning::None => {}
                Provisioning::Scratch => {
                    super::scratch::provision_scratch_dir(&self.result.instance.id)?;
                }
                Provisioning::Worktree {
                    create_new_branch,
                    init_submodules,
                } => {
                    let instance = &mut self.result.instance;
                    let info = instance
                        .worktree_info
                        .as_mut()
                        .expect("worktree plan metadata");
                    let path = PathBuf::from(&instance.project_path);
                    let main_repo_path = PathBuf::from(&info.main_repo_path);
                    let git = GitWorktree::new(main_repo_path.clone())?
                        .with_init_submodules(init_submodules);
                    let mut created = crate::git::WorktreeCreation::default();
                    let outcome = git.create_worktree_tracked(
                        &info.branch,
                        &path,
                        create_new_branch,
                        info.base_branch.as_deref(),
                        &mut created,
                    );
                    if created.checkout_created || created.branch_created {
                        info.managed_by_aoe = true;
                        self.result.created_worktree = Some(CreatedWorktree {
                            path,
                            main_repo_path,
                            checkout_created: created.checkout_created,
                            owned_branch: created.branch_created.then(|| info.branch.clone()),
                        });
                    }
                    self.result.warnings.extend(outcome?);
                }
                Provisioning::Workspace(workspace) => {
                    workspace.provision(
                        self.result
                            .instance
                            .workspace_info
                            .as_mut()
                            .expect("workspace plan metadata"),
                        &mut self.result.created_workspace_worktrees,
                        &mut self.result.warnings,
                    )?;
                }
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => Ok(self.result),
            Err(error) => Err(Box::new(BuildFailure {
                result: self.result,
                error,
            })),
        }
    }
}

pub(crate) struct BuildFailure {
    pub result: BuildResult,
    pub error: anyhow::Error,
}

/// Owned artifacts from one worktree creation attempt.
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub main_repo_path: PathBuf,
    pub checkout_created: bool,
    /// Branch created by this build. `None` when attaching an existing branch.
    pub owned_branch: Option<String>,
}

/// Result of creating a multi-repo workspace.
pub struct WorkspaceResult {
    pub workspace_info: WorkspaceInfo,
    pub created_worktrees: Vec<CreatedWorktree>,
    pub workspace_path: PathBuf,
    /// Non-fatal warnings from worktree creation (e.g. stale fetches
    /// where the worktree itself was created successfully).
    pub warnings: Vec<String>,
}

/// Normalize a base-branch string, treating empty/whitespace as unset.
fn normalize_base(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve a repo's effective base branch with precedence:
/// explicit session base > per-project default > global/profile default.
/// `None` means "auto-detect the repo's default branch".
pub(crate) fn resolve_base_branch(
    session: Option<&str>,
    project: Option<&str>,
    global: Option<&str>,
) -> Option<String> {
    normalize_base(session)
        .or_else(|| normalize_base(project))
        .or_else(|| normalize_base(global))
}

/// Resolve one repo's effective base branch, consulting its registered
/// per-project default. The registry stores each project at its repo root, so
/// the lookup keys on `find_main_repo(repo_path)`; `repo_path` itself may be a
/// subdirectory or a worktree, which would miss a root-keyed entry. Precedence:
/// explicit session base > per-project default > global/profile default.
fn resolve_repo_base_branch(
    repo_path: &std::path::Path,
    session: Option<&str>,
    project_bases: &std::collections::HashMap<String, String>,
    global: Option<&str>,
) -> Option<String> {
    let main_repo =
        GitWorktree::find_main_repo(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
    let key = crate::session::projects::canonical_key(main_repo.to_string_lossy());
    let project = project_bases.get(&key).map(String::as_str);
    resolve_base_branch(session, project, global)
}

/// Match `(selector, base)` pairs to the repos a session is being built from.
///
/// A selector is either a repo's directory name (what every other surface
/// calls it: the diff panel, `aoe list --json`, `set-base --repo`) or the
/// literal path the caller passed. Returns a map keyed by the same `PathBuf`
/// the spec builder uses, so a lookup there is exact.
///
/// An unmatched or ambiguous selector is an error rather than a silent
/// no-op: a typo would otherwise fork the worktree from the wrong base and
/// only show up as a confusing diff much later. See #3329.
pub(crate) fn resolve_repo_base_selectors(
    repos: &[PathBuf],
    pairs: &[(String, String)],
) -> Result<std::collections::HashMap<PathBuf, String>> {
    let mut out = std::collections::HashMap::new();
    for (selector, base) in pairs {
        let sel = selector.trim();
        let Some(base) = normalize_base(Some(base)) else {
            bail!("No base branch given for repo '{}'", sel);
        };
        let matches: Vec<&PathBuf> = repos
            .iter()
            .filter(|p| {
                p.as_os_str() == sel
                    || p.file_name()
                        .is_some_and(|n| n == std::ffi::OsStr::new(sel))
            })
            .collect();
        match matches.as_slice() {
            [one] => {
                if out.insert((*one).clone(), base).is_some() {
                    bail!("Repo '{}' was given a base branch twice", sel);
                }
            }
            [] => {
                let known: Vec<String> = repos
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                    .collect();
                bail!(
                    "No repo named '{}' in this session. Available: {}",
                    sel,
                    known.join(", ")
                );
            }
            _ => bail!(
                "Repo name '{}' is ambiguous; pass the full path instead",
                sel
            ),
        }
    }
    Ok(out)
}

/// Map of canonical repo path to configured default base branch for every
/// registered project (global + profile) that sets one. Used to fill in the
/// per-project layer of `resolve_repo_base_branch` for the launch repo and any
/// extra repos when building a session.
pub(crate) fn project_base_branches(profile: &str) -> std::collections::HashMap<String, String> {
    use crate::session::projects::{load_global, load_profile};
    let (global, scoped) = load_global()
        .and_then(|g| Ok((g, load_profile(profile)?)))
        .unwrap_or_else(|e| {
            // Don't fork worktrees from the wrong base in silence: if the registry can't be read,
            // log it so the missing per-project defaults are explainable instead of mysterious.
            tracing::warn!(
                target: "session.create",
                "Failed to load project registry for base-branch defaults; \
                 repos fall back to the global default: {e}"
            );
            Default::default()
        });
    merge_base_branches(global, scoped)
}

/// Defaults keyed by repo root. A profile row shadows a global row at the same path first; unset
/// rows are then dropped, and rows collapsing to one root rank profile over global, then a
/// registration at the root itself over a linked-worktree alias.
fn merge_base_branches(
    global: Vec<crate::session::projects::Project>,
    scoped: Vec<crate::session::projects::Project>,
) -> std::collections::HashMap<String, String> {
    use crate::session::projects::{canonical_key, merge_project_scopes, ProjectScope};
    let mut best = std::collections::HashMap::<String, ((bool, bool), String)>::new();
    for p in merge_project_scopes(global, scoped, |p| canonical_key(&p.path)) {
        let Some(base) = p
            .default_base_branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        else {
            continue;
        };
        let key = project_root_key(&p.path);
        let rank = (
            p.scope == ProjectScope::Profile,
            canonical_key(&p.path) == key,
        );
        if best.get(&key).is_none_or(|(r, _)| rank > *r) {
            best.insert(key, (rank, base.to_string()));
        }
    }
    best.into_iter().map(|(k, (_, base))| (k, base)).collect()
}

/// Registry key for a project: its repo root, so a project registered at
/// `<proj>/.git` matches the `find_main_repo` lookup in `resolve_repo_base_branch`.
fn project_root_key(path: &str) -> String {
    let root = GitWorktree::find_main_repo(std::path::Path::new(path))
        .unwrap_or_else(|_| PathBuf::from(path));
    crate::session::projects::canonical_key(root.to_string_lossy())
}

/// One repository in a multi-repo workspace, paired with the base branch its
/// freshly-created worktree branch should fork from. `base_branch` is the
/// fully resolved value (`None` means auto-detect the repo's default branch);
/// callers apply the session > per-project > global precedence before building
/// this list.
pub struct WorkspaceRepoSpec {
    pub path: PathBuf,
    pub base_branch: Option<String>,
}

struct WorkspaceRepoPlan {
    repo_path: PathBuf,
    repo_name: String,
    main_repo_path: PathBuf,
    worktree_subdir: PathBuf,
    base_branch: Option<String>,
    created: crate::git::WorktreeCreation,
}

struct WorkspacePlan {
    workspace_path: PathBuf,
    branch: String,
    create_new_branch: bool,
    init_submodules: bool,
    repos: Vec<WorkspaceRepoPlan>,
}

/// Create a multi-repo workspace with worktrees for each repository.
///
/// Validates repo paths, detects name collisions, creates worktrees inside
/// a shared workspace directory, and rolls back on any error.
pub fn create_workspace(
    primary: &WorkspaceRepoSpec,
    extra_repos: &[WorkspaceRepoSpec],
    branch: &str,
    create_new_branch: bool,
    workspace_template: &str,
    init_submodules: bool,
) -> Result<WorkspaceResult> {
    let plan = plan_workspace(
        primary,
        extra_repos,
        branch,
        create_new_branch,
        workspace_template,
        init_submodules,
    )?;
    let mut result = WorkspaceResult {
        workspace_info: plan.info(),
        workspace_path: plan.workspace_path.clone(),
        created_worktrees: Vec::new(),
        warnings: Vec::new(),
    };
    if let Err(error) = plan.provision(
        &mut result.workspace_info,
        &mut result.created_worktrees,
        &mut result.warnings,
    ) {
        cleanup_workspace(
            &result.workspace_info,
            &result.created_worktrees,
            &CleanupProtection::default(),
        );
        return Err(error);
    }
    Ok(result)
}

fn plan_workspace(
    primary: &WorkspaceRepoSpec,
    extra_repos: &[WorkspaceRepoSpec],
    branch: &str,
    create_new_branch: bool,
    workspace_template: &str,
    init_submodules: bool,
) -> Result<WorkspacePlan> {
    let primary_main_repo = GitWorktree::find_main_repo(&primary.path)?;
    let primary_git_wt = GitWorktree::new(primary_main_repo)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let session_id_short = &session_id[..8];

    let workspace_path =
        primary_git_wt.compute_path(branch, workspace_template, session_id_short)?;

    // (canonicalized path, resolved base branch) for the primary repo followed by every extra repo.
    let all_repos: Vec<(PathBuf, Option<String>)> =
        std::iter::once((primary.path.clone(), primary.base_branch.clone()))
            .chain(extra_repos.iter().map(|r| {
                (
                    r.path.canonicalize().unwrap_or_else(|_| r.path.clone()),
                    r.base_branch.clone(),
                )
            }))
            .collect();

    // Check for duplicate repo directory names
    let mut seen_names = std::collections::HashSet::new();
    for (repo_path, _) in &all_repos {
        let name = repo_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "repo".to_string());
        if !seen_names.insert(name.clone()) {
            bail!(
                "Duplicate repository name '{}' in workspace\n\
                 Tip: Rename one of the directories to avoid the collision",
                name
            );
        }
    }

    let mut plans = Vec::with_capacity(all_repos.len());
    for (repo_path, base_branch) in &all_repos {
        if !GitWorktree::is_git_repo(repo_path) {
            bail!(
                "Path is not in a git repository: {}\n\
                 Tip: All --repo paths must be git repositories",
                repo_path.display()
            );
        }

        let main_repo_path_raw = GitWorktree::find_main_repo(repo_path)?;
        let main_repo_path = main_repo_path_raw
            .canonicalize()
            .unwrap_or(main_repo_path_raw);

        let repo_name = repo_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "repo".to_string());

        let worktree_subdir = workspace_path.join(&repo_name);

        plans.push(WorkspaceRepoPlan {
            repo_path: repo_path.clone(),
            repo_name,
            main_repo_path,
            worktree_subdir,
            base_branch: base_branch.clone(),
            created: crate::git::WorktreeCreation::default(),
        });
    }

    Ok(WorkspacePlan {
        workspace_path,
        branch: branch.to_string(),
        create_new_branch,
        init_submodules,
        repos: plans,
    })
}

impl WorkspacePlan {
    fn info(&self) -> WorkspaceInfo {
        WorkspaceInfo {
            branch: self.branch.clone(),
            workspace_dir: self.workspace_path.to_string_lossy().to_string(),
            repos: self
                .repos
                .iter()
                .map(|repo| WorkspaceRepo {
                    name: repo.repo_name.clone(),
                    source_path: repo.repo_path.to_string_lossy().to_string(),
                    branch: self.branch.clone(),
                    worktree_path: repo.worktree_subdir.to_string_lossy().to_string(),
                    main_repo_path: repo.main_repo_path.to_string_lossy().to_string(),
                    managed_by_aoe: false,
                    branch_preexisting: true,
                    base_branch: self
                        .create_new_branch
                        .then(|| repo.base_branch.clone())
                        .flatten(),
                    base_branch_override: None,
                    diff_base_generation: 0,
                })
                .collect(),
            created_at: Timestamp::now(),
            cleanup_on_delete: false,
        }
    }
    fn provision(
        self,
        info: &mut WorkspaceInfo,
        created_worktrees: &mut Vec<CreatedWorktree>,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let Self {
            workspace_path,
            branch,
            create_new_branch,
            init_submodules,
            repos: mut plans,
        } = self;
        if let Some(parent) = workspace_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(&workspace_path)?;
        info.cleanup_on_delete = true;
        let branch = branch.as_str();
        let parallel_results: Vec<std::result::Result<Vec<String>, String>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = plans
                    .iter_mut()
                    .map(|plan| {
                        scope.spawn(move || {
                            let git = GitWorktree::new(plan.main_repo_path.clone())
                                .map_err(|error| format!("{}: {error}", plan.repo_name))?
                                .with_init_submodules(init_submodules);
                            git.create_worktree_tracked(
                                branch,
                                &plan.worktree_subdir,
                                create_new_branch,
                                plan.base_branch.as_deref(),
                                &mut plan.created,
                            )
                            .map_err(|error| format!("{}: {error}", plan.repo_name))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| match handle.join() {
                        Ok(result) => result,
                        Err(_) => Err("worktree thread panicked".to_string()),
                    })
                    .collect()
            });
        let mut errors = Vec::new();
        for ((plan, result), repo) in plans.iter().zip(parallel_results).zip(&mut info.repos) {
            repo.managed_by_aoe = plan.created.checkout_created;
            repo.branch_preexisting = !plan.created.branch_created;
            if plan.created.checkout_created || plan.created.branch_created {
                created_worktrees.push(CreatedWorktree {
                    path: plan.worktree_subdir.clone(),
                    main_repo_path: plan.main_repo_path.clone(),
                    checkout_created: plan.created.checkout_created,
                    owned_branch: plan.created.branch_created.then(|| branch.to_string()),
                });
            }
            match result {
                Ok(output) => warnings.extend(output),
                Err(error) => errors.push(error),
            }
        }
        if errors.len() == 1 {
            bail!("Failed to create worktree for {}", errors.remove(0));
        }
        if !errors.is_empty() {
            bail!(
                "Failed to create worktrees ({} repos):\n  - {}",
                errors.len(),
                errors.join("\n  - ")
            );
        }
        Ok(())
    }
}

/// Why [`build_instance`] refused before doing any work, typed so a remote
/// caller can name the cause without the text.
#[derive(Debug, thiserror::Error)]
pub enum BuildRefusal {
    #[error("Container runtime is not installed. Please install a supported runtime to use sandbox mode.")]
    RuntimeNotInstalled,
    #[error("Container runtime daemon is not running. Please start a supported runtime to use sandbox mode.")]
    RuntimeNotRunning,
    #[error("Project path does not exist: {0}")]
    WorkingDirMissing(String),
}

/// Build an instance with all setup (worktree resolution, sandbox config).
///
/// This does NOT start the instance or create Docker containers - that happens
/// separately via `instance.start()`. This separation allows for proper cleanup
/// if starting fails.
pub fn build_instance(
    params: InstanceParams,
    existing_titles: &[&str],
    existing_branches: &[&str],
    profile: &str,
) -> Result<BuildResult> {
    plan_instance(
        params,
        SandboxReadiness::RequireRunning,
        existing_titles,
        existing_branches,
        profile,
    )?
    .provision()
    .map_err(|failure| {
        let protection = CleanupProtection::default();
        if let Some(worktree) = &failure.result.created_worktree {
            cleanup_created_worktree(worktree, "worktree", &protection);
        }
        if let Some(workspace) = &failure.result.instance.workspace_info {
            cleanup_workspace(
                workspace,
                &failure.result.created_workspace_worktrees,
                &protection,
            );
        }
        failure.error
    })
}

/// A checkout marked for purging is about to be removed, so no new session may take it.
pub(crate) fn ensure_not_purging(path: &std::path::Path) -> Result<()> {
    if crate::git::GitWorktree::is_within_purging(path) {
        bail!("Project path is being purged: {}", path.display());
    }
    Ok(())
}

pub(crate) fn generated_worktree_title(
    path: &Path,
    branch: &str,
    create_new_branch: bool,
    config: &super::Config,
    existing_titles: &[&str],
    path_id: &str,
) -> Result<String> {
    let git = GitWorktree::find_main_repo(path).and_then(GitWorktree::new)?;
    let branch = git_sanitize_branch_name(branch);
    let attaching = !create_new_branch
        && git
            .list_worktrees()?
            .iter()
            .any(|entry| entry.branch.as_deref() == Some(branch.as_str()));
    let template = if GitWorktree::is_bare_repo(&git.repo_path) {
        &config.worktree.bare_repo_path_template
    } else {
        &config.worktree.path_template
    };
    civilizations::generate_random_title_filtered(existing_titles, |candidate| {
        !attaching
            && git
                .compute_path(
                    &super::worktree_edit::worktree_leaf_from_title(candidate),
                    template,
                    path_id,
                )
                .is_ok_and(|path| path.exists())
    })
    .ok_or_else(|| {
        anyhow::anyhow!("Could not generate a unique worktree name; pass --title instead")
    })
}

pub(crate) enum SandboxReadiness {
    RequireRunning,
    InstalledOnly,
}

pub(crate) fn plan_instance(
    params: InstanceParams,
    sandbox_readiness: SandboxReadiness,
    existing_titles: &[&str],
    existing_branches: &[&str],
    profile: &str,
) -> Result<InstancePlan> {
    // Host-only agents cannot run in a sandbox or use worktrees.
    let is_host_only = crate::agents::get_agent(&params.tool).is_some_and(|a| a.host_only);
    if is_host_only && params.sandbox {
        bail!(
            "{} can only run on the host, not in a sandbox.",
            params.tool
        );
    }
    if is_host_only && params.worktree_enabled {
        bail!("{} does not support worktree mode.", params.tool);
    }

    if params.scratch {
        if params.worktree_enabled {
            bail!("Cannot combine --scratch with worktree mode");
        }
        if !params.extra_repo_paths.is_empty() {
            bail!("Cannot combine --scratch with extra repository paths");
        }
        if params.workspace {
            bail!("Cannot combine --scratch with workspace mode");
        }
    }
    if params.workspace && !params.worktree_enabled {
        bail!("Workspace mode requires worktree mode");
    }

    if params.sandbox {
        let runtime = containers::get_container_runtime();
        if !runtime.is_available() {
            return Err(BuildRefusal::RuntimeNotInstalled.into());
        }
        if matches!(sandbox_readiness, SandboxReadiness::RequireRunning)
            && !runtime.is_daemon_running()
        {
            return Err(BuildRefusal::RuntimeNotRunning.into());
        }
    }

    // Scratch sessions use only global and profile settings.
    let config_path = if params.scratch {
        std::path::PathBuf::new()
    } else {
        std::path::PathBuf::from(&params.path)
    };
    let mut config = super::config::repo_config::resolve_config_with_repo(profile, &config_path)?;
    let overridden = config
        .session
        .agent_command_override
        .get(&params.tool)
        .is_some_and(|command| !command.trim().is_empty());
    if !overridden && crate::agents::get_agent(&params.tool).is_none() {
        let declared = crate::plugin::agent_integration::declared_agent(
            crate::plugin::registry(),
            &params.tool,
            config
                .session
                .custom_agents
                .iter()
                .filter(|(_, command)| !command.trim().is_empty())
                .map(|(name, _)| name.as_str()),
        );
        if declared.as_ref().is_some_and(|agent| {
            agent
                .contribution()
                .launch
                .as_ref()
                .is_some_and(|launch| launch.host_only)
        }) {
            if params.sandbox {
                bail!(
                    "{} can only run on the host, not in a sandbox.",
                    params.tool
                );
            }
            if params.worktree_enabled {
                bail!("{} does not support worktree mode.", params.tool);
            }
        }
    }
    if params.no_submodules {
        config.worktree.init_submodules = false;
    }

    let mut final_path = if params.scratch {
        // Scratch paths depend on the instance ID.
        String::new()
    } else {
        PathBuf::from(&params.path)
            .canonicalize()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| params.path.clone())
    };

    let mut worktree_info = None;
    let mut provisioning = Provisioning::None;
    let mut workspace_info = None;
    let mut warnings: Vec<String> = Vec::new();
    let taken_branches = collect_taken_branches_for_derived_dedupe(
        existing_branches,
        &params.path,
        &params.extra_repo_paths,
        params.worktree_enabled,
        params.create_new_branch,
        params.scratch,
    );
    anyhow::ensure!(
        !params.generated_name || params.worktree_enabled,
        "Generated names require a worktree branch"
    );
    let worktree_path_id = if params.worktree_enabled {
        let id = params
            .worktree_path_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        anyhow::ensure!(
            uuid::Uuid::parse_str(&id).is_ok(),
            "Invalid worktree path identity"
        );
        id
    } else {
        String::new()
    };
    let final_title = if params.generated_name && params.title.trim().is_empty() {
        generated_worktree_title(
            Path::new(&params.path),
            params.worktree_branch.as_deref().unwrap_or_default(),
            params.create_new_branch,
            &config,
            existing_titles,
            &worktree_path_id[..8],
        )?
    } else {
        resolve_title(
            &params.title,
            params.worktree_branch.as_deref(),
            params.worktree_enabled,
            existing_titles,
            &taken_branches,
        )?
    };
    let branch_source = resolve_worktree_branch(
        params.worktree_enabled,
        params.worktree_branch.as_deref(),
        &final_title,
        params.titled_by_prompt,
    );

    let effective_worktree_branch: Option<String> = match branch_source {
        None => None,
        Some(BranchSource::Explicit(name)) => Some(name),
        Some(BranchSource::Derived(name)) => {
            if params.create_new_branch {
                Some(dedupe_branch_name(&name, &taken_branches))
            } else {
                Some(name)
            }
        }
    };

    if let Some(branch) = &effective_worktree_branch {
        if params.workspace || !params.extra_repo_paths.is_empty() {
            let primary_path = PathBuf::from(&params.path)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(&params.path));

            let session_base = params.base_branch.as_deref();
            let global_default = config.worktree.default_base_branch.as_deref();
            let project_bases = project_base_branches(profile);

            // An explicit per-repo base outranks every shared layer, which is the point: one repo
            // forks from develop while the others fork from their own epic branches.
            let mut all_paths = vec![primary_path.clone()];
            all_paths.extend(params.extra_repo_paths.iter().map(PathBuf::from));
            let per_repo = resolve_repo_base_selectors(&all_paths, &params.repo_base_branches)?;
            let base_for = |path: &PathBuf| {
                per_repo.get(path).cloned().or_else(|| {
                    // Every repo, including the launch repo, otherwise forks from its own
                    // registered per-project default when no explicit session base is given.
                    resolve_repo_base_branch(path, session_base, &project_bases, global_default)
                })
            };

            let primary = WorkspaceRepoSpec {
                base_branch: base_for(&primary_path),
                path: primary_path,
            };
            let extra_repos: Vec<WorkspaceRepoSpec> = params
                .extra_repo_paths
                .iter()
                .map(|p| {
                    let path = PathBuf::from(p);
                    WorkspaceRepoSpec {
                        base_branch: base_for(&path),
                        path,
                    }
                })
                .collect();

            let workspace = plan_workspace(
                &primary,
                &extra_repos,
                branch,
                params.create_new_branch,
                &config.worktree.workspace_path_template,
                config.worktree.init_submodules,
            )?;

            final_path = workspace.workspace_path.to_string_lossy().to_string();
            workspace_info = Some(workspace.info());
            provisioning = Provisioning::Workspace(workspace);
        } else {
            let path = PathBuf::from(&params.path);
            if !GitWorktree::is_git_repo(&path) {
                // Typed error (not a bare `bail!` string) so the web handler's whitelist forwards
                // an actionable message instead of the opaque "Failed to create session".
                return Err(anyhow::Error::new(GitError::NotAGitRepo).context(format!(
                    "Worktree mode requires a git repository, but this path is not one: {}\n\
                     Tip: start an in-place session (no worktree) here, or point at a git repository.",
                    path.display()
                )));
            }
            let main_repo_path_raw = GitWorktree::find_main_repo(&path)?;
            let main_repo_path = main_repo_path_raw
                .canonicalize()
                .unwrap_or(main_repo_path_raw);
            let git_wt = GitWorktree::new(main_repo_path.clone())?
                .with_init_submodules(config.worktree.init_submodules);

            // Choose appropriate template based on repo type (bare vs regular)
            // Use main_repo_path (not path) to correctly detect bare repos when running from a worktree
            let is_bare = GitWorktree::is_bare_repo(&main_repo_path);
            let template = if is_bare {
                &config.worktree.bare_repo_path_template
            } else {
                &config.worktree.path_template
            };

            if !params.create_new_branch {
                let existing_worktrees = git_wt.list_worktrees()?;
                if let Some(existing) = existing_worktrees
                    .iter()
                    .find(|wt| wt.branch.as_deref() == Some(branch))
                {
                    final_path = existing.path.to_string_lossy().to_string();
                    worktree_info = Some(WorktreeInfo {
                        branch: branch.clone(),
                        main_repo_path: main_repo_path.to_string_lossy().to_string(),
                        managed_by_aoe: false,
                        created_at: Timestamp::now(),
                        base_branch: None,
                    });
                } else {
                    let leaf = if params.generated_name
                        || (params.tie_workdir_to_name && config.session.tie_workdir_to_name)
                    {
                        super::worktree_edit::worktree_leaf_from_title(&final_title)
                    } else {
                        branch.clone()
                    };
                    let worktree_path =
                        git_wt.compute_path(&leaf, template, &worktree_path_id[..8])?;
                    if worktree_path.exists() {
                        return Err(GitError::WorktreeAlreadyExists(worktree_path).into());
                    }

                    provisioning = Provisioning::Worktree {
                        create_new_branch: false,
                        init_submodules: config.worktree.init_submodules,
                    };

                    final_path = worktree_path.to_string_lossy().to_string();
                    worktree_info = Some(WorktreeInfo {
                        branch: branch.clone(),
                        main_repo_path: main_repo_path.to_string_lossy().to_string(),
                        managed_by_aoe: false,
                        created_at: Timestamp::now(),
                        base_branch: None,
                    });
                }
            } else {
                let leaf = if params.generated_name
                    || (params.tie_workdir_to_name && config.session.tie_workdir_to_name)
                {
                    super::worktree_edit::worktree_leaf_from_title(&final_title)
                } else {
                    branch.clone()
                };
                let worktree_path = git_wt.compute_path(&leaf, template, &worktree_path_id[..8])?;

                if worktree_path.exists() {
                    return Err(GitError::WorktreeAlreadyExists(worktree_path.clone()).into());
                }

                // One repo, so a per-repo base can only name this one.
                let per_repo = resolve_repo_base_selectors(
                    std::slice::from_ref(&main_repo_path),
                    &params.repo_base_branches,
                )?;
                // The launch repo otherwise forks from its registered per-project default when no
                // explicit session base is given (then global/profile, then auto-detect).
                let project_bases = project_base_branches(profile);
                let base = per_repo.get(&main_repo_path).cloned().or_else(|| {
                    resolve_repo_base_branch(
                        &main_repo_path,
                        params.base_branch.as_deref(),
                        &project_bases,
                        config.worktree.default_base_branch.as_deref(),
                    )
                });

                provisioning = Provisioning::Worktree {
                    create_new_branch: true,
                    init_submodules: config.worktree.init_submodules,
                };

                final_path = worktree_path.to_string_lossy().to_string();
                worktree_info = Some(WorktreeInfo {
                    branch: branch.clone(),
                    main_repo_path: main_repo_path.to_string_lossy().to_string(),
                    managed_by_aoe: false,
                    created_at: Timestamp::now(),
                    base_branch: base,
                });
            }
        }
    }

    // Only borrowed paths must already exist during preparation.
    if !params.scratch && matches!(provisioning, Provisioning::None) {
        let final_path_buf = PathBuf::from(&final_path);
        if !final_path_buf.exists() {
            return Err(BuildRefusal::WorkingDirMissing(final_path.to_string()).into());
        }
        if !final_path_buf.is_dir() {
            bail!("Project path is not a directory: {}", final_path);
        }
        ensure_not_purging(&final_path_buf)?;
    }

    let mut instance = Instance::new(&final_title, &final_path);
    if let Some(id) = params.session_id.clone() {
        instance.id = id;
    }
    instance.first_launch_names_agent = params.title_typed;
    if params.scratch {
        let dir = super::scratch::scratch_path(&instance.id)?;
        provisioning = Provisioning::Scratch;
        instance.project_path = dir.to_string_lossy().to_string();
        instance.scratch = true;
    }
    instance.group_path = params.group;
    instance.tool = params.tool.clone();
    instance.detect_as = config
        .session
        .agent_detect_as
        .get(&params.tool)
        .cloned()
        .unwrap_or_default();
    instance.command = crate::agents::get_agent(&params.tool)
        .filter(|a| a.set_default_command)
        .map(|a| a.binary.to_string())
        .unwrap_or_default();
    if let Some(notice) =
        crate::agents::get_agent(&params.tool).and_then(crate::agents::AgentDef::lifecycle_notice)
    {
        warnings.push(format!("{} is {notice}", params.tool));
        tracing::warn!(target: "session.builder", "agent '{}' is {notice}", params.tool);
    }
    instance.worktree_info = worktree_info;
    instance.workspace_info = workspace_info;
    apply_agent_launch_config(
        &mut instance,
        &config.session,
        &params.extra_args,
        &params.command_override,
        Some(params.yolo_mode),
    );
    if instance.command.trim().is_empty()
        && crate::agents::get_agent(&params.tool).is_none()
        && params.tool != crate::acp::quickstart::BUNDLED_AGENT
    {
        bail!(
            "No launch command resolved for custom agent '{}'. Config may have changed since validation.",
            params.tool
        );
    }

    if params.sandbox {
        // Surface env-resolution warnings up-front.
        let effective_env: &[String] = if params.extra_env.is_empty() {
            &config.sandbox.environment
        } else {
            &params.extra_env
        };
        warnings.extend(crate::session::validate_env_entries(effective_env));
        warnings.extend(
            crate::session::validate_env_entries(&params.before_start_hook_env)
                .into_iter()
                .map(|w| w.replace("empty in the container", "skipped by the host hook")),
        );

        instance.sandbox_info = Some(SandboxInfo {
            enabled: true,
            container_id: None,
            image: config.sandbox.resolve_image(Some(&params.sandbox_image)),
            container_name: containers::DockerContainer::generate_name(&instance.id),
            extra_env: if params.extra_env.is_empty() {
                None
            } else {
                Some(params.extra_env.clone())
            },
            custom_instruction: config.sandbox.custom_instruction.clone(),
            before_start_env: Vec::new(),
            before_start_hook_env: params.before_start_hook_env.clone(),
            provider: None,
            container_workdir: None,
            workspace_root_identity: None,
        });
    }

    if let Some(seed) = params.fork_seed {
        match seed {
            crate::session::ForkSeed::Terminal {
                parent,
                child_session_id,
                unattributed_parent_agent,
            } => crate::session::fork::apply_terminal_fork_seed(
                &mut instance,
                &config.session,
                profile,
                *parent,
                child_session_id,
                unattributed_parent_agent.as_deref(),
            )?,
            crate::session::ForkSeed::Structured {
                parent_acp_session_id,
            } => {
                // Structured fork: force the structured view, seed the parent for the ACP
                // session/fork handshake, and replay history into the (empty) event store on first
                // connect.
                instance.view = crate::session::View::Structured;
                instance.fork_pending = Some(parent_acp_session_id);
                instance.import_pending = Some(true);
            }
        }
    }

    CleanupProtection::new([&instance])?;

    Ok(InstancePlan {
        result: BuildResult {
            instance,
            created_worktree: None,
            created_workspace_worktrees: Vec::new(),
            warnings,
        },
        provisioning,
    })
}

/// Remove a worktree and then its build-owned branch. The branch stays intact
/// when worktree removal fails because Git still considers it checked out.
fn cleanup_created_worktree(
    created: &CreatedWorktree,
    label: &str,
    protection: &CleanupProtection,
) {
    if !created.checkout_created {
        if let Err(error) = cleanup_unchecked_out_branch(created, std::iter::once(protection)) {
            tracing::warn!(target: "session.create", "Failed to clean up {label} branch: {error}");
        }
        return;
    }
    if protection.references_path(&created.path) {
        tracing::debug!(
            target: "session.create",
            path = %created.path.display(),
            "Preserving {label} referenced by the persisted uniqueness winner"
        );
        return;
    }
    let Ok(worktree) = GitWorktree::new(created.main_repo_path.clone()) else {
        return;
    };
    if let Err(error) = worktree.remove_worktree(&created.path, false) {
        tracing::warn!(target: "session.create", "Failed to clean up {label}: {error}");
        return;
    }
    if let Some(branch) = created
        .owned_branch
        .as_deref()
        .filter(|branch| !protection.references_branch(&created.main_repo_path, branch))
    {
        if let Err(error) = worktree.delete_branch(branch) {
            tracing::warn!(target: "session.create", branch, "Failed to clean up branch: {error}");
        }
    }
}

pub(crate) fn cleanup_unchecked_out_branch<'a>(
    created: &CreatedWorktree,
    mut protection: impl Iterator<Item = &'a CleanupProtection>,
) -> Result<()> {
    let Some(branch) = created.owned_branch.as_deref() else {
        return Ok(());
    };
    if protection.any(|owner| owner.references_branch(&created.main_repo_path, branch)) {
        return Ok(());
    }
    let git = GitWorktree::new(created.main_repo_path.clone())?;
    if git.protected_default_branch_names()?.contains(branch) {
        return Ok(());
    }
    anyhow::ensure!(
        git.worktree_path_for_branch(branch)?.is_none(),
        "Creation branch cleanup refused a registered checkout"
    );
    git.delete_branch(branch)?;
    Ok(())
}

fn cleanup_workspace(
    info: &WorkspaceInfo,
    created: &[CreatedWorktree],
    protection: &CleanupProtection,
) {
    for worktree in created {
        cleanup_created_worktree(worktree, "workspace worktree", protection);
    }
    if info.cleanup_on_delete && !protection.references_path(Path::new(&info.workspace_dir)) {
        // Retain anything that worktree cleanup could not safely remove.
        let _ = std::fs::remove_dir(&info.workspace_dir);
    }
}

/// Clean up resources created during a failed or cancelled instance build.
///
/// Stop the losing build before cleanup; retain resources referenced by `protected_owner`.
pub fn cleanup_instance(
    instance: &Instance,
    created_worktree: Option<&CreatedWorktree>,
    created_workspace_worktrees: &[CreatedWorktree],
    protected_owner: Option<&Instance>,
) {
    let protection = CleanupProtection::new(protected_owner);
    if let Err(error) = instance.kill_all_tmux_sessions_without_lifecycle_row() {
        tracing::warn!(target: "session.create", session_id = %instance.id, %error, "Runtime teardown failed; build resources retained");
        return;
    }

    if let Some(sandbox) = &instance.sandbox_info {
        if sandbox.enabled {
            // Release the bind mount before filesystem cleanup.
            let container = containers::DockerContainer::from_session_id(&instance.id);
            if let containers::Teardown::Failed(e) = container.teardown(&instance.id) {
                tracing::warn!(target: "session.create", "Failed to clean up container: {}", e);
                return;
            }
        }
    }
    let protection = match protection {
        Ok(protection) => protection,
        Err(error) => {
            tracing::warn!(target: "session.create", session_id = %instance.id, %error, "Resource ownership unavailable; build resources retained");
            return;
        }
    };

    // Recursive scratch cleanup is restricted to the app namespace.
    if instance.scratch {
        let scratch_path = PathBuf::from(&instance.project_path);
        if !protection.references_path(&scratch_path)
            && super::scratch::is_scratch_path(&scratch_path)
        {
            if let Err(e) = std::fs::remove_dir_all(&scratch_path) {
                tracing::warn!(
                    target: "session.create",
                    "Failed to clean up scratch dir: {}",
                    e
                );
            }
        }
    }

    if let Some(worktree) = created_worktree {
        cleanup_created_worktree(worktree, "worktree", &protection);
    }

    if let Some(workspace) = &instance.workspace_info {
        cleanup_workspace(workspace, created_workspace_worktrees, &protection);
    }
}

/// Structured-view (ACP) helpers for the TUI create paths. The web create
/// path does the equivalent inline in `src/server/api/sessions/create.rs` (it also
/// handles explicit agent / model / import fields the TUI wizard doesn't
/// expose), and the CLI in `src/cli/add.rs` with bail-vs-downgrade semantics
/// keyed on how explicit the user's flag was. Keep the three in sync.
pub mod structured {
    use super::Instance;

    /// True when `tool` can back a structured-view session: it resolves in
    /// the ACP agent registry, the resolved config declares a parsable
    /// `[session.agent_acp_cmd]` command for it, or it is a custom agent that
    /// inherits a registry-backed base through `[session.agent_detect_as]`
    /// (e.g. a Claude wrapper that only overrides profile/oauth locations).
    /// Mirrors the server create path's capability re-validation; deliberately
    /// NOT the configured-default fallback (`pick_acp_agent_name`), which
    /// would make every tool look capable.
    pub fn tool_acp_capable(tool: &str, config: &crate::session::Config) -> bool {
        crate::acp::agent_registry::AgentRegistry::with_defaults()
            .for_tool(tool)
            .is_some()
            || config
                .session
                .agent_acp_cmd
                .get(tool)
                .is_some_and(|cmd| crate::acp::AgentSpec::from_acp_cmd(tool, cmd).is_ok())
            || crate::acp::inherited_acp_base(tool, &config.session.agent_detect_as).is_some()
    }

    /// Why a structured-view choice is refused before anything is provisioned.
    #[derive(Debug, PartialEq, Eq)]
    pub enum StructuredChoiceError {
        NotCapable(String),
        AdapterMissing(String),
    }

    impl std::fmt::Display for StructuredChoiceError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NotCapable(msg) | Self::AdapterMissing(msg) => f.write_str(msg),
            }
        }
    }
    impl std::error::Error for StructuredChoiceError {}

    /// The session a structured-view choice is checked for.
    pub struct StructuredChoice<'a> {
        pub tool: &'a str,
        /// An explicit ACP agent overriding `tool`, as the web create's `agent_name`.
        pub agent_name: Option<&'a str>,
        /// The session's own command, as the web create's `command_override`;
        /// empty uses the configured one.
        pub command_override: &'a str,
        pub sandboxed: bool,
        /// Where the session launches, or `None` while that directory doesn't exist yet
        /// (a worktree, scratch or multi-repo session checked before provisioning).
        pub project_path: Option<&'a std::path::Path>,
        /// Whether a preparation hook runs before launch, or awaits the user's trust decision,
        /// and so may install the adapter; see [`preparation_hooks_apply`]. Asked only when the
        /// adapter can't be found, so a normal create skips the repository trust read.
        pub preparation_hooks: &'a dyn Fn() -> bool,
    }

    /// Whether an `on_create` or `on_launch` hook will run before a create in `project_path`
    /// launches, or is waiting on the user's trust decision. `profile_hooks` must be the
    /// profile's own, without the repository's, which count only under `trust_hooks` (the
    /// create's decision; `Some(false)` skips them). `on_create` doesn't count under
    /// `skip_on_create`.
    pub fn preparation_hooks_apply(
        profile_hooks: &crate::session::HooksConfig,
        project_path: &std::path::Path,
        scratch: bool,
        trust_hooks: Option<bool>,
        skip_on_create: bool,
    ) -> bool {
        use crate::session::config::repo_config::{check_repo_trust, TrustSurface};
        let prepares = |hooks: &crate::session::HooksConfig| {
            (!skip_on_create && !hooks.on_create.is_empty()) || !hooks.on_launch.is_empty()
        };
        if prepares(profile_hooks) {
            return true;
        }
        if scratch {
            return false;
        }
        match check_repo_trust(project_path).map(|trust| trust.hooks) {
            Ok(TrustSurface::Trusted(hooks)) => prepares(&hooks),
            Ok(TrustSurface::NeedsTrust { config: hooks, .. }) => {
                trust_hooks != Some(false) && prepares(&hooks)
            }
            _ => false,
        }
    }

    /// Pre-create validation for an explicit structured-view choice, run BEFORE any worktree,
    /// scratch or container is provisioned so a refusal can't orphan resources. A sandboxed
    /// session is not checked: its adapter runs inside the container, which bundles it.
    pub fn validate_structured_choice(
        choice: &StructuredChoice<'_>,
        config: &crate::session::Config,
    ) -> Result<(), StructuredChoiceError> {
        validate_structured_choice_with(
            choice,
            config,
            &crate::session::environment::resolve_host_environment_pairs(&config.environment),
            std::env::var_os("PATH").as_deref(),
        )
    }

    /// `host_environment` is `config.environment` resolved, passed in so a caller checking
    /// several agents resolves it once.
    pub(super) fn validate_structured_choice_with(
        choice: &StructuredChoice<'_>,
        config: &crate::session::Config,
        host_environment: &[(String, String)],
        inherited_path: Option<&std::ffi::OsStr>,
    ) -> Result<(), StructuredChoiceError> {
        let agent = choice
            .agent_name
            .filter(|name| !name.is_empty())
            .unwrap_or(choice.tool);
        if !tool_acp_capable(agent, config) {
            return Err(StructuredChoiceError::NotCapable(format!(
                "tool `{agent}` is not ACP-capable: it has no agent registry entry and no \
                 [session.agent_acp_cmd] command. Run `aoe acp doctor` to see configured \
                 agents, or turn Structured off for a terminal session."
            )));
        }
        if choice.sandboxed {
            return Ok(());
        }
        let command = launched_adapter(choice, agent, config)?;
        if adapter_reachable_with(
            &command,
            choice.project_path,
            config,
            host_environment,
            inherited_path,
        ) || (choice.preparation_hooks)()
        {
            return Ok(());
        }
        if let Some(reason) = pinned_block(&command, config, host_environment) {
            return Err(StructuredChoiceError::AdapterMissing(format!(
                "{reason}. Or turn Structured off for a terminal session."
            )));
        }
        let hint = crate::acp::install_hints::install_hint_for(&command)
            .unwrap_or("install via your package manager and retry");
        Err(StructuredChoiceError::AdapterMissing(format!(
            "ACP adapter `{command}` is not installed or not on $PATH. Install: {hint}. \
             Or run `aoe acp doctor --fix`, or turn Structured off for a terminal session."
        )))
    }

    /// The adapter command a create of `choice` launches on the host.
    fn launched_adapter(
        choice: &StructuredChoice<'_>,
        agent: &str,
        config: &crate::session::Config,
    ) -> Result<String, StructuredChoiceError> {
        // Check the adapter a spawn runs: the picker's key, which `agent_acp_cmd` and
        // `agent_detect_as` can resolve to a different row than the tool's own name.
        let registry = crate::acp::agent_registry::AgentRegistry::with_defaults();
        let picked = crate::acp::pick_acp_agent_name(
            &registry,
            &config.session,
            &config.acp,
            choice.tool,
            choice.agent_name,
        );
        let resolved = registry
            .resolve_spec(&picked, &config.session)
            .map_err(|e| {
                StructuredChoiceError::NotCapable(format!("cannot start `{picked}`: {e}"))
            })?
            .ok_or_else(|| {
                StructuredChoiceError::NotCapable(format!(
                    "tool `{agent}` is not ACP-capable: its agent registry entry changed while \
                     it was checked. Try again."
                ))
            })?;
        let (mut spec, spec_from_registry) = (resolved.spec, resolved.from_registry);
        // The spawn runs the session's command in place of an adapter that is the
        // agent's own CLI, so check what it will launch.
        let command = match choice.command_override.trim() {
            "" => config.session.resolve_tool_command(choice.tool),
            command => command.to_string(),
        };
        if let Some(ovr) = crate::acp::supervisor::command_override_for_spawn(choice.tool, &command)
        {
            crate::acp::supervisor::apply_agent_command_override(
                &picked,
                spec_from_registry,
                &ovr,
                &mut spec,
            )
            .map_err(|e| {
                StructuredChoiceError::NotCapable(format!("invalid command for `{agent}`: {e}"))
            })?;
        }
        Ok(spec.command)
    }

    /// Whether `agent` is ACP-capable and its adapter passes the create check, for the agent
    /// list. No launch directory is searched, so relative PATH entries pass and the list is
    /// never stricter than a create. `preparation_hooks` is the create's hook question.
    pub fn adapter_installed(
        agent: &str,
        config: &crate::session::Config,
        host_environment: &[(String, String)],
        preparation_hooks: &dyn Fn() -> bool,
    ) -> bool {
        let choice = StructuredChoice {
            tool: agent,
            agent_name: None,
            command_override: "",
            sandboxed: false,
            project_path: None,
            preparation_hooks,
        };
        validate_structured_choice_with(
            &choice,
            config,
            host_environment,
            std::env::var_os("PATH").as_deref(),
        )
        .is_ok()
    }

    /// Whether the adapter can launch, judged as the runner does: the daemon's lookup, or the
    /// configured PATH searched from the session's directory. Given the benefit of the doubt
    /// when that can't be known yet: any `before_session` hook may install it or set PATH at
    /// spawn, and a relative PATH entry resolves in a directory that hooks may still fill.
    pub fn adapter_reachable(
        command: &str,
        project_path: Option<&std::path::Path>,
        config: &crate::session::Config,
    ) -> bool {
        adapter_reachable_with(
            command,
            project_path,
            config,
            &crate::session::environment::resolve_host_environment_pairs(&config.environment),
            std::env::var_os("PATH").as_deref(),
        )
    }

    /// Why a pinned adapter can't start here, `None` for one that can or isn't pinned.
    fn pinned_block(
        command: &str,
        config: &crate::session::Config,
        host_environment: &[(String, String)],
    ) -> Option<String> {
        crate::acp::adapters::is_bundled(command).then_some(())?;
        // As at spawn: an inherited CLI override counts, and the configured pairs win.
        let mut environment = crate::session::environment::inherited_host_env_for(config);
        environment.extend_from_slice(host_environment);
        crate::acp::adapters::pinned_launch_block(
            command,
            &environment,
            config.acp.auto_install_adapters,
        )
    }

    fn adapter_reachable_with(
        command: &str,
        project_path: Option<&std::path::Path>,
        config: &crate::session::Config,
        host_environment: &[(String, String)],
        inherited_path: Option<&std::ffi::OsStr>,
    ) -> bool {
        use crate::acp::acp_client::{is_bare_command, on_agent_path, resolve_agent_command};
        if !config.host_hooks.before_session.is_empty() {
            return true;
        }
        if !is_bare_command(command) {
            let path = std::path::Path::new(command);
            if command.contains("${aoe_data_dir}") || path.is_absolute() {
                return crate::acp::command_lookup::command_present(command);
            }
            // Spawned from the project, so a relative path resolves there; a launch
            // directory that doesn't exist yet may still gain it.
            return command.contains("${")
                || project_path.is_none_or(|cwd| !cwd.is_dir() || cwd.join(path).exists());
        }
        if crate::acp::adapters::is_bundled(command) {
            return pinned_block(command, config, host_environment).is_none();
        }
        let app_dir = crate::session::get_app_dir().ok();
        if resolve_agent_command(command, app_dir.as_deref()).is_ok() {
            return true;
        }
        match project_path {
            Some(cwd) => on_agent_path(command, cwd, host_environment, inherited_path),
            None => {
                let agent_path = host_environment
                    .iter()
                    .rev()
                    .find(|(key, _)| key == "PATH")
                    .map(|(_, path)| std::ffi::OsString::from(path))
                    .or_else(|| inherited_path.map(std::ffi::OsStr::to_os_string));
                agent_path
                    .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.is_relative()))
                    || on_agent_path(
                        command,
                        std::path::Path::new("/"),
                        host_environment,
                        inherited_path,
                    )
            }
        }
    }

    /// Apply a validated structured-view choice to a freshly-built instance:
    /// set the persisted view and pin the per-agent default model, the same
    /// post-build step the web create handler runs. Re-validates capability
    /// defensively (downgrading to terminal with a warning) so a caller that
    /// skipped [`validate_structured_choice`] can't persist a structured
    /// session no agent can serve.
    pub fn apply_structured_choice(instance: &mut Instance) {
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &instance.source_profile,
            instance.repo_config_path(),
        );
        if !tool_acp_capable(&instance.tool, &config) {
            tracing::warn!(
                target: "session.create",
                session = %instance.id,
                tool = %instance.tool,
                "structured view requested for non-ACP tool; keeping terminal view"
            );
            return;
        }
        instance.view = crate::session::View::Structured;
        // Pin the per-agent default model so the composer shows it and the session stays on it
        // (mirrors the CLI and web create paths).
        let defaults = config.acp.acp_defaults_for(&instance.tool);
        instance.agent_model = crate::session::config::resolve_spawn_model_effort(
            defaults,
            instance.agent_model.take(),
            None,
        )
        .0;
    }
}

const PROMPT_TITLE_MAX_CHARS: usize = 50;

/// The title an untitled session takes from its first message. A name the
/// create already has wins: a generated one, or an explicit worktree branch,
/// which `resolve_title` uses as the title.
pub(crate) fn untitled_prompt_title(
    params: &InstanceParams,
    prompt: &str,
    existing_titles: &[&str],
) -> Option<String> {
    let branch_named = params.worktree_enabled
        && params
            .worktree_branch
            .as_deref()
            .is_some_and(|branch| !branch.trim().is_empty());
    if !params.title.trim().is_empty() || params.generated_name || branch_named {
        return None;
    }
    title_from_prompt(prompt, existing_titles)
}

/// A title for an untitled session from the first line of its first message:
/// whitespace collapsed, cut at a word boundary within the cap, and suffixed
/// when another session already has it. `None` for a blank message.
pub(crate) fn title_from_prompt(prompt: &str, existing_titles: &[&str]) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    // A title is a display label, so control and bidi characters split words like spaces.
    let line: String = line
        .chars()
        .map(|c| {
            if c.is_control() || super::BIDI_CONTROL_CHARS.contains(&c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words: Vec<&str> = line.split_whitespace().collect();
    let mut title = String::new();
    for word in words {
        let sep = usize::from(!title.is_empty());
        if title.chars().count() + sep + word.chars().count() > PROMPT_TITLE_MAX_CHARS {
            if title.is_empty() {
                title = word.chars().take(PROMPT_TITLE_MAX_CHARS).collect();
            }
            break;
        }
        if sep == 1 {
            title.push(' ');
        }
        title.push_str(word);
    }
    if !existing_titles.contains(&title.as_str()) {
        return Some(title);
    }
    (2..)
        .map(|n| format!("{title} {n}"))
        .find(|candidate| !existing_titles.contains(&candidate.as_str()))
}

/// Resolve the session title: use the provided title, then an explicit worktree
/// branch name, then fall back to a random civilization name.
pub(crate) fn resolve_title(
    title: &str,
    worktree_branch: Option<&str>,
    worktree_enabled: bool,
    existing_titles: &[&str],
    taken_branches: &HashSet<String>,
) -> Result<String> {
    let taken_branch_keys = branch_collision_keys(taken_branches);
    let resolved = if title.is_empty() {
        if worktree_enabled {
            if let Some(branch) = worktree_branch.filter(|b| !b.trim().is_empty()) {
                branch.trim().to_string()
            } else {
                civilizations::generate_random_title_filtered(existing_titles, |candidate| {
                    branch_key_taken(&branch_name_from_title(candidate), &taken_branch_keys)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not generate a unique worktree title or branch; please enter one manually."
                    )
                })?
            }
        } else {
            civilizations::generate_random_title(existing_titles)
        }
    } else {
        title.to_string()
    };

    Ok(resolved)
}

pub(crate) fn collect_taken_branches_for_derived_dedupe(
    existing_branches: &[&str],
    path: &str,
    extra_repo_paths: &[String],
    worktree_enabled: bool,
    create_new_branch: bool,
    scratch: bool,
) -> HashSet<String> {
    let mut taken: HashSet<String> = existing_branches.iter().map(|s| (*s).to_string()).collect();

    if worktree_enabled && create_new_branch && !scratch {
        for repo in std::iter::once(path)
            .chain(extra_repo_paths.iter().map(String::as_str))
            .filter(|s| !s.trim().is_empty())
        {
            if let Ok(local) = crate::git::diff::list_branches(std::path::Path::new(repo)) {
                taken.extend(local);
            }
        }
    }

    taken
}

/// Origin of an effective worktree branch name. The builder uses this to decide
/// whether collisions with existing branches should be resolved by suffixing
/// (Derived) or surfaced as an error (Explicit).
#[derive(Debug, Clone)]
pub(crate) enum BranchSource {
    /// User typed this name explicitly. Treat conflicts as a hard error.
    Explicit(String),
    /// Derived from the session title. Suffix on conflict.
    Derived(String),
}

fn resolve_worktree_branch(
    worktree_enabled: bool,
    worktree_branch: Option<&str>,
    final_title: &str,
    titled_by_prompt: bool,
) -> Option<BranchSource> {
    if !worktree_enabled {
        return None;
    }
    Some(
        match worktree_branch.map(str::trim).filter(|b| !b.is_empty()) {
            // Defense-in-depth: even if the frontend slug missed a forbidden char (or the caller is
            // a CLI/API user typing a title-shaped string into the branch field), sanitise here so
            // libgit2 never sees a value it'll reject with InvalidSpec.
            Some(b) => BranchSource::Explicit(git_sanitize_branch_name(b)),
            // A namespace git may refuse (`docs/...` beside a `docs` branch) is no suffix away
            // from free, so a first message's `/` becomes a word break.
            None if titled_by_prompt => {
                BranchSource::Derived(branch_name_from_title(&final_title.replace('/', " ")))
            }
            None => BranchSource::Derived(branch_name_from_title(final_title)),
        },
    )
}

/// Replace characters that git ref names cannot contain (per
/// `git-check-ref-format(1)`) with '-'. Unlike `branch_name_from_title`
/// this keeps the user's casing and preserves '/' so `feat/auth`-style
/// branches survive when the user types them explicitly.
pub(crate) fn git_sanitize_branch_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_dash = false;
    for ch in s.trim().chars() {
        let forbidden = ch.is_whitespace()
            || ch.is_control()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\');
        let push_ch = if forbidden { '-' } else { ch };
        if push_ch == '-' {
            if out.is_empty() || last_was_dash {
                continue;
            }
            last_was_dash = true;
        } else {
            last_was_dash = false;
        }
        out.push(push_ch);
    }
    // Disallowed multi-char sequences: ".." and "@{".
    let mut out = out.replace("..", "-").replace("@{", "-");
    // Strip the ".lock" suffix from every slash-separated component, not just the last one;
    // git-check-ref-format(1) rejects any component ending in ".lock" (e.g. `foo.lock/bar` is just
    // as invalid as `foo.lock`).
    out = out
        .split('/')
        .map(|mut seg| {
            while let Some(stripped) = seg.strip_suffix(".lock") {
                seg = stripped;
            }
            seg
        })
        .collect::<Vec<_>>()
        .join("/");
    while matches!(out.chars().last(), Some('-' | '.' | '/')) {
        out.pop();
    }
    while matches!(out.chars().next(), Some('-' | '.' | '/')) {
        out.remove(0);
    }
    // A lone '@' and the symbolic ref HEAD are also rejected by git as
    // complete ref names.
    if out.is_empty() || out == "@" || out == "HEAD" {
        "session".to_string()
    } else {
        out
    }
}

/// Find the next branch name not present in `taken`.
/// If `base` is free, returns it unchanged. Otherwise appends `-2`, `-3`, …
/// until a free name is found.
fn branch_collision_key(branch: &str) -> String {
    branch.to_ascii_lowercase()
}

fn branch_collision_keys(taken: &HashSet<String>) -> HashSet<String> {
    taken
        .iter()
        .map(|branch| branch_collision_key(branch))
        .collect()
}

fn branch_key_taken(branch: &str, taken_keys: &HashSet<String>) -> bool {
    taken_keys.contains(&branch_collision_key(branch))
}

fn dedupe_branch_name(base: &str, taken: &HashSet<String>) -> String {
    let taken_keys = branch_collision_keys(taken);
    if !branch_key_taken(base, &taken_keys) {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{}-{}", base, n);
        if !branch_key_taken(&candidate, &taken_keys) {
            return candidate;
        }
        n += 1;
    }
}

/// Map Latin ligatures and stroked letters to their conventional ASCII expansions.
/// NFKD decomposition handles accented characters (é → e + combining acute, then
/// the combining mark is dropped by the ASCII filter), but ligatures and stroked
/// letters have no canonical decomposition, so we expand them here.
fn expand_ligature(c: char) -> Option<&'static str> {
    Some(match c {
        'ß' => "ss",
        'æ' => "ae",
        'Æ' => "AE",
        'œ' => "oe",
        'Œ' => "OE",
        'ø' => "o",
        'Ø' => "O",
        'ł' => "l",
        'Ł' => "L",
        'đ' => "d",
        'Đ' => "D",
        'þ' => "th",
        'Þ' => "Th",
        _ => return None,
    })
}

pub(crate) fn branch_name_from_title(title: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut branch = String::new();
    let mut last_was_dash = false;

    let mut push_processed = |ch: char| {
        // Preserve '/' as git's namespace separator (so a title like `jacob/feature-1` yields a
        // branch `jacob/feature-1`).
        if ch == '/' {
            while branch.ends_with('-') {
                branch.pop();
            }
            if branch.is_empty() || branch.ends_with('/') {
                return;
            }
            branch.push('/');
            last_was_dash = true;
            return;
        }

        let next = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            Some(ch.to_ascii_lowercase())
        } else if ch.is_whitespace() || ch.is_ascii_punctuation() {
            Some('-')
        } else {
            None
        };

        if let Some(ch) = next {
            if ch == '-' {
                if branch.is_empty() || last_was_dash {
                    return;
                }
                last_was_dash = true;
            } else {
                last_was_dash = false;
            }
            branch.push(ch);
        }
    };

    for ch in title.trim().nfkd() {
        match expand_ligature(ch) {
            Some(expansion) => expansion.chars().for_each(&mut push_processed),
            None => push_processed(ch),
        }
    }

    while branch.ends_with('-') || branch.ends_with('/') {
        branch.pop();
    }

    if branch.is_empty() {
        "session".to_string()
    } else {
        branch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-create refusal follows the runner's lookup, so it never
    /// refuses an adapter the spawn would find.
    #[test]
    #[serial_test::serial]
    fn validate_structured_choice_cases() {
        use std::os::unix::fs::PermissionsExt;
        use structured::{StructuredChoice, StructuredChoiceError};
        let _home = crate::session::test_support::isolate_app_dir();
        let adapter = format!("aoe-test-adapter-{}", std::process::id());
        let project = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        // Only a PATH entry for `agent-bin` finds the adapter; as a relative
        // entry it resolves from the project, not the daemon's cwd.
        let bin = project.path().join("agent-bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join(&adapter), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(bin.join(&adapter), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let config = |environment: &[String], hooks: bool, configured_command: Option<&str>| {
            let mut config = crate::session::Config::default();
            for (name, cmd) in [
                ("fake", adapter.clone()),
                ("fake-path", "/nonexistent/aoe-test-adapter".to_string()),
                (
                    "fake-present-path",
                    bin.join(&adapter).display().to_string(),
                ),
                ("fake-rel-present", format!("agent-bin/{adapter}")),
                ("fake-rel-missing", "agent-bin/aoe-test-missing".to_string()),
            ] {
                config.session.agent_acp_cmd.insert(name.into(), cmd);
            }
            config.environment = environment.to_vec();
            if let Some(command) = configured_command {
                config
                    .session
                    .agent_command_override
                    .insert("gemini".into(), command.into());
            }
            if hooks {
                config.host_hooks.before_session = vec!["true".into()];
            }
            config
        };
        let configured = vec![format!("PATH={}", bin.display())];
        let present_wrapper = bin.join(&adapter).display().to_string();
        let not_created = project.path().join("not-created");
        let missing_text = "is not installed or not on $PATH";
        let missing = Some(missing_text);
        let not_capable = Some("is not ACP-capable");
        struct Case<'a> {
            label: &'a str,
            tool: &'a str,
            agent_name: Option<&'a str>,
            command_override: &'a str,
            sandboxed: bool,
            /// `None`: a worktree, scratch or multi-repo session checked before it exists.
            project: Option<&'a std::path::Path>,
            environment: Vec<String>,
            /// `agent_command_override` for gemini.
            configured_command: Option<&'a str>,
            before_session_hook: bool,
            /// An `on_create` or `on_launch` hook runs before launch
            /// (see `preparation_hooks_apply`).
            preparation_hooks: bool,
            inherited_path: Option<&'a str>,
            /// `None` passes; otherwise a substring of the refusal.
            expected: Option<&'a str>,
        }
        let base = || Case {
            label: "",
            tool: "fake",
            agent_name: None,
            command_override: "",
            sandboxed: false,
            project: Some(project.path()),
            environment: Vec::new(),
            configured_command: None,
            before_session_hook: false,
            preparation_hooks: false,
            inherited_path: None,
            expected: None,
        };
        let cases = [
            Case {
                label: "found nowhere",
                expected: missing,
                ..base()
            },
            Case {
                label: "on the configured PATH",
                environment: configured.clone(),
                ..base()
            },
            Case {
                label: "relative inherited entry, from the project",
                inherited_path: Some("agent-bin"),
                ..base()
            },
            Case {
                label: "relative inherited entry, from another directory",
                project: Some(elsewhere.path()),
                inherited_path: Some("agent-bin"),
                expected: missing,
                ..base()
            },
            Case {
                label: "a session command doesn't replace a custom agent's ACP command",
                command_override: "my-wrapper acp",
                expected: missing,
                ..base()
            },
            Case {
                label: "a session command replaces an adapter that is the agent's own CLI",
                tool: "gemini",
                command_override: &present_wrapper,
                ..base()
            },
            Case {
                label: "the replacing session command is checked too",
                tool: "gemini",
                command_override: "/nonexistent/aoe-test-gemini-wrapper",
                expected: missing,
                ..base()
            },
            Case {
                label: "a configured command override replaces it the same way",
                tool: "gemini",
                configured_command: Some(&present_wrapper),
                ..base()
            },
            Case {
                label: "sandboxed skips the check",
                sandboxed: true,
                ..base()
            },
            Case {
                label: "a before_session hook may set PATH",
                before_session_hook: true,
                ..base()
            },
            Case {
                label: "an on_create hook may install the adapter",
                preparation_hooks: true,
                ..base()
            },
            Case {
                label: "agent_name overrides the tool",
                tool: "claude",
                agent_name: Some("fake"),
                expected: missing,
                ..base()
            },
            Case {
                label: "not ACP-capable",
                tool: "aoe-test-not-acp",
                expected: not_capable,
                ..base()
            },
            Case {
                label: "absolute command, missing",
                tool: "fake-path",
                expected: missing,
                ..base()
            },
            Case {
                label: "a before_session hook may install an absolute command",
                tool: "fake-path",
                before_session_hook: true,
                ..base()
            },
            Case {
                label: "relative command, present in the project",
                tool: "fake-rel-present",
                ..base()
            },
            Case {
                label: "relative command, missing from an existing project",
                tool: "fake-rel-missing",
                expected: missing,
                ..base()
            },
            Case {
                label: "relative command, launch dir not created yet",
                tool: "fake-rel-missing",
                project: None,
                ..base()
            },
            Case {
                label: "relative command, project dir absent on disk",
                tool: "fake-rel-missing",
                project: Some(&not_created),
                ..base()
            },
            Case {
                label: "a before_session hook may install a relative command",
                tool: "fake-rel-missing",
                before_session_hook: true,
                ..base()
            },
            Case {
                label: "an on_create hook may install a relative command",
                tool: "fake-rel-missing",
                preparation_hooks: true,
                ..base()
            },
            Case {
                label: "absolute command, present",
                tool: "fake-present-path",
                ..base()
            },
            Case {
                label: "a configured PATH replaces the inherited one, as at spawn",
                environment: vec![format!("PATH={}", elsewhere.path().display())],
                inherited_path: Some("agent-bin"),
                expected: missing,
                ..base()
            },
            Case {
                label: "launch dir not created yet: a relative entry may resolve there",
                project: None,
                inherited_path: Some("agent-bin"),
                ..base()
            },
            Case {
                label: "launch dir not created yet: absolute entries are still searched",
                project: None,
                environment: configured.clone(),
                ..base()
            },
            Case {
                label: "launch dir not created yet: absolute entries without the adapter",
                project: None,
                environment: vec![format!("PATH={}", elsewhere.path().display())],
                expected: missing,
                ..base()
            },
        ];
        for case in cases {
            let label = case.label;
            let asked = std::cell::Cell::new(false);
            let config = config(
                &case.environment,
                case.before_session_hook,
                case.configured_command,
            );
            let choice = StructuredChoice {
                tool: case.tool,
                agent_name: case.agent_name,
                command_override: case.command_override,
                sandboxed: case.sandboxed,
                project_path: case.project,
                preparation_hooks: &|| {
                    asked.set(true);
                    case.preparation_hooks
                },
            };
            let got = structured::validate_structured_choice_with(
                &choice,
                &config,
                &crate::session::environment::resolve_host_environment_pairs(&config.environment),
                case.inherited_path.map(std::ffi::OsStr::new),
            );
            match (got, case.expected) {
                (Ok(()), None) => {}
                (Err(StructuredChoiceError::AdapterMissing(msg)), Some(want))
                    if want == missing_text =>
                {
                    assert!(msg.contains(want), "{label}: {msg}");
                }
                (Err(StructuredChoiceError::NotCapable(msg)), Some(want)) => {
                    assert!(msg.contains(want), "{label}: {msg}");
                }
                (got, expected) => panic!("{label}: got {got:?}, expected {expected:?}"),
            }
            // Hooks are asked about only when the adapter isn't otherwise found.
            if case.expected.is_none() && !case.preparation_hooks {
                assert!(
                    !asked.get(),
                    "{label}: asked about hooks for a reachable adapter"
                );
            }
        }
    }

    /// A CLI override the Daemon passes on counts for a pinned adapter's create check, as
    /// at spawn; one it doesn't pass on doesn't.
    #[test]
    #[serial_test::serial]
    fn an_inherited_agent_cli_override_passes_the_structured_check() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let _home = crate::session::test_support::isolate_home(tmp.path())
            .and_set("PATH", &empty)
            .and_set("CODEX_PATH", tmp.path().join("codex"));
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let _fixed = crate::acp::acp_client::skip_fixed_search_dirs();
        let choice = structured::StructuredChoice {
            tool: "codex",
            agent_name: None,
            command_override: "",
            sandboxed: false,
            project_path: Some(tmp.path()),
            preparation_hooks: &|| false,
        };
        for inherit in [true, false] {
            let mut config = crate::session::Config::default();
            config.session.inherit_host_environment = inherit;
            let got = structured::validate_structured_choice_with(&choice, &config, &[], None);
            assert_eq!(got.is_ok(), inherit, "inherit {inherit}: {got:?}");
        }
    }

    /// Repository hooks count only while their trust isn't declined, and never for scratch.
    #[test]
    #[serial_test::serial]
    fn preparation_hooks_apply_cases() {
        use crate::session::config::repo_config::{compute_hooks_hash, trust_repo};
        use crate::session::HooksConfig;
        let _home = crate::session::test_support::isolate_app_dir();
        let on_launch = HooksConfig {
            on_launch: vec!["npm install".into()],
            ..Default::default()
        };
        let on_create = HooksConfig {
            on_create: vec!["npm install".into()],
            ..Default::default()
        };
        let repo_with_on_launch = || {
            let repo = tempfile::tempdir().unwrap();
            let dir = repo.path().join(".agent-of-empires");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("config.toml"),
                "[hooks]\non_launch = [\"npm install\"]\n",
            )
            .unwrap();
            repo
        };
        let plain = tempfile::tempdir().unwrap();
        let untrusted = repo_with_on_launch();
        let trusted = repo_with_on_launch();
        trust_repo(trusted.path(), Some(&compute_hooks_hash(&on_launch)), None).unwrap();
        let none = HooksConfig::default();
        struct Case<'a> {
            label: &'static str,
            profile: &'a HooksConfig,
            project: &'a std::path::Path,
            scratch: bool,
            trust_hooks: Option<bool>,
            skip_on_create: bool,
            want: bool,
        }
        let cases = [
            Case {
                label: "profile on_launch",
                profile: &on_launch,
                project: plain.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: false,
                want: true,
            },
            Case {
                label: "profile on_create",
                profile: &on_create,
                project: plain.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: false,
                want: true,
            },
            Case {
                label: "no hooks",
                profile: &none,
                project: plain.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: false,
                want: false,
            },
            Case {
                label: "repo on_launch awaiting trust",
                profile: &none,
                project: untrusted.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: false,
                want: true,
            },
            Case {
                label: "repo on_launch, trust declined",
                profile: &none,
                project: untrusted.path(),
                scratch: false,
                trust_hooks: Some(false),
                skip_on_create: false,
                want: false,
            },
            Case {
                label: "repo on_launch, scratch",
                profile: &none,
                project: untrusted.path(),
                scratch: true,
                trust_hooks: None,
                skip_on_create: false,
                want: false,
            },
            Case {
                label: "repo on_launch trusted",
                profile: &none,
                project: trusted.path(),
                scratch: false,
                trust_hooks: Some(false),
                skip_on_create: false,
                want: true,
            },
            Case {
                label: "profile on_create, skipped",
                profile: &on_create,
                project: plain.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: true,
                want: false,
            },
            Case {
                label: "profile on_launch, on_create skipped",
                profile: &on_launch,
                project: plain.path(),
                scratch: false,
                trust_hooks: None,
                skip_on_create: true,
                want: true,
            },
        ];
        for case in cases {
            assert_eq!(
                structured::preparation_hooks_apply(
                    case.profile,
                    case.project,
                    case.scratch,
                    case.trust_hooks,
                    case.skip_on_create,
                ),
                case.want,
                "{}",
                case.label
            );
        }
    }

    fn roman_for_test(n: u32) -> String {
        let mut remaining = n;
        let mut result = String::new();
        for (value, numeral) in [
            (1000, "M"),
            (900, "CM"),
            (500, "D"),
            (400, "CD"),
            (100, "C"),
            (90, "XC"),
            (50, "L"),
            (40, "XL"),
            (10, "X"),
            (9, "IX"),
            (5, "V"),
            (4, "IV"),
            (1, "I"),
        ] {
            while remaining >= value {
                result.push_str(numeral);
                remaining -= value;
            }
        }
        result
    }

    #[test]
    fn an_untitled_session_takes_its_first_message_unless_already_named() {
        let dir = tempfile::tempdir().unwrap();
        let base = custom_agent_params(dir.path(), "claude");
        let untitled = InstanceParams {
            title: " ".into(),
            ..base.clone()
        };
        let branch = |enabled: bool, name: &str| InstanceParams {
            worktree_enabled: enabled,
            worktree_branch: Some(name.into()),
            ..untitled.clone()
        };
        for (label, params, expected) in [
            ("untitled", untitled.clone(), Some("Fix it")),
            ("typed title", base.clone(), None),
            (
                "generated name",
                InstanceParams {
                    generated_name: true,
                    ..untitled.clone()
                },
                None,
            ),
            ("explicit worktree branch", branch(true, "feat/x"), None),
            ("blank worktree branch", branch(true, " "), Some("Fix it")),
            (
                "branch without a worktree",
                branch(false, "feat/x"),
                Some("Fix it"),
            ),
        ] {
            assert_eq!(
                untitled_prompt_title(&params, "Fix it", &[]).as_deref(),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn title_from_prompt_uses_the_first_line_within_the_cap() {
        let long =
            "Refactor the session wizard so the first message names the session and its branch";
        for (label, prompt, existing, expected) in [
            (
                "first non-blank line",
                "\n  Fix the  login bug \nmore detail",
                &[][..],
                Some("Fix the login bug"),
            ),
            ("blank message", " \n\t", &[], None),
            (
                "cut at a word boundary",
                long,
                &[],
                Some("Refactor the session wizard so the first message"),
            ),
            (
                "control and bidi characters",
                "Fix \u{1b}[31mred\u{202e} text",
                &[],
                Some("Fix [31mred text"),
            ),
            (
                "taken title gets a suffix",
                "Fix it",
                &["Fix it", "Fix it 2"],
                Some("Fix it 3"),
            ),
        ] {
            assert_eq!(
                title_from_prompt(prompt, existing).as_deref(),
                expected,
                "{label}"
            );
        }
        assert_eq!(
            title_from_prompt(&"x".repeat(80), &[]),
            Some("x".repeat(50)),
            "one long word"
        );
        assert_eq!(
            branch_name_from_title(&title_from_prompt("Fix the login bug!", &[]).unwrap()),
            "fix-the-login-bug"
        );
    }

    #[test]
    fn test_empty_title_with_worktree_uses_branch_name() {
        let title = resolve_title("", Some("feature-auth"), true, &[], &HashSet::new()).unwrap();
        assert_eq!(title, "feature-auth");
    }

    #[test]
    fn test_empty_title_without_worktree_uses_civilization() {
        let title = resolve_title("", None, false, &[], &HashSet::new()).unwrap();
        assert!(
            civilizations::CIVILIZATIONS.contains(&title.as_str()),
            "Expected a civilization name, got: {}",
            title
        );
    }

    #[test]
    fn test_provided_title_with_worktree_keeps_title() {
        let title = resolve_title(
            "My Session",
            Some("feature-auth"),
            true,
            &[],
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(title, "My Session");
    }

    #[test]
    fn test_provided_title_without_worktree_keeps_title() {
        let title = resolve_title("Custom Name", None, false, &[], &HashSet::new()).unwrap();
        assert_eq!(title, "Custom Name");
    }

    #[test]
    fn test_empty_worktree_title_skips_civ_with_taken_branch() {
        let existing: Vec<&str> = civilizations::CIVILIZATIONS
            .iter()
            .copied()
            .filter(|civ| *civ != "Tatars")
            .collect();
        let mut taken = HashSet::new();
        taken.insert("tatars".to_string());

        let title = resolve_title("", None, true, &existing, &taken).unwrap();

        assert_ne!(title, "Tatars");
        assert!(
            title.contains(" II"),
            "expected suffixed fallback after the only bare civ branch was taken, got: {title}"
        );
    }

    #[test]
    fn test_empty_worktree_title_errors_when_generation_exhausts() {
        let existing: Vec<&str> = civilizations::CIVILIZATIONS.to_vec();
        let mut taken = HashSet::new();

        for civ in civilizations::CIVILIZATIONS {
            for n in 2..=1000 {
                taken.insert(branch_name_from_title(&format!(
                    "{} {}",
                    civ,
                    roman_for_test(n)
                )));
            }
        }

        let timestamp = crate::time::Timestamp::now().as_unix_secs();
        for civ in civilizations::CIVILIZATIONS {
            for n in timestamp - 60..timestamp + 1060 {
                taken.insert(branch_name_from_title(&format!("{} {}", civ, n)));
            }
        }

        let err = resolve_title("", None, true, &existing, &taken).unwrap_err();

        assert!(
            err.to_string().contains("please enter one manually"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_worktree_branch_derived_from_title_when_name_empty() {
        let derived = |title: &str, by_prompt: bool| match resolve_worktree_branch(
            true, None, title, by_prompt,
        ) {
            Some(BranchSource::Derived(name)) => name,
            other => panic!("{other:?}"),
        };
        assert_eq!(derived("Fix Login Flow", false), "fix-login-flow");
        // A typed title keeps its namespace; a first message's `/` cannot land under an
        // existing `docs` branch, where git refuses `docs/...`.
        assert_eq!(derived("jacob/feature-1", false), "jacob/feature-1");
        assert_eq!(
            derived("fix docs/api.md links", true),
            "fix-docs-api-md-links"
        );
    }

    #[test]
    fn test_worktree_branch_preserves_explicit_name() {
        // The git-safe sanitiser leaves valid refs alone: '/' is a legal
        // namespace separator, so `feat/auth` survives unchanged.
        let branch =
            resolve_worktree_branch(true, Some("feat/auth"), "Fix Login Flow", false).unwrap();
        assert!(matches!(branch, BranchSource::Explicit(ref s) if s == "feat/auth"));
    }

    #[test]
    fn test_worktree_branch_sanitizes_explicit_with_spaces() {
        // Without this, the value reaches libgit2 and surfaces as the opaque
        // 'reference name … is not valid' InvalidSpec error in the dashboard.
        let branch = resolve_worktree_branch(
            true,
            Some("Exploration and issues v2"),
            "Fix Login Flow",
            false,
        )
        .unwrap();
        assert!(
            matches!(branch, BranchSource::Explicit(ref s) if s == "Exploration-and-issues-v2")
        );
    }

    #[test]
    fn test_git_sanitize_branch_name_passes_through_valid_refs() {
        assert_eq!(git_sanitize_branch_name("feat/auth"), "feat/auth");
        assert_eq!(git_sanitize_branch_name("release-1.2.3"), "release-1.2.3");
        assert_eq!(
            git_sanitize_branch_name("user_name/topic"),
            "user_name/topic"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_git_sanitize_branch_name_replaces_forbidden_chars() {
        assert_eq!(git_sanitize_branch_name("has spaces"), "has-spaces");
        assert_eq!(git_sanitize_branch_name("a:b?c*d"), "a-b-c-d");
        assert_eq!(git_sanitize_branch_name("ref^name"), "ref-name");
        assert_eq!(git_sanitize_branch_name("a..b"), "a-b");
        assert_eq!(git_sanitize_branch_name("a@{b"), "a-b");
    }

    #[test]
    fn test_git_sanitize_branch_name_trims_edges() {
        assert_eq!(git_sanitize_branch_name("  hello  "), "hello");
        assert_eq!(git_sanitize_branch_name("-leading"), "leading");
        assert_eq!(git_sanitize_branch_name(".hidden"), "hidden");
        assert_eq!(git_sanitize_branch_name("/foo"), "foo");
        assert_eq!(git_sanitize_branch_name("foo/"), "foo");
        assert_eq!(git_sanitize_branch_name("foo.lock"), "foo");
        assert_eq!(git_sanitize_branch_name(""), "session");
    }

    #[test]
    fn test_git_sanitize_branch_name_strips_interior_lock_suffix() {
        // git-check-ref-format rejects ANY slash-separated component ending
        // in ".lock", not just the trailing one.
        assert_eq!(git_sanitize_branch_name("foo.lock/bar"), "foo/bar");
        assert_eq!(
            git_sanitize_branch_name("feat/release.lock/v2"),
            "feat/release/v2"
        );
        assert_eq!(git_sanitize_branch_name("foo.lock.lock"), "foo");
        assert_eq!(
            git_sanitize_branch_name("feat/release.lock.lock/v2.lock.lock"),
            "feat/release/v2"
        );
    }

    #[test]
    fn test_git_sanitize_branch_name_rejects_special_complete_refs() {
        // git-check-ref-format also rejects special complete ref names; fall
        // back to "session" rather than producing a name libgit2 will refuse.
        assert_eq!(git_sanitize_branch_name("@"), "session");
        assert_eq!(git_sanitize_branch_name("HEAD"), "session");
    }

    #[test]
    fn test_worktree_branch_disabled_without_worktree() {
        assert!(
            resolve_worktree_branch(false, Some("feat/auth"), "Fix Login Flow", false).is_none()
        );
    }

    #[test]
    fn test_branch_name_from_title_sanitizes_git_hostile_chars() {
        assert_eq!(
            branch_name_from_title("Fix: login @ mobile #42"),
            "fix-login-mobile-42"
        );
        // '/' is the legal git namespace separator and is preserved; '.' is
        // still folded to '-'.
        assert_eq!(
            branch_name_from_title("feat/auth.refactor"),
            "feat/auth-refactor"
        );
    }

    #[test]
    fn test_branch_name_from_title_preserves_slashes() {
        // The motivating case: a `user/topic` title keeps its slash in the
        // branch, while the worktree folder leaf is sanitized elsewhere.
        assert_eq!(branch_name_from_title("jacob/feature-1"), "jacob/feature-1");
        // No leading, trailing, or doubled slash; dashes around a slash are
        // trimmed.
        assert_eq!(branch_name_from_title("/leading"), "leading");
        assert_eq!(branch_name_from_title("trailing/"), "trailing");
        assert_eq!(branch_name_from_title("a//b"), "a/b");
        assert_eq!(branch_name_from_title("a / b"), "a/b");
    }

    #[test]
    fn test_branch_name_from_title_folds_latin_diacritics() {
        assert_eq!(branch_name_from_title("café fix"), "cafe-fix");
        assert_eq!(branch_name_from_title("naïve solution"), "naive-solution");
        assert_eq!(branch_name_from_title("Straße"), "strasse");
        assert_eq!(branch_name_from_title("Łódź"), "lodz");
        assert_eq!(branch_name_from_title("crème brûlée"), "creme-brulee");
        assert_eq!(branch_name_from_title("œuvre"), "oeuvre");
    }

    #[test]
    fn test_branch_name_from_title_drops_unsupported_scripts() {
        // CJK and emoji are not in the Latin transliteration table, so they're
        // stripped (current best-effort behavior). The "session" fallback kicks in
        // when nothing usable remains.
        assert_eq!(branch_name_from_title("测试"), "session");
        assert_eq!(branch_name_from_title("🚀 ship"), "ship");
    }

    #[test]
    fn test_dedupe_branch_name_returns_base_when_free() {
        let taken = std::collections::HashSet::new();
        assert_eq!(dedupe_branch_name("fix-bug", &taken), "fix-bug");
    }

    #[test]
    fn test_dedupe_branch_name_appends_suffix_on_collision() {
        let mut taken = HashSet::new();
        taken.insert("fix-bug".to_string());
        assert_eq!(dedupe_branch_name("fix-bug", &taken), "fix-bug-2");

        taken.insert("fix-bug-2".to_string());
        taken.insert("fix-bug-3".to_string());
        assert_eq!(dedupe_branch_name("fix-bug", &taken), "fix-bug-4");
    }

    #[test]
    fn test_dedupe_branch_name_matches_case_insensitively() {
        let mut taken = HashSet::new();
        taken.insert("Tatars".to_string());

        assert_eq!(dedupe_branch_name("tatars", &taken), "tatars-2");
    }

    /// Init a non-bare repo named `name` inside its own TempDir with one
    /// commit. Returns the TempDir (path is the repo root).
    fn init_repo_with_commit(name: &str) -> tempfile::TempDir {
        // We want the directory's file_name to be `name` so the parallel
        // error message references it. TempDir uses random suffixes, so we
        // create a wrapping TempDir and then a known-named subdir inside it
        // by leveraging tempfile::Builder.
        let parent = tempfile::Builder::new()
            .prefix("aoe-test-")
            .tempdir()
            .unwrap();
        let dir = parent.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        std::fs::write(dir.join("README.md"), format!("{name}\n")).unwrap();
        let tree_id = {
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("README.md")).unwrap();
            index.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        parent
    }

    #[test]
    fn workspace_creation_does_not_adopt_existing_directories() {
        let repo_parent = init_repo_with_commit("primary");
        let primary = WorkspaceRepoSpec {
            path: repo_parent.path().join("primary"),
            base_branch: None,
        };
        for invalid_extra in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("existing-workspace");
            std::fs::create_dir(&workspace).unwrap();
            let marker = workspace.join("owned-by-someone-else");
            std::fs::write(&marker, "preserve this directory").unwrap();
            let extra_path = root.path().join("not-a-repository");
            std::fs::create_dir(&extra_path).unwrap();
            let extras = if invalid_extra {
                vec![WorkspaceRepoSpec {
                    path: extra_path,
                    base_branch: None,
                }]
            } else {
                Vec::new()
            };
            let result = create_workspace(
                &primary,
                &extras,
                "new-branch",
                true,
                workspace.to_str().unwrap(),
                false,
            );
            assert_eq!(
                std::fs::read_to_string(&marker).unwrap(),
                "preserve this directory"
            );
            assert!(
                result.is_err(),
                "an existing directory must not become build-owned"
            );
            assert!(git2::Repository::open(&primary.path)
                .unwrap()
                .find_branch("new-branch", git2::BranchType::Local)
                .is_err());
        }
    }

    #[test]
    fn test_create_workspace_reports_all_concurrent_failures() {
        // Two repos that each only have a "main"/"master" branch. Asking for
        // a non-existent branch with create_new_branch=false makes both
        // create_worktree calls fail in parallel; the bail! message must
        // include both repo names.
        let parent_a = init_repo_with_commit("repo-a-fail");
        let parent_b = init_repo_with_commit("repo-b-fail");
        let repo_a = parent_a.path().join("repo-a-fail");
        let repo_b = parent_b.path().join("repo-b-fail");
        let workspaces_root = tempfile::TempDir::new().unwrap();
        let template = workspaces_root
            .path()
            .join("{branch}")
            .to_string_lossy()
            .into_owned();

        let result = create_workspace(
            &WorkspaceRepoSpec {
                path: repo_a,
                base_branch: None,
            },
            &[WorkspaceRepoSpec {
                path: repo_b,
                base_branch: None,
            }],
            "nonexistent-branch",
            false,
            &template,
            true,
        );

        let err = match result {
            Ok(_) => panic!("workspace creation should fail when no repo has the branch"),
            Err(e) => e,
        };
        let msg = format!("{err}");
        assert!(!workspaces_root.path().join("nonexistent-branch").exists());
        assert!(
            msg.contains("repo-a-fail"),
            "first repo name missing from message: {msg}"
        );
        assert!(
            msg.contains("repo-b-fail"),
            "second repo name missing from message: {msg}"
        );
    }

    #[test]
    fn resolve_base_branch_precedence() {
        // Explicit session base wins over everything.
        assert_eq!(
            resolve_base_branch(Some("session"), Some("project"), Some("global")),
            Some("session".to_string())
        );
        // Per-project default fills in when there is no session base.
        assert_eq!(
            resolve_base_branch(None, Some("project"), Some("global")),
            Some("project".to_string())
        );
        // Global/profile default is the last configured layer.
        assert_eq!(
            resolve_base_branch(None, None, Some("global")),
            Some("global".to_string())
        );
        // Nothing set means auto-detect.
        assert_eq!(resolve_base_branch(None, None, None), None);
        // Empty/whitespace at any layer is treated as unset and skipped.
        assert_eq!(
            resolve_base_branch(Some("   "), Some(""), Some("global")),
            Some("global".to_string())
        );
        assert_eq!(resolve_base_branch(Some("  "), None, None), None);
    }

    #[test]
    fn resolve_repo_base_branch_keys_launch_repo_by_root() {
        let (parent, _tip) = init_repo_with_branch("proj", "release");
        let root = parent.path().join("proj");
        let key = crate::session::projects::canonical_key(root.to_string_lossy());
        let mut bases = std::collections::HashMap::new();
        bases.insert(key, "develop".to_string());

        // No explicit session base: the launch repo forks from its registered
        // per-project default.
        assert_eq!(
            resolve_repo_base_branch(&root, None, &bases, Some("global")),
            Some("develop".to_string())
        );

        // Explicit session base still wins over the per-project default.
        assert_eq!(
            resolve_repo_base_branch(&root, Some("hotfix"), &bases, Some("global")),
            Some("hotfix".to_string())
        );

        // No registered entry for this repo: fall back to the global default.
        let empty = std::collections::HashMap::new();
        assert_eq!(
            resolve_repo_base_branch(&root, None, &empty, Some("global")),
            Some("global".to_string())
        );

        // Launching from a linked worktree still keys by the main repo root.
        let wt_path = parent.path().join("proj-wt");
        GitWorktree::new(root.clone())
            .unwrap()
            .create_worktree("wt-branch", &wt_path, true, None)
            .unwrap();

        assert_eq!(
            resolve_repo_base_branch(&wt_path, None, &bases, None),
            Some("develop".to_string())
        );
    }

    #[test]
    fn project_root_key_matches_lookup_for_dot_git_registration() {
        let dir = tempfile::Builder::new()
            .prefix("aoe-test-")
            .tempdir()
            .unwrap();
        let bare = dir.path().join(".git");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        crate::git::test_support::commit(&repo, Some("HEAD"), &[], &[], None);
        let wt = dir.path().join("main");
        crate::git::test_support::run_git(
            &bare,
            &["worktree", "add", wt.to_str().unwrap(), "HEAD"],
        );

        let mut bases = std::collections::HashMap::new();
        bases.insert(
            project_root_key(&bare.to_string_lossy()),
            "develop".to_string(),
        );
        for start in [dir.path(), wt.as_path()] {
            assert_eq!(
                resolve_repo_base_branch(start, None, &bases, Some("global")),
                Some("develop".to_string()),
                "{}",
                start.display()
            );
        }
    }

    #[test]
    fn merge_base_branches_prefers_profile_and_root_over_aliases() {
        use crate::session::projects::{Project, ProjectScope};
        let (parent, _tip) = init_repo_with_branch("repo", "release");
        let root = parent.path().join("repo");
        let wt = parent.path().join("repo-wt");
        GitWorktree::new(root.clone())
            .unwrap()
            .create_worktree("wt-branch", &wt, true, None)
            .unwrap();
        let proj = |path: &std::path::Path, base: &str, scope| {
            let mut p = Project::new("p", path.to_string_lossy(), scope);
            p.default_base_branch = Some(base.to_string()).filter(|b| !b.is_empty());
            p
        };
        let key = project_root_key(&root.to_string_lossy());
        let g = ProjectScope::Global;
        let pr = ProjectScope::Profile;

        // Profile root default beats a global worktree alias, in either insertion order.
        for global in [
            vec![proj(&root, "main", g), proj(&wt, "release", g)],
            vec![proj(&wt, "release", g), proj(&root, "main", g)],
        ] {
            let bases = merge_base_branches(global.clone(), vec![proj(&root, "develop", pr)]);
            assert_eq!(bases.get(&key).map(String::as_str), Some("develop"));
            // Without a profile entry, the global root wins over the alias.
            let bases = merge_base_branches(global, vec![]);
            assert_eq!(bases.get(&key).map(String::as_str), Some("main"));
        }

        // An unset worktree alias never replaces or hides a configured base.
        let bases = merge_base_branches(vec![proj(&root, "release", g)], vec![proj(&wt, "", pr)]);
        assert_eq!(bases.get(&key).map(String::as_str), Some("release"));
        // An unset root row does not hide a configured worktree alias.
        let bases = merge_base_branches(vec![proj(&root, "", g), proj(&wt, "release", g)], vec![]);
        assert_eq!(bases.get(&key).map(String::as_str), Some("release"));
    }

    #[test]
    fn merge_base_branches_lets_unset_profile_shadow_same_path_global() {
        use crate::session::projects::{Project, ProjectScope};
        let dir = tempfile::Builder::new()
            .prefix("aoe-test-")
            .tempdir()
            .unwrap();
        let bare = dir.path().join(".git");
        git2::Repository::init_bare(&bare).unwrap();
        let proj = |base: Option<&str>, scope| {
            let mut p = Project::new("p", bare.to_string_lossy(), scope);
            p.default_base_branch = base.map(str::to_string);
            p
        };
        let bases = merge_base_branches(
            vec![proj(Some("release"), ProjectScope::Global)],
            vec![proj(None, ProjectScope::Profile)],
        );
        assert!(bases.is_empty());
    }

    /// Create a repo with `main` plus a second branch holding a distinct
    /// commit. Returns the parent TempDir and the second branch's tip oid so a
    /// test can assert a worktree forked from it instead of `main`.
    fn init_repo_with_branch(name: &str, branch: &str) -> (tempfile::TempDir, git2::Oid) {
        let parent = tempfile::Builder::new()
            .prefix("aoe-test-")
            .tempdir()
            .unwrap();
        let dir = parent.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();

        std::fs::write(dir.join("README.md"), format!("{name}\n")).unwrap();
        let tree_id = {
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("README.md")).unwrap();
            index.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let base_commit = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        // Branch off and add a distinct commit so the tip differs from `main`.
        let base = repo.find_commit(base_commit).unwrap();
        repo.branch(branch, &base, false).unwrap();
        std::fs::write(dir.join("RELEASE.md"), "release\n").unwrap();
        let tree_id = {
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("RELEASE.md")).unwrap();
            index.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let branch_ref = format!("refs/heads/{branch}");
        let release_commit = repo
            .commit(Some(&branch_ref), &sig, &sig, "release", &tree, &[&base])
            .unwrap();

        (parent, release_commit)
    }

    #[test]
    fn create_workspace_honors_per_repo_base_branch() {
        // The extra repo's worktree should fork from its own configured base
        // branch, while the primary repo forks from its default branch.
        let (parent_primary, _) = init_repo_with_branch("primary", "release");
        let (parent_extra, extra_release_tip) = init_repo_with_branch("extra", "release");
        let primary = parent_primary.path().join("primary");
        let extra = parent_extra.path().join("extra");

        let workspaces_root = tempfile::TempDir::new().unwrap();
        let template = workspaces_root
            .path()
            .join("{branch}")
            .to_string_lossy()
            .into_owned();

        let result = create_workspace(
            &WorkspaceRepoSpec {
                path: primary,
                base_branch: None,
            },
            &[WorkspaceRepoSpec {
                path: extra,
                base_branch: Some("release".to_string()),
            }],
            "feature-x",
            true,
            &template,
            true,
        )
        .expect("workspace creation should succeed");

        let extra_repo = result
            .workspace_info
            .repos
            .iter()
            .find(|r| r.name == "extra")
            .expect("extra repo present in workspace");
        let wt = git2::Repository::open(&extra_repo.worktree_path).unwrap();
        let head = wt.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(
            head.id(),
            extra_release_tip,
            "extra repo worktree should branch from its configured `release` base"
        );
        // The base the branch was forked from is recorded per repo, which is
        // what lets the diff view default to the right ref for each one (#3329).
        assert_eq!(extra_repo.base_branch.as_deref(), Some("release"));
        assert_eq!(
            result
                .workspace_info
                .repos
                .iter()
                .find(|r| r.name == "primary")
                .unwrap()
                .base_branch,
            None,
            "a repo with no configured base records none, so the diff falls through to detection"
        );
        assert!(result
            .created_worktrees
            .iter()
            .all(|worktree| worktree.owned_branch.as_deref() == Some("feature-x")));
        for worktree in &result.created_worktrees {
            cleanup_created_worktree(worktree, "test worktree", &CleanupProtection::default());
            let repo = git2::Repository::open(&worktree.main_repo_path).unwrap();
            assert!(repo
                .find_branch("feature-x", git2::BranchType::Local)
                .is_err());
        }
    }

    /// A repo whose branch aoe did not create has no base of its own: the base
    /// argument is ignored when checking out an existing branch, so recording
    /// it would make "reset to default" compare against a ref that was never
    /// this checkout's base. See #3329.
    #[test]
    fn create_workspace_records_no_base_when_attaching_an_existing_branch() {
        let (parent_primary, _) = init_repo_with_branch("primary", "feature-x");
        let primary = parent_primary.path().join("primary");
        let workspaces_root = tempfile::TempDir::new().unwrap();
        let template = workspaces_root
            .path()
            .join("{branch}")
            .to_string_lossy()
            .into_owned();

        let result = create_workspace(
            &WorkspaceRepoSpec {
                path: primary,
                base_branch: Some("main".to_string()),
            },
            &[],
            "feature-x",
            false,
            &template,
            true,
        )
        .expect("workspace creation should succeed");

        assert_eq!(result.workspace_info.repos[0].base_branch, None);
        assert_eq!(result.created_worktrees[0].owned_branch, None);
        let worktree = &result.created_worktrees[0];
        cleanup_created_worktree(worktree, "test worktree", &CleanupProtection::default());
        let repo = git2::Repository::open(&worktree.main_repo_path).unwrap();
        assert!(repo
            .find_branch("feature-x", git2::BranchType::Local)
            .is_ok());
    }

    #[test]
    fn cleanup_keeps_owned_branch_when_worktree_removal_fails() {
        let (parent, _) = init_repo_with_branch("cleanup", "release");
        let main_repo_path = parent.path().join("cleanup");
        let worktree_path = parent.path().join("dirty-worktree");
        let git = GitWorktree::new(main_repo_path.clone()).unwrap();
        git.create_worktree("rollback-branch", &worktree_path, true, None)
            .unwrap();
        std::fs::write(worktree_path.join("README.md"), "dirty\n").unwrap();

        let created = CreatedWorktree {
            path: worktree_path.clone(),
            main_repo_path: main_repo_path.clone(),
            checkout_created: true,
            owned_branch: Some("rollback-branch".to_string()),
        };
        cleanup_created_worktree(&created, "test worktree", &CleanupProtection::default());

        assert!(worktree_path.exists(), "dirty worktree must survive");
        let repo = git2::Repository::open(&main_repo_path).unwrap();
        assert!(
            repo.find_branch("rollback-branch", git2::BranchType::Local)
                .is_ok(),
            "owned branch must not be deleted while its worktree remains"
        );

        git.remove_worktree(&worktree_path, true).unwrap();
        git.delete_branch("rollback-branch").unwrap();
    }

    #[test]
    fn resolve_repo_base_selectors_matches_name_or_path() {
        let repos = vec![
            PathBuf::from("/src/app"),
            PathBuf::from("/src/api"),
            PathBuf::from("/elsewhere/web"),
        ];

        // Directory name and full path both resolve, and whitespace is trimmed.
        let out = resolve_repo_base_selectors(
            &repos,
            &[
                ("api".to_string(), "epic/checkout".to_string()),
                ("/elsewhere/web".to_string(), " develop ".to_string()),
            ],
        )
        .expect("both selectors resolve");
        assert_eq!(
            out.get(&PathBuf::from("/src/api")).map(String::as_str),
            Some("epic/checkout")
        );
        assert_eq!(
            out.get(&PathBuf::from("/elsewhere/web"))
                .map(String::as_str),
            Some("develop")
        );
        assert!(!out.contains_key(&PathBuf::from("/src/app")));

        // No pairs is the common case and must stay cheap and quiet.
        assert!(resolve_repo_base_selectors(&repos, &[]).unwrap().is_empty());

        let cases = [
            // A typo would otherwise fork from the wrong base and only show up
            // much later as a confusing diff.
            (
                vec![("nope".to_string(), "develop".to_string())],
                "No repo named",
            ),
            // Empty base.
            (
                vec![("api".to_string(), "  ".to_string())],
                "No base branch",
            ),
            // Same repo twice.
            (
                vec![
                    ("api".to_string(), "develop".to_string()),
                    ("/src/api".to_string(), "main".to_string()),
                ],
                "twice",
            ),
        ];
        for (pairs, expected) in cases {
            let err = resolve_repo_base_selectors(&repos, &pairs)
                .expect_err("should reject")
                .to_string();
            assert!(err.contains(expected), "got: {err}");
        }

        // A selector matches on the leaf of whatever path it is given, so
        // callers must pass repo roots. Handing it a subdirectory would make
        // the documented selector (the repo's own name) fail to match, which
        // is exactly what `aoe add` got wrong when it keyed by the launch path
        // rather than `find_main_repo`'s result.
        let subdir = vec![PathBuf::from("/src/api/crates/core")];
        assert!(
            resolve_repo_base_selectors(&subdir, &[("api".to_string(), "develop".to_string())])
                .is_err(),
            "a repo name must not resolve against a subdirectory path"
        );
        assert!(resolve_repo_base_selectors(
            &subdir,
            &[("core".to_string(), "develop".to_string())]
        )
        .is_ok());

        // Two repos sharing a directory name are ambiguous by name. The
        // workspace builder rejects that pair later anyway, but the base
        // selector must not silently pick one.
        let dupes = vec![PathBuf::from("/a/api"), PathBuf::from("/b/api")];
        let err = resolve_repo_base_selectors(&dupes, &[("api".to_string(), "x".to_string())])
            .expect_err("ambiguous name")
            .to_string();
        assert!(err.contains("ambiguous"), "got: {err}");
    }

    fn isolated_app_dir(temp_home: &std::path::Path) -> std::path::PathBuf {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let config_home = temp_home.join(".config");

            config_home.join(crate::session::APP_DIR_NAME_XDG)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            temp_home.join(crate::session::APP_DIR_NAME_OTHER)
        }
    }

    fn custom_agent_params(project_path: &std::path::Path, tool: &str) -> InstanceParams {
        InstanceParams {
            title: "custom session".to_string(),
            title_typed: false,
            titled_by_prompt: false,
            path: project_path.to_string_lossy().to_string(),
            group: String::new(),
            tool: tool.to_string(),
            worktree_enabled: false,
            worktree_branch: None,
            create_new_branch: false,
            base_branch: None,
            sandbox: false,
            sandbox_image: "ubuntu:latest".to_string(),
            yolo_mode: false,
            extra_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: Vec::new(),
            workspace: false,
            repo_base_branches: Vec::new(),
            scratch: false,
            fork_seed: None,
            generated_name: false,
            no_submodules: false,
            tie_workdir_to_name: false,
            worktree_path_id: None,
            session_id: None,
        }
    }

    #[test]
    #[serial_test::serial]
    fn workspace_without_extra_repos_builds_a_single_repo_workspace() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let parent = init_repo_with_commit("solo");
        let project = parent.path().join("solo");
        let mut params = custom_agent_params(&project, "claude");
        params.workspace = true;
        params.worktree_enabled = true;
        params.worktree_branch = Some("solo-ws".into());
        params.create_new_branch = true;

        let instance = build_instance(params.clone(), &[], &[], "default")
            .unwrap()
            .instance;
        let workspace = instance.workspace_info.as_ref().expect("workspace_info");
        assert_eq!(instance.project_path, workspace.workspace_dir);
        assert_eq!(workspace.repos.len(), 1);
        assert_eq!(workspace.repos[0].name, "solo");
        assert!(std::path::Path::new(&workspace.repos[0].worktree_path).is_dir());
        assert!(instance.worktree_info.is_none());

        for (worktree_enabled, scratch, expected) in [
            (false, false, "Workspace mode requires worktree mode"),
            (false, true, "Cannot combine --scratch with workspace mode"),
        ] {
            let mut params = params.clone();
            params.worktree_enabled = worktree_enabled;
            params.scratch = scratch;
            let Err(err) = build_instance(params, &[], &[], "default") else {
                panic!("{expected}: must error");
            };
            assert!(err.to_string().contains(expected), "{err:#}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn build_instance_keeps_hook_env_off_the_container_env() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let runtime = containers::get_container_runtime();
        if !runtime.is_available() || !runtime.is_daemon_running() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let mut params = custom_agent_params(project.path(), "claude");
        params.sandbox = true;
        params.extra_env = vec!["A=1".into()];
        params.before_start_hook_env = vec!["TOKEN".into(), "H=2".into()];

        let sandbox = build_instance(params, &[], &[], "default")
            .unwrap()
            .instance
            .sandbox_info
            .unwrap();
        assert_eq!(sandbox.before_start_hook_env, ["TOKEN", "H=2"]);
        assert_eq!(sandbox.extra_env, Some(vec!["A=1".to_string()]));
    }

    /// The host's `agent` is Cursor's, the image's is Grok's, and one setting serves both.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_sandbox_created_after_v081_still_runs_the_images_agent() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let _bin = crate::session::test_support::install_login_shell_path_command(
            home.path(),
            "docker",
            "#!/bin/sh\nexit 0\n",
        );
        let bin = home.path().join("bin");
        std::fs::copy(bin.join("docker"), bin.join("cursor-agent")).unwrap();
        std::os::unix::fs::symlink("cursor-agent", bin.join("agent")).unwrap();
        let app = crate::session::get_app_dir().unwrap();
        std::fs::write(
            app.join("config.toml"),
            "[session.custom_agents]\ngrok-work = \"agent\"\n\
             [sandbox]\ncontainer_runtime = \"docker\"\ndefault_image = \"grok:latest\"\n",
        )
        .unwrap();
        std::fs::write(app.join(".schema_version"), "80").unwrap();
        crate::migrations::run_migrations().unwrap();

        let project = tempfile::tempdir().unwrap();
        for image in ["", "other-grok:1"] {
            let mut params = custom_agent_params(project.path(), "grok-work");
            params.sandbox = true;
            params.sandbox_image = image.into();
            let built = build_instance(params, &[], &[], "default")
                .unwrap()
                .instance;
            assert_eq!(built.command, "agent", "{image:?}");
            let want = if image.is_empty() {
                "grok:latest"
            } else {
                image
            };
            assert_eq!(built.sandbox_info.unwrap().image, want);
        }
    }

    #[test]
    fn apply_agent_launch_config_prefers_set_session_values_over_config() {
        // (session extra, config extra, session command, config override,
        //  session yolo, config yolo) -> (extra, command, yolo)
        let cases = [
            (("", None, "", None, None, false), ("", "claude", false)),
            (
                ("", Some("--cfg"), "", Some("wrap"), None, true),
                ("--cfg", "wrap", true),
            ),
            (
                ("", Some(""), "", Some(""), None, false),
                ("", "claude", false),
            ),
            (
                (
                    "--mine",
                    Some("--cfg"),
                    "mine",
                    Some("wrap"),
                    Some(false),
                    true,
                ),
                ("--mine", "mine", false),
            ),
        ];
        for ((extra, cfg_extra, cmd, cfg_cmd, yolo, cfg_yolo), expected) in cases {
            let mut session = crate::session::config::SessionConfig {
                yolo_mode_default: cfg_yolo,
                ..Default::default()
            };
            if let Some(v) = cfg_extra {
                session.agent_extra_args.insert("claude".into(), v.into());
            }
            if let Some(v) = cfg_cmd {
                session
                    .agent_command_override
                    .insert("claude".into(), v.into());
            }
            let mut inst = Instance::new("t", "/p");
            inst.tool = "claude".into();
            inst.command = "claude".into();
            apply_agent_launch_config(&mut inst, &session, extra, cmd, yolo);
            assert_eq!(
                (
                    inst.extra_args.as_str(),
                    inst.command.as_str(),
                    inst.yolo_mode
                ),
                expected,
                "extra={extra:?} cfg_extra={cfg_extra:?} cmd={cmd:?} cfg_cmd={cfg_cmd:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn only_a_typed_title_names_the_agent() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let project = tempfile::tempdir().unwrap();
        for (typed, expected) in [(true, true), (false, false)] {
            let mut params = custom_agent_params(project.path(), "claude");
            params.title_typed = typed;
            let instance = build_instance(params, &[], &[], "default")
                .unwrap()
                .instance;
            assert_eq!(instance.first_launch_names_agent, expected, "typed {typed}");
        }
    }
    #[test]
    #[serial_test::serial]
    fn build_instance_rejects_invalid_config_before_creating_worktree() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let parent = init_repo_with_commit("invalid-config");
        let project = parent.path().join("invalid-config");
        std::fs::create_dir(project.join(".agent-of-empires")).unwrap();
        std::fs::write(project.join(".agent-of-empires/config.toml"), "[worktree").unwrap();
        let mut params = custom_agent_params(&project, "claude");
        params.worktree_enabled = true;
        params.worktree_branch = Some("config-must-not-create".into());
        params.create_new_branch = true;

        let result = build_instance(params, &[], &[], "default");
        assert!(
            result.is_err(),
            "invalid configuration must reject creation"
        );
        let repo = git2::Repository::open(&project).unwrap();
        assert_eq!(
            repo.find_branch("config-must-not-create", git2::BranchType::Local)
                .err()
                .expect("branch must not be created")
                .code(),
            git2::ErrorCode::NotFound,
        );
    }

    #[test]
    #[serial_test::serial]
    fn build_instance_resolves_custom_agent_commands_and_detect_as() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let app_dir = isolated_app_dir(temp_home.path());
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            r#"
                [session.custom_agents]
                remote-claude = "ssh -t host claude"
                remote-opencode = "ssh -t host opencode"

                whitespace-agent = "   "

                [session.agent_detect_as]
                remote-claude = "claude"
            "#,
        )
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        // resolve_config inside build_instance installs this config's
        // agent_detect_as into the process-global registry; restore the
        // prior entries afterwards.
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");

        let result = build_instance(
            custom_agent_params(project.path(), "remote-claude"),
            &[],
            &[],
            "default",
        )
        .unwrap();

        assert_eq!(result.instance.tool, "remote-claude");
        assert_eq!(result.instance.command, "ssh -t host claude");
        assert_eq!(result.instance.detect_as, "claude");

        let unmapped = build_instance(
            custom_agent_params(project.path(), "remote-opencode"),
            &[],
            &[],
            "default",
        )
        .unwrap();
        assert_eq!(unmapped.instance.command, "ssh -t host opencode");
        assert_eq!(unmapped.instance.detect_as, "");

        // The bundled agent launches its ACP adapter, so it needs no terminal command.
        build_instance(
            custom_agent_params(project.path(), "aoe-agent"),
            &[],
            &[],
            "default",
        )
        .expect("the bundled agent builds");

        for tool in ["remote-missing", "whitespace-agent"] {
            let Err(err) = build_instance(
                custom_agent_params(project.path(), tool),
                &[],
                &[],
                "default",
            ) else {
                panic!("{tool}: custom agent without a command should fail");
            };
            assert!(
                err.to_string().contains(&format!(
                    "No launch command resolved for custom agent '{tool}'"
                )),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn build_instance_provisions_scratch_and_rejects_invalid_worktree_requests() {
        let temp_home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let app_dir = isolated_app_dir(temp_home.path());
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("config.toml"), "").unwrap();

        let mut params = custom_agent_params(std::path::Path::new(""), "claude");
        params.scratch = true;
        let result = build_instance(params.clone(), &[], &[], "default")
            .expect("scratch build must succeed without a project path");
        assert!(
            result.instance.scratch,
            "scratch flag must be persisted on the instance"
        );
        let provisioned = std::path::PathBuf::from(&result.instance.project_path);
        assert!(provisioned.exists());
        assert!(super::super::scratch::is_scratch_path(&provisioned));
        let _ = std::fs::remove_dir_all(&provisioned);

        params.worktree_enabled = true;
        params.worktree_branch = Some("feat".to_string());
        let Err(err) = build_instance(params, &[], &[], "default") else {
            panic!("scratch + worktree must error");
        };
        assert!(
            err.to_string()
                .contains("Cannot combine --scratch with worktree mode"),
            "unexpected error: {err}"
        );

        // A worktree requested on a plain (non-git) folder must fail with the
        // typed GitError::NotAGitRepo, not a bare `bail!` string. The web
        // handler only forwards an actionable message for whitelisted typed
        // GitError variants, so a string bail would surface the opaque
        // "Failed to create session" instead.
        let project = tempfile::tempdir().unwrap();
        let mut params = custom_agent_params(project.path(), "claude");
        params.worktree_enabled = true;
        params.worktree_branch = Some("feat".to_string());
        let Err(err) = build_instance(params, &[], &[], "default") else {
            panic!("worktree on a non-git path must error");
        };
        assert!(
            err.chain()
                .filter_map(|c| c.downcast_ref::<crate::git::error::GitError>())
                .any(|g| matches!(g, crate::git::error::GitError::NotAGitRepo)),
            "expected a typed GitError::NotAGitRepo in the chain, got: {err:#}"
        );
    }

    fn build_instance_applies_structured_fork_seed() {
        use crate::session::ForkSeed;
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let params = InstanceParams {
            title: "Forked".into(),
            title_typed: false,
            titled_by_prompt: false,
            path: "/tmp".into(),
            group: String::new(),
            tool: "claude".into(),
            worktree_enabled: false,
            worktree_branch: None,
            create_new_branch: false,
            base_branch: None,
            sandbox: false,
            sandbox_image: String::new(),
            yolo_mode: false,
            extra_env: vec![],
            before_start_hook_env: vec![],
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: vec![],
            workspace: false,
            repo_base_branches: Vec::new(),
            scratch: false,
            fork_seed: Some(ForkSeed::Structured {
                parent_acp_session_id: "parent-acp-id".into(),
            }),
            generated_name: false,
            no_submodules: false,
            tie_workdir_to_name: false,
            worktree_path_id: None,
            session_id: None,
        };
        let inst = build_instance(params, &[], &[], "default")
            .unwrap()
            .instance;
        // The structured arm forces the structured view and sets the two paired
        // one-shot markers: fork_pending carries the parent for session/fork,
        // and import_pending replays history into the fresh event store. A
        // regression on any of the three should fail here, not only in the
        // aggregate structured e2e.
        assert_eq!(inst.view, crate::session::View::Structured);
        assert_eq!(inst.fork_pending.as_deref(), Some("parent-acp-id"));
        assert_eq!(inst.import_pending, Some(true));
        // Structured fork does not pre-pin an agent id (the adapter mints the
        // child id at handshake) and leaves the terminal Fork intent unset.
        assert!(inst.agent_session_id.is_none());
        assert!(!matches!(
            inst.resume_intent,
            crate::session::instance::ResumeIntent::Fork { .. }
        ));
    }

    fn build_instance_applies_terminal_fork_seed() {
        use crate::session::ForkSeed;
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        // The CLI e2e covers the separate application in `add.rs`; this is the
        // arm `build_instance` owns, which pins the child conversation and the
        // parent the first launch must fork from. The parent sits on the store
        // the child launches on, so the fork has nothing to carry.
        let stub = tempfile::tempdir().unwrap();
        let _claude = crate::session::test_support::install_login_shell_path_command(
            stub.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let store = dirs::home_dir().unwrap().join(".claude");
        std::fs::create_dir_all(&store).unwrap();
        let parent = crate::session::ConversationBinding {
            session_id: "parent-conversation".into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec![store.canonicalize().unwrap()],
                configuration: Vec::new(),
                cwd: "/tmp".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        let params = InstanceParams {
            title: "Forked".into(),
            title_typed: false,
            titled_by_prompt: false,
            path: "/tmp".into(),
            group: String::new(),
            tool: "claude".into(),
            worktree_enabled: false,
            worktree_branch: None,
            create_new_branch: false,
            base_branch: None,
            sandbox: false,
            sandbox_image: String::new(),
            yolo_mode: false,
            extra_env: vec![],
            before_start_hook_env: vec![],
            extra_args: String::new(),
            command_override: String::new(),
            extra_repo_paths: vec![],
            workspace: false,
            repo_base_branches: Vec::new(),
            scratch: false,
            fork_seed: Some(ForkSeed::Terminal {
                parent: Box::new(parent.clone()),
                child_session_id: "child-conversation".into(),
                unattributed_parent_agent: None,
            }),
            generated_name: false,
            no_submodules: false,
            tie_workdir_to_name: false,
            worktree_path_id: None,
            session_id: None,
        };
        let inst = build_instance(params, &[], &[], "default")
            .unwrap()
            .instance;
        assert_eq!(inst.agent_session_id.as_deref(), Some("child-conversation"));
        assert_eq!(
            inst.resume_intent,
            crate::session::ResumeIntent::Fork {
                from: "parent-conversation".into()
            }
        );
        assert_eq!(inst.resume_binding.as_ref(), Some(&parent));
    }

    #[test]
    #[serial_test::serial]
    fn fork_seed_builds_apply_the_seed_and_restore_default_profile_registry() {
        let _app_guard = crate::session::test_support::isolate_app_dir();
        const ALIAS_AGENT: &str = "fork-seed-registry-alias";
        const RULE_AGENT: &str = "fork-seed-registry-rule";
        let cases: &[(&str, fn())] = &[
            ("terminal", build_instance_applies_terminal_fork_seed),
            ("structured", build_instance_applies_structured_fork_seed),
        ];

        // serial_test 4's default-key lock is reentrant: the wrapper must call
        // each serialized test directly to inspect state after its guard drops.
        for (label, run) in cases {
            let _cleanup = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
            let mut sentinels = crate::session::Config::default();
            sentinels
                .session
                .agent_detect_as
                .insert(ALIAS_AGENT.to_string(), "codex".to_string());
            sentinels
                .agents
                .entry(RULE_AGENT.to_string())
                .or_default()
                .status_rules = vec![crate::session::config::StatusRule {
                status: crate::agents::HookStatus::Running,
                contains: Some("fork-seed-working".to_string()),
                regex: None,
            }];
            crate::tmux::status_rules::install_from_config("default", &sentinels);

            run();

            let alias = crate::tmux::status_rules::effective_detect_as("default", ALIAS_AGENT, "");
            let rule =
                crate::tmux::status_rules::detect("default", RULE_AGENT, "fork-seed-working");
            assert_eq!(
                (alias.as_ref(), rule),
                ("codex", Some(crate::session::Status::Running)),
                "{label}: fork-seed build must restore the prior alias and compiled rule"
            );
        }
    }

    /// The carry resolves the child's store under the profile the child is
    /// built for, so a profile-scoped `agent_config_dir` receives the
    /// transcript rather than the default profile's store.
    #[test]
    #[serial_test::serial]
    fn terminal_fork_carries_into_the_build_profiles_store() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let stub = tempfile::tempdir().unwrap();
        let _claude = crate::session::test_support::install_login_shell_path_command(
            stub.path(),
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take("work");
        crate::session::create_profile("work").unwrap();
        crate::session::create_profile("other").unwrap();
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            "default_profile = \"other\"\n",
        )
        .unwrap();
        std::fs::write(
            crate::session::get_profile_dir("work")
                .unwrap()
                .join("config.toml"),
            "[session.custom_agents]\nclaude-b = \"claude\"\n\
             [session.agent_detect_as]\nclaude-b = \"claude\"\n\
             [session.agent_config_dir]\nclaude-b = \"~/destination\"\n",
        )
        .unwrap();
        let home = dirs::home_dir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let source = home.join("source");
        let sid = "11111111-2222-3333-4444-555555555555";
        let transcript = std::path::Path::new("projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project.to_string_lossy(),
            ))
            .join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(source.join(transcript.parent().unwrap())).unwrap();
        std::fs::write(source.join(&transcript), "parent conversation\n").unwrap();
        let parent = crate::session::ConversationBinding {
            session_id: sid.into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec![source.clone()],
                configuration: Vec::new(),
                cwd: project.clone(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        let mut params = custom_agent_params(&project, "claude-b");
        params.fork_seed = Some(crate::session::ForkSeed::Terminal {
            parent: Box::new(parent),
            child_session_id: "child-conversation".into(),
            unattributed_parent_agent: None,
        });

        let child = build_instance(params, &[], &[], "work").unwrap().instance;

        let destination = home.join("destination");
        assert_eq!(
            std::fs::read_to_string(destination.join(&transcript)).unwrap(),
            "parent conversation\n"
        );
        assert_eq!(
            child.resume_binding.unwrap().execution.unwrap().stores,
            vec![destination.canonicalize().unwrap()]
        );
    }

    /// The parent's capability is checked against the parent row's own agent,
    /// and the launch skips identity checking for an unattributed binding, so
    /// a child that would launch another agent must be refused here rather
    /// than fork a conversation it cannot resume.
    #[test]
    #[serial_test::serial]
    fn a_fork_child_that_would_launch_another_agent_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut parent = crate::session::Instance::new("parent", root.path().to_str().unwrap());
        parent.tool = "claude".into();
        parent.agent_session_id = Some("legacy-uuid".into());
        parent.agent_session_binding =
            Some(crate::session::ConversationBinding::unknown("legacy-uuid"));
        let seed = crate::session::fork::terminal_fork_seed(
            parent.fork_parent_ref().unwrap(),
            "child-uuid".into(),
            false,
        )
        .expect("an unattributed parent is admitted");

        let mut same_agent = custom_agent_params(root.path(), "claude");
        same_agent.command_override = "claude".into();
        same_agent.fork_seed = Some(seed.clone());
        assert_eq!(
            build_instance(same_agent, &[], &[], "default")
                .expect("a child launching the parent's own agent still forks")
                .instance
                .agent_session_id
                .as_deref(),
            Some("child-uuid")
        );

        let mut other_agent = custom_agent_params(root.path(), "codex");
        other_agent.command_override = "codex".into();
        other_agent.fork_seed = Some(seed);
        let refused = match build_instance(other_agent, &[], &[], "default") {
            Ok(_) => panic!("a child launching another agent cannot carry the conversation"),
            Err(error) => error.to_string(),
        };
        assert!(
            refused.contains("codex") && refused.contains("claude"),
            "the refusal must name both agents: {refused}"
        );
    }
}
