use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Extension, State},
    http::HeaderMap,
    response::Response,
    Json,
};

use crate::{
    daemon::{
        ApiErrorCode, ApplyMaintenancePlanBody, CleanupCheckout, CleanupCheckoutResult,
        CleanupCheckoutStatus, OrphanSessionCandidate, WorktreeCleanupOutcome, WorktreeCleanupPlan,
        WorktreeCleanupPlanBody,
    },
    git::{
        cleanup::{may_have_uncommitted_changes, read_linked_worktree_gitdir},
        GitWorktree, WorktreeEntry,
    },
    server::{
        api::{api_error_with_code_header, cityhall_block, read_only_block, read_only_response},
        auth::{AuthenticatedBrowserSession, AuthenticatedTokenHash},
        orphan_session_cleanup::{caller, denied, RowIdentity},
        principal::Principal,
        session_store::NativeSessionStore,
        AppState,
    },
    session::{
        anchored_fs::AnchoredDir,
        deletion::{scan_paths_in_use, PathsInUse},
        orphans::{find_orphaned_worktrees, is_orphaned_session},
        DirectoryIdentity, Instance, SessionStore, Storage,
    },
};

use super::maintenance::{self, BoundProfile};
use CleanupCheckoutStatus as CheckoutStatus;

pub(in crate::server) struct CleanupPlan {
    profile: BoundProfile,
    rows: BTreeMap<String, RowIdentity>,
    checkouts: Option<CheckoutPlan>,
    worktrees_unchecked: bool,
}

struct CheckoutPlan {
    git: GitWorktree,
    repo_identity: DirectoryIdentity,
    targets: Vec<CheckoutTarget>,
}

struct CheckoutTarget {
    entry: WorktreeEntry,
    identity: Option<(DirectoryIdentity, DirectoryIdentity)>,
    purging: bool,
    changed: bool,
}

fn directory_identity(path: &Path) -> Result<DirectoryIdentity> {
    AnchoredDir::open(path)?.directory_identity()
}

fn linked_admin_dir(path: &Path) -> Option<AnchoredDir> {
    let admin = read_linked_worktree_gitdir(path)?.canonicalize().ok()?;
    AnchoredDir::open(&admin).ok()
}

fn checkout_identity(path: &Path) -> Option<(DirectoryIdentity, DirectoryIdentity)> {
    Some((
        directory_identity(path).ok()?,
        linked_admin_dir(path)?.directory_identity().ok()?,
    ))
}

pub async fn plan_worktree_cleanup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
    Json(body): Json<WorktreeCleanupPlanBody>,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if state.read_only && body.prepare_apply {
        return read_only_response();
    }
    let Some(caller) = caller(&headers, principal, login, token) else {
        return denied(&headers);
    };
    if !body.directory.is_absolute() {
        return api_error_with_code_header(
            ApiErrorCode::WorkingDirMissing,
            "Cleanup requires an absolute directory on the Daemon host",
        );
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    let profile = match maintenance::profile(&state, body.profile).await {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let store = NativeSessionStore::open(worker, &profile, None)?;
        preview_cleanup(&store, &body.directory)
    })
    .await;
    let (plan, mut preview) = match result {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return maintenance::preview_failed(error),
        Err(error) => return maintenance::preview_failed(error),
    };
    if body.prepare_apply && (!preview.sessions.is_empty() || !preview.worktrees.is_empty()) {
        let Some(id) = state.runtime.worktree_cleanup_plans.insert(caller, plan) else {
            return maintenance::plan_capacity();
        };
        preview.plan_id = Some(id);
    }
    maintenance::receipt(&state, preview).await
}

pub async fn apply_worktree_cleanup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
    Json(body): Json<ApplyMaintenancePlanBody>,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    let Some(caller) = caller(&headers, principal, login, token) else {
        return denied(&headers);
    };
    let Some(mut plan) = state
        .runtime
        .worktree_cleanup_plans
        .take(&body.plan_id, &caller)
    else {
        return maintenance::stale_plan();
    };
    let namespace = state.profile_namespace.clone().read_owned().await;
    if let Err(response) = maintenance::profile(&state, Some(plan.profile.name.clone())).await {
        return response;
    }
    let mut guards = Vec::new();
    let mut busy_sessions = Vec::new();
    for id in plan.rows.keys() {
        match state.instance_lock(id).await.try_lock_owned() {
            Ok(guard) => guards.push(guard),
            Err(_) => busy_sessions.push(id.clone()),
        }
    }
    for id in &busy_sessions {
        plan.rows.remove(id);
    }
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let store = NativeSessionStore::open(worker, &plan.profile.name, None)?;
        plan.profile.verify(store.storage())?;
        let removed_sessions =
            remove_orphaned_sessions(&store, &plan.profile, plan.rows, &mut busy_sessions)?;
        drop(guards);

        let mut worktrees_unchecked = plan.worktrees_unchecked;
        let worktrees = match plan
            .checkouts
            .as_ref()
            .map(remove_confirmed_worktrees)
            .transpose()
        {
            Ok(results) => results.unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "worktree inventory could not be checked");
                worktrees_unchecked = true;
                Vec::new()
            }
        };
        Ok(WorktreeCleanupOutcome {
            removed_sessions,
            busy_sessions,
            removed_worktrees: worktrees
                .iter()
                .filter(|row| matches!(row.status, CheckoutStatus::Removed))
                .count(),
            worktrees,
            worktrees_unchecked,
        })
    })
    .await;
    match result {
        Ok(Ok(outcome)) => maintenance::receipt(&state, outcome).await,
        Ok(Err(error)) => maintenance::apply_failed(error),
        Err(error) => maintenance::apply_failed(error.into()),
    }
}

fn preview_cleanup(
    store: &dyn SessionStore,
    directory: &Path,
) -> Result<(CleanupPlan, WorktreeCleanupPlan)> {
    let profile = BoundProfile::from_storage(store.storage())?;
    let now = crate::time::Timestamp::now();
    let mut rows = BTreeMap::new();
    let mut preview = WorktreeCleanupPlan {
        plan_id: None,
        sessions: Vec::new(),
        worktrees: Vec::new(),
        protected: Vec::new(),
        worktrees_unchecked: false,
    };
    for row in store.load()? {
        if is_orphaned_session(&row, now) {
            let identity = RowIdentity::of(&row).expect("orphaned rows have a checkout");
            anyhow::ensure!(
                rows.insert(row.id.clone(), identity).is_none(),
                "Duplicate Session ID"
            );
            preview.sessions.push(OrphanSessionCandidate {
                id: row.id,
                title: row.title,
                missing_path: row.project_path,
            });
        }
    }
    let mut checkouts = None;
    if GitWorktree::is_git_repo(directory) {
        let git = GitWorktree::new(GitWorktree::find_main_repo(directory)?)?;
        let repo_identity = directory_identity(&git.repo_path)?;
        match all_sessions() {
            Ok(all) => {
                let (orphans, protected) = find_orphaned_worktrees(&all, &git)?;
                let targets = orphans
                    .into_iter()
                    .map(|entry| {
                        let purging = GitWorktree::is_purging(&entry.path);
                        let changed = !purging && may_have_uncommitted_changes(&entry.path);
                        preview.worktrees.push(CleanupCheckout {
                            path: entry.path.to_string_lossy().into_owned(),
                            branch: entry.branch.clone(),
                            changed,
                        });
                        CheckoutTarget {
                            identity: checkout_identity(&entry.path),
                            entry,
                            purging,
                            changed,
                        }
                    })
                    .collect();
                preview.protected = protected
                    .into_iter()
                    .map(|entry| CleanupCheckout {
                        path: entry.path.to_string_lossy().into_owned(),
                        branch: entry.branch,
                        changed: false,
                    })
                    .collect();
                checkouts = Some(CheckoutPlan {
                    git,
                    repo_identity,
                    targets,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "worktree inventory could not be checked");
                preview.worktrees_unchecked = true;
            }
        }
    }
    profile.verify(store.storage())?;
    let worktrees_unchecked = preview.worktrees_unchecked;
    Ok((
        CleanupPlan {
            profile,
            rows,
            checkouts,
            worktrees_unchecked,
        },
        preview,
    ))
}

#[derive(Debug, thiserror::Error)]
#[error("no confirmed orphaned Sessions remain")]
struct NoOrphans;

fn remove_orphaned_sessions(
    store: &dyn SessionStore,
    profile: &BoundProfile,
    mut orphans: BTreeMap<String, RowIdentity>,
    busy: &mut Vec<String>,
) -> Result<usize> {
    let storage = store.storage();
    let mut guards = Vec::new();
    let mut locked = Vec::new();
    for id in orphans.keys() {
        match storage.try_acquire_instance_lifecycle_lock(id)? {
            Some(guard) => guards.push(guard),
            None => locked.push(id.clone()),
        }
    }
    for id in &locked {
        orphans.remove(id);
    }
    busy.extend(locked);
    if orphans.is_empty() {
        return Ok(0);
    }
    let mut removed = 0;
    let result = store.commit_metadata(&mut |rows, _| {
        profile.verify(storage)?;
        let now = crate::time::Timestamp::now();
        let mut seen = HashSet::new();
        for row in rows.iter().filter(|row| orphans.contains_key(&row.id)) {
            anyhow::ensure!(seen.insert(row.id.as_str()), "Duplicate Session ID");
        }
        let before = rows.len();
        rows.retain(|row| {
            !orphans.get(&row.id).is_some_and(|identity| {
                RowIdentity::of(row).as_ref() == Some(identity) && is_orphaned_session(row, now)
            })
        });
        removed = before - rows.len();
        if removed == 0 {
            return Err(NoOrphans.into());
        }
        Ok(())
    });
    if let Err(error) = result {
        if !error.is::<NoOrphans>() {
            return Err(error);
        }
    }
    Ok(removed)
}

fn remove_checkout(git: &GitWorktree, target: &CheckoutTarget) -> CheckoutStatus {
    let path = &target.entry.path;
    let _claim = if target.purging {
        let Some(claim) = GitWorktree::claim_abandoned_purge(path) else {
            return CheckoutStatus::PurgeUnavailable;
        };
        Some(claim)
    } else if GitWorktree::is_purging(path) {
        return CheckoutStatus::PurgeInProgress;
    } else if target.changed || may_have_uncommitted_changes(path) {
        return CheckoutStatus::Changed {
            repo: git.repo_path.to_string_lossy().into_owned(),
        };
    } else {
        None
    };
    if target.identity.is_none() || checkout_identity(path) != target.identity {
        return CheckoutStatus::Replaced;
    }
    match git.remove_worktree(path, true) {
        Ok(()) => CheckoutStatus::Removed,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not remove orphaned worktree");
            CheckoutStatus::Failed
        }
    }
}

fn remove_confirmed_worktrees(plan: &CheckoutPlan) -> Result<Vec<CleanupCheckoutResult>> {
    if plan.targets.is_empty() {
        return Ok(Vec::new());
    }
    let _transition = crate::session::StorageTransition::acquire()?;
    let storages = crate::session::list_profiles()?
        .iter()
        .map(|profile| Storage::open_unwatched(profile))
        .collect::<Result<Vec<_>>>()?;
    #[cfg(test)]
    if let Some(hook) = AFTER_PROFILE_LISTING.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    crate::session::with_storages_locked(&storages, || {
        let in_use = scan_paths_in_use(&storages, &[]);
        if let PathsInUse::Unknown(reason) = &in_use {
            bail!("Sessions could not be checked ({reason}); no worktree was removed");
        }
        anyhow::ensure!(
            directory_identity(&plan.git.repo_path)? == plan.repo_identity,
            "The repository changed after confirmation"
        );
        let (current, _) = find_orphaned_worktrees(&[], &plan.git)?;
        let by_path: HashMap<_, _> = current
            .iter()
            .map(|entry| (entry.path.as_path(), entry.branch.as_deref()))
            .collect();
        Ok(plan
            .targets
            .iter()
            .map(|target| {
                let path = &target.entry.path;
                let status = if in_use.covers_checkout(path) {
                    CheckoutStatus::InUse
                } else if by_path.get(path.as_path()) == Some(&target.entry.branch.as_deref()) {
                    remove_checkout(&plan.git, target)
                } else {
                    CheckoutStatus::Replaced
                };
                CleanupCheckoutResult {
                    path: path.to_string_lossy().into_owned(),
                    status,
                }
            })
            .collect())
    })?
}

#[cfg(test)]
fn purging_paths(orphans: &[WorktreeEntry]) -> HashSet<std::path::PathBuf> {
    orphans
        .iter()
        .filter(|wt| GitWorktree::is_purging(&wt.path))
        .map(|wt| wt.path.clone())
        .collect()
}

#[cfg(test)]
thread_local! {
    static AFTER_PROFILE_LISTING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The sessions of every profile. Fails if any store cannot be read.
fn all_sessions() -> Result<Vec<Instance>> {
    let mut all = Vec::new();
    for profile in crate::session::list_profiles()? {
        let rows = Storage::open_unwatched(&profile)
            .and_then(|storage| storage.load_instances_complete())
            .with_context(|| format!("Cannot read the sessions of profile '{profile}'"))?;
        all.extend(rows);
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::orphans::find_orphaned_sessions;
    use std::path::PathBuf;

    fn remove_orphaned_sessions(storage: &Storage, orphans: &[Instance]) -> Result<usize> {
        let storage = Storage::open_unwatched(storage.profile())?;
        let profile = BoundProfile::from_storage(&storage)?;
        let rows = orphans
            .iter()
            .map(|row| (row.id.clone(), RowIdentity::of(row).unwrap()))
            .collect();
        super::remove_orphaned_sessions(&storage, &profile, rows, &mut Vec::new())
    }

    fn checkout_targets(
        orphans: &[WorktreeEntry],
        purging: &HashSet<PathBuf>,
        changed: &HashSet<PathBuf>,
    ) -> Vec<CheckoutTarget> {
        orphans
            .iter()
            .map(|entry| CheckoutTarget {
                identity: checkout_identity(&entry.path),
                entry: entry.clone(),
                purging: purging.contains(&entry.path),
                changed: changed.contains(&entry.path),
            })
            .collect()
    }

    fn remove_orphaned_worktrees(
        git: &GitWorktree,
        orphans: &[WorktreeEntry],
        purging: &HashSet<PathBuf>,
        changed: &HashSet<PathBuf>,
    ) -> usize {
        checkout_targets(orphans, purging, changed)
            .iter()
            .filter(|target| matches!(remove_checkout(git, target), CheckoutStatus::Removed))
            .count()
    }

    fn remove_confirmed_worktrees(
        git: &GitWorktree,
        orphans: &[WorktreeEntry],
        purging: &HashSet<PathBuf>,
        changed: &HashSet<PathBuf>,
    ) -> Result<usize> {
        let results = super::remove_confirmed_worktrees(&CheckoutPlan {
            git: GitWorktree::new(git.repo_path.clone())?,
            repo_identity: directory_identity(&git.repo_path)?,
            targets: checkout_targets(orphans, purging, changed),
        })?;
        Ok(results
            .iter()
            .filter(|row| matches!(row.status, CheckoutStatus::Removed))
            .count())
    }

    /// An abandoned purge listed by cleanup cannot host a new session, and if recovery keeps and
    /// unhides it before cleanup is confirmed, cleanup spares it for whoever adopts it.
    #[test]
    fn cleanup_removes_an_abandoned_purge_only_while_still_marked() {
        for kept in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?}");
            };
            git(&["init", "-q"]);
            git(&["commit", "-q", "--allow-empty", "-m", "init"]);
            let git_wt = GitWorktree::new(repo.clone()).unwrap();
            let aside = tmp.path().join(".aoe-purge-x");
            git_wt.create_worktree("feat", &aside, true, None).unwrap();
            drop(GitWorktree::mark_purging(&aside).unwrap());
            GitWorktree::await_purge_released(&aside);
            let aside = aside.canonicalize().unwrap();

            let (orphans, _) = find_orphaned_worktrees(&[], &git_wt).unwrap();
            let purging = purging_paths(&orphans);
            assert!(
                purging.contains(&aside),
                "kept {kept}: abandoned purge not listed"
            );
            let inside = aside.join("src");
            std::fs::create_dir(&inside).unwrap();
            let nested = aside.join("nested");
            std::fs::create_dir(&nested).unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&nested)
                .status()
                .unwrap()
                .success());
            for path in [&aside, &inside, &nested] {
                assert!(
                    crate::session::builder::ensure_not_purging(path).is_err(),
                    "kept {kept}: a session could take {}",
                    path.display()
                );
            }
            if kept {
                GitWorktree::unmark_purging(&aside).unwrap();
            }

            let removed = remove_orphaned_worktrees(&git_wt, &orphans, &purging, &HashSet::new());
            assert_eq!(removed, usize::from(!kept), "kept {kept}");
            assert_eq!(aside.exists(), kept, "kept {kept}");
        }
    }

    /// Cleanup lists rows, then removes them only if they are still orphaned: a purge may restore a
    /// checkout in between, or hold the row while it runs.
    #[test]
    #[serial_test::serial]
    fn cleanup_removes_only_rows_still_orphaned() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        let storage = Storage::new_unwatched("cleanup").unwrap();
        let row = |name: &str| {
            let mut inst = Instance::new(name, tmp.path().join(name).to_str().unwrap());
            inst.worktree_info = Some(crate::session::WorktreeInfo {
                branch: name.to_string(),
                main_repo_path: tmp.path().join("main").to_string_lossy().into_owned(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            inst
        };
        let (gone, restored, locked, mut reserved) =
            (row("gone"), row("restored"), row("locked"), row("reserved"));
        reserved
            .try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Purge,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
        let rows = vec![gone.clone(), restored.clone(), locked.clone(), reserved];
        storage
            .update(|instances, _groups| {
                instances.extend(rows.clone());
                Ok(())
            })
            .unwrap();

        let orphans = find_orphaned_sessions(&rows);
        let ids = |rows: &[Instance]| rows.iter().map(|r| r.title.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&orphans), ["gone", "restored", "locked"]);

        std::fs::create_dir(&restored.project_path).unwrap();
        let _purging = storage.acquire_instance_lifecycle_lock(&locked.id).unwrap();
        assert_eq!(remove_orphaned_sessions(&storage, &orphans).unwrap(), 1);
        let left = storage.load().unwrap();
        assert_eq!(ids(&left), ["restored", "locked", "reserved"]);
    }

    /// A session created on, or inside, a listed candidate after listing keeps its checkout.
    #[test]
    #[serial_test::serial]
    fn cleanup_spares_candidates_a_session_adopted_after_listing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let git_wt = GitWorktree::new(repo.clone()).unwrap();
        let mut paths = Vec::new();
        for name in ["inside", "equal", "free"] {
            let path = tmp.path().join(name);
            git_wt.create_worktree(name, &path, true, None).unwrap();
            paths.push(path.canonicalize().unwrap());
        }

        let (orphans, _) = find_orphaned_worktrees(&[], &git_wt).unwrap();
        assert_eq!(orphans.len(), 3);
        let purging = purging_paths(&orphans);

        let nested = paths[0].join("sub");
        std::fs::create_dir(&nested).unwrap();
        for (profile, path) in [("one", &nested), ("two", &paths[1])] {
            Storage::new_unwatched(profile)
                .unwrap()
                .update(|instances, _groups| {
                    instances.push(Instance::new("adopted", path.to_str().unwrap()));
                    Ok(())
                })
                .unwrap();
        }

        let removed =
            remove_confirmed_worktrees(&git_wt, &orphans, &purging, &HashSet::new()).unwrap();
        assert_eq!(removed, 1);
        assert!(paths[0].exists() && paths[1].exists());
        assert!(!paths[2].exists());
    }

    /// Two live workspace sessions, each with a checkout of one repository. The second records only
    /// its folder, as a fork made before #6866 does. The checkouts are clean, since changes alone
    /// would keep them.
    fn workspace_sessions(tmp: &Path) -> (GitWorktree, Vec<PathBuf>, Vec<Instance>) {
        let (repo, folders) = (tmp.join("repo"), [tmp.join("recorded"), tmp.join("folder")]);
        let init = git2::Repository::init(&repo).unwrap();
        crate::git::test_support::commit(&init, Some("HEAD"), &[], &[], None);
        let git_wt = GitWorktree::new(repo.clone()).unwrap();
        let mut checkouts = Vec::new();
        let mut rows = Vec::new();
        // The recorded checkout is not directly in the folder, so only its record names it.
        for (branch, folder, name) in [
            ("recorded", &folders[0], "nested/api"),
            ("folder", &folders[1], "api"),
        ] {
            let checkout = folder.join(name);
            git_wt
                .create_worktree(branch, &checkout, true, None)
                .unwrap();
            rows.push(Instance::new(branch, folder.to_str().unwrap()));
            checkouts.push(checkout);
        }
        // An empty `.git` does not make the folder a repository.
        std::fs::create_dir(folders[1].join(".git")).unwrap();
        rows[0].workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "recorded".into(),
            workspace_dir: rows[0].project_path.clone(),
            repos: vec![crate::session::WorkspaceRepo {
                name: "api".into(),
                source_path: repo.to_string_lossy().into_owned(),
                branch: "recorded".into(),
                worktree_path: checkouts[0].to_string_lossy().into_owned(),
                main_repo_path: repo.to_string_lossy().into_owned(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        (git_wt, checkouts, rows)
    }

    #[test]
    #[serial_test::serial]
    fn cleanup_spares_a_checkout_recreated_at_the_previewed_path() {
        let home = crate::session::test_support::isolate_app_dir();
        Storage::new_unwatched("default").unwrap();
        let repo = home.path().join("repo");
        let checkout = home.path().join("checkout");
        let init = git2::Repository::init(&repo).unwrap();
        crate::git::test_support::commit(&init, Some("HEAD"), &[], &[], None);
        let git = GitWorktree::new(repo.clone()).unwrap();
        git.create_worktree("feature", &checkout, true, None)
            .unwrap();

        let (orphans, _) = find_orphaned_worktrees(&[], &git).unwrap();
        let plan = CheckoutPlan {
            git,
            repo_identity: directory_identity(&repo).unwrap(),
            targets: checkout_targets(&orphans, &HashSet::new(), &HashSet::new()),
        };
        // Keep the original inodes allocated so a filesystem cannot reuse them in the fixture.
        let _dir = AnchoredDir::open(&checkout).unwrap();
        let _admin = linked_admin_dir(&checkout).unwrap();
        plan.git.remove_worktree(&checkout, true).unwrap();
        plan.git
            .create_worktree("feature", &checkout, false, None)
            .unwrap();
        let outcome = super::remove_confirmed_worktrees(&plan).unwrap();
        assert!(matches!(outcome[0].status, CheckoutStatus::Replaced));
        assert!(checkout.is_dir());
    }

    /// #7503: a multi-repo session's `project_path` is the folder above its checkouts.
    #[test]
    fn cleanup_does_not_list_checkouts_of_a_workspace_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (git_wt, _, rows) = workspace_sessions(tmp.path());
        for (row, orphan) in rows.iter().zip(["folder", "recorded"]) {
            let (orphans, _) = find_orphaned_worktrees(std::slice::from_ref(row), &git_wt).unwrap();
            let branches: Vec<_> = orphans.iter().filter_map(|wt| wt.branch.clone()).collect();
            assert_eq!(branches, [orphan], "with only session {} left", row.title);
        }
    }

    /// #7503: the check after the prompt keeps them too, whichever profile the session is in.
    #[test]
    #[serial_test::serial]
    fn cleanup_spares_checkouts_of_a_workspace_session_after_the_prompt() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        let (git_wt, checkouts, rows) = workspace_sessions(tmp.path());
        let (orphans, _) = find_orphaned_worktrees(&[], &git_wt).unwrap();
        assert_eq!(orphans.len(), 2);
        for row in rows {
            Storage::new_unwatched(&row.title)
                .unwrap()
                .update(|instances, _groups| {
                    instances.push(row.clone());
                    Ok(())
                })
                .unwrap();
        }

        let removed =
            remove_confirmed_worktrees(&git_wt, &orphans, &HashSet::new(), &HashSet::new())
                .unwrap();

        let kept = checkouts.iter().map(|c| c.exists());
        assert_eq!((removed, kept.collect::<Vec<_>>()), (0, vec![true, true]));
    }

    /// An orphan may hold the only copy of someone's work, so cleanup keeps it when it has changes
    /// or they cannot be ruled out, or had some when listed as kept.
    #[test]
    fn cleanup_keeps_orphans_with_uncommitted_or_unreadable_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let init = git2::Repository::init(&repo).unwrap();
        crate::git::test_support::commit(&init, Some("HEAD"), &[], &[], None);
        let git_wt = GitWorktree::new(repo).unwrap();
        let [clean, changed, unreadable, listed] = ["clean", "changed", "unreadable", "listed"]
            .map(|name| {
                let path = tmp.path().join(name);
                git_wt.create_worktree(name, &path, true, None).unwrap();
                path
            });
        std::fs::write(changed.join("new-file"), "work").unwrap();
        let admin = crate::git::cleanup::read_linked_worktree_gitdir(&unreadable).unwrap();
        std::fs::write(admin.join("index"), "not an index").unwrap();
        let (orphans, _) = find_orphaned_worktrees(&[], &git_wt).unwrap();
        assert_eq!(orphans.len(), 4);
        let kept = orphans.iter().map(|wt| wt.path.clone());
        let kept = kept.filter(|path| path.ends_with("listed")).collect();

        let removed = remove_orphaned_worktrees(&git_wt, &orphans, &HashSet::new(), &kept);

        assert_eq!(removed, 1);
        assert!(!clean.exists());
        assert!(changed.join("new-file").exists() && unreadable.exists() && listed.exists());
    }

    /// Cleanup holds the catalogue lock across the profile listing, so a profile cannot be created
    /// after the listing and go unread.
    #[test]
    #[serial_test::serial]
    fn cleanup_blocks_profile_creation_after_listing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        Storage::new_unwatched("main").unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let git_wt = GitWorktree::new(repo).unwrap();
        let path = tmp.path().join("wt");
        git_wt.create_worktree("wt", &path, true, None).unwrap();
        let (orphans, _) = find_orphaned_worktrees(&[], &git_wt).unwrap();

        let app_dir = crate::session::get_app_dir().unwrap();
        let creator_blocked = std::rc::Rc::new(std::cell::Cell::new(None));
        let seen = creator_blocked.clone();
        AFTER_PROFILE_LISTING.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let creator = crate::session::try_acquire_storage_flock(
                    &app_dir,
                    crate::migrations::v027_isolate_sandbox_stores::LOCK,
                )
                .unwrap();
                seen.set(Some(creator.is_none()));
            }));
        });
        remove_confirmed_worktrees(&git_wt, &orphans, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(creator_blocked.get(), Some(true));
    }

    #[test]
    #[serial_test::serial]
    fn cleanup_keeps_unfinished_trash_row_and_moved_checkout() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        let worktree = root.path().join("worktree");
        let repo = git2::Repository::init(&main).unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        let git = GitWorktree::new(main.clone()).unwrap();
        git.create_worktree("unfinished-trash", &worktree, true, None)
            .unwrap();
        std::fs::write(worktree.join("payload"), b"retained").unwrap();
        let mut row = Instance::new("unfinished trash", worktree.to_str().unwrap());
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "unfinished-trash".into(),
            main_repo_path: main.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        row.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Trash,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now()
                - Instance::LIFECYCLE_RESERVATION_TTL
                - crate::time::Duration::seconds(1),
        )
        .unwrap();
        row.trash();
        let mut uncommitted = row.clone();
        assert!(matches!(
            crate::session::trash::relocate_worktree_to_trash(&mut uncommitted),
            crate::session::trash::RelocateOutcome::Relocated { .. },
        ));
        let storage = Storage::new_unwatched("cleanup").unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let before = std::fs::read(storage.sessions_path()).unwrap();
        assert!(find_orphaned_sessions(std::slice::from_ref(&row)).is_empty());
        assert_eq!(
            remove_orphaned_sessions(&storage, std::slice::from_ref(&row)).unwrap(),
            0
        );
        let (orphans, _) = find_orphaned_worktrees(std::slice::from_ref(&row), &git).unwrap();
        assert!(!orphans
            .iter()
            .any(|entry| entry.path == Path::new(&uncommitted.project_path)));
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
        assert_eq!(
            std::fs::read(Path::new(&uncommitted.project_path).join("payload")).unwrap(),
            b"retained"
        );
    }
}
