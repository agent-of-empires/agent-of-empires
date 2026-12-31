//! Repair missing managed worktree paths from Git before rename or attach preflight.
//! Existing paths remain authoritative; ambiguous or already-owned candidates are rejected.
//! Reference writes and their listing cache share the app-wide identity exclusion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::acp::establishment::EstablishmentRefusal;
use crate::git::{GitWorktree, WorktreeEntry};
use crate::session::storage::Storage;
use crate::session::{Instance, WorktreeInfo};

/// Where a managed worktree session's checkout actually is, relative to the
/// path the session recorded.
#[derive(Debug, PartialEq, Eq)]
pub enum WorktreePathResolution {
    /// The recorded path is present on disk, or the session is not an
    /// aoe-managed worktree. Nothing to reconcile.
    Current,
    /// Exactly one live worktree checks out the session's branch, at a
    /// different path than the one recorded.
    Moved(PathBuf),
    /// No unique live checkout of the branch was discoverable. Deliberately
    /// not phrased as "deleted": [`GitWorktree::list_worktrees`] omits linked
    /// entries whose path it cannot canonicalize, so a removed worktree, a
    /// dead registration, and a plain `mv` (which leaves git's record naming
    /// the old path) all land here indistinguishably. If absent and
    /// inaccessible ever need different handling, the upgrade path is to feed
    /// the selector a lossless `git worktree list --porcelain` inventory
    /// instead.
    Missing,
    /// More than one live worktree checks out the branch. The recorded path is
    /// left alone; picking one could point the session at another session's
    /// checkout.
    Ambiguous(Vec<PathBuf>),
}

/// Pick the live worktree that owns `branch`, if there is exactly one.
///
/// Split out from the git call so the selection rules are testable without a
/// repo. Never returns [`WorktreePathResolution::Current`]: the callers
/// short-circuit on a present recorded path before there is anything to select
/// between.
///
/// Canonicalizing doubles as the liveness filter, since it fails for a path
/// that is not there, and as the de-duplicator. Both matter:
/// `list_worktrees` canonicalizes linked worktrees but leaves the main
/// worktree's path as configured, so on macOS, where `/var` is a symlink to
/// `/private/var`, one checkout can arrive under two spellings and would
/// otherwise read as [`WorktreePathResolution::Ambiguous`].
fn select_live_worktree(
    entries: &[WorktreeEntry],
    branch: &str,
    main_repo: &Path,
) -> WorktreePathResolution {
    // The main worktree is never a candidate.
    let main = main_repo
        .canonicalize()
        .unwrap_or_else(|_| main_repo.to_path_buf());
    let mut candidates: Vec<PathBuf> = entries
        .iter()
        .filter(|entry| !entry.is_detached && entry.branch.as_deref() == Some(branch))
        .filter_map(|entry| entry.path.canonicalize().ok())
        .filter(|path| path != &main)
        .collect();
    candidates.sort();
    candidates.dedup();

    match candidates.len() {
        0 => WorktreePathResolution::Missing,
        1 => WorktreePathResolution::Moved(candidates.remove(0)),
        _ => WorktreePathResolution::Ambiguous(candidates),
    }
}

/// One pass's worth of `git worktree list` results, keyed by main repo path.
///
/// [`GitWorktree::list_worktrees`] opens the repo once for the listing and
/// again per registered worktree (`get_current_branch`), so N broken sessions
/// sharing a repo that holds M worktrees would otherwise cost N*(M+1) libgit2
/// opens. The TUI pays that synchronously before its first paint, and a
/// worktree-heavy repo makes M large, so the whole sweep shares one cache.
#[derive(Default)]
pub struct ReconcileCache(HashMap<String, Vec<WorktreeEntry>>);

impl ReconcileCache {
    /// The listing for `main_repo`, fetched once per pass.
    ///
    /// A failure is not cached: it is nearly always "this repo is unreachable
    /// right now", and the next session in the same repo should get a fresh
    /// attempt rather than inherit a stale verdict.
    fn entries(&mut self, main_repo: &str) -> crate::git::error::Result<&[WorktreeEntry]> {
        if !self.0.contains_key(main_repo) {
            let git = GitWorktree::new(PathBuf::from(main_repo))?;
            self.0.insert(main_repo.to_string(), git.list_worktrees()?);
        }
        Ok(&self.0[main_repo])
    }
}

/// Inspect a missing checkout without committing a repaired path.
pub fn inspect_worktree_path(
    inst: &Instance,
    cache: &mut ReconcileCache,
) -> crate::git::error::Result<WorktreePathResolution> {
    let Some(info) = inst.worktree_info.as_ref() else {
        return Ok(WorktreePathResolution::Current);
    };
    if inst.pending_attach_move.is_some()
        || inst.is_trashed()
        || !info.managed_by_aoe
        || Path::new(&inst.project_path).exists()
    {
        return Ok(WorktreePathResolution::Current);
    }
    Ok(resolve_worktree_path(
        cache.entries(&info.main_repo_path)?,
        Path::new(&inst.project_path),
        info,
    ))
}

/// The other session working in `found`, as its own checkout or as one of a multi-repo workspace.
fn worktree_path_claimant<'a>(
    rows: &'a [Instance],
    id: &str,
    found: &Path,
) -> Option<&'a Instance> {
    let is_found = |path: &str| Path::new(path).canonicalize().ok().as_deref() == Some(found);
    rows.iter().find(|row| {
        row.id != id
            && (is_found(&row.project_path)
                || row
                    .all_repos()
                    .iter()
                    .any(|repo| is_found(&repo.worktree_path)))
    })
}

/// Resolve where `info`'s checkout is, given git's current worktree listing.
///
/// Takes the entries rather than a [`GitWorktree`] so one listing can serve
/// every session in a repo; obtaining it is [`ReconcileCache`]'s job, which
/// keeps the "git could not be consulted" failure distinct from
/// [`WorktreePathResolution::Missing`] by surfacing it before this is called.
pub fn resolve_worktree_path(
    entries: &[WorktreeEntry],
    recorded: &Path,
    info: &WorktreeInfo,
) -> WorktreePathResolution {
    if !info.managed_by_aoe || recorded.exists() {
        return WorktreePathResolution::Current;
    }
    select_live_worktree(entries, &info.branch, Path::new(&info.main_repo_path))
}

/// Reconcile the current durable row under app-wide reference exclusion.
/// The supplied store, not `source_profile`, determines the profile.
pub fn reconcile_and_persist(
    storage: &Storage,
    inst: &mut Instance,
) -> anyhow::Result<WorktreePathResolution> {
    let _identity = crate::session::acquire_session_identity_lock()?;
    let Some(mut fresh) = storage.load()?.into_iter().find(|row| row.id == inst.id) else {
        return Ok(WorktreePathResolution::Current);
    };
    let resolution = reconcile_and_persist_locked(storage, &mut fresh, &mut Default::default())?;
    fresh.source_profile = std::mem::take(&mut inst.source_profile);
    *inst = fresh;
    Ok(resolution)
}

/// Caller retains identity exclusion from the row/cache reads through commit.
pub fn reconcile_and_persist_locked(
    storage: &dyn crate::session::SessionStore,
    inst: &mut Instance,
    cache: &mut ReconcileCache,
) -> anyhow::Result<WorktreePathResolution> {
    let resolution = inspect_worktree_path(inst, cache)?;
    if resolution == WorktreePathResolution::Current {
        return Ok(resolution);
    }
    let info = inst.worktree_info.as_ref().expect("managed worktree");
    match &resolution {
        WorktreePathResolution::Moved(found) => {
            let structured = inst.is_structured();
            let id = inst.id.clone();
            let stale = inst.project_path.clone();
            let new_path = found.to_string_lossy().into_owned();
            // Revalidate the target and competing claims in the same commit.
            let mut claimed_by: Option<String> = None;
            let applied = storage.update(|instances, _groups| {
                let Some(index) = instances.iter().position(|row| row.id == id) else {
                    return Ok(false);
                };
                let stored = &instances[index];
                anyhow::ensure!(
                    stored.is_structured() == structured,
                    "session execution mode changed during worktree reconciliation"
                );
                if stored.project_path != stale
                    || stored.is_trashed()
                    || !stored.worktree_info.as_ref().is_some_and(|current| {
                        current.managed_by_aoe
                            && current.branch == info.branch
                            && current.main_repo_path == info.main_repo_path
                    })
                {
                    return Ok(false);
                }
                anyhow::ensure!(
                    !stored.has_unresolved_acp_establishment(),
                    EstablishmentRefusal::Unresolved
                );
                if let Some(owner) = worktree_path_claimant(instances, &id, found) {
                    claimed_by = Some(owner.id.clone());
                    return Ok(false);
                }
                instances[index].project_path = new_path.clone();
                Ok(true)
            })?;
            if let Some(owner) = claimed_by {
                tracing::warn!(
                    target: "session.worktree",
                    session = %inst.id,
                    branch = %info.branch,
                    owner = %owner,
                    candidate = %found.display(),
                    "the only live checkout of the branch already belongs to another session; refusing to adopt it"
                );
                return Ok(WorktreePathResolution::Current);
            }
            if !applied {
                tracing::info!(
                    target: "session.worktree",
                    session = %inst.id,
                    "session changed during worktree reconciliation; keeping the current record"
                );
                return Ok(WorktreePathResolution::Current);
            }
            inst.project_path = found.to_string_lossy().into_owned();
            tracing::info!(
                target: "session.worktree",
                session = %inst.id,
                branch = %info.branch,
                from = %stale,
                to = %found.display(),
                "reconciled worktree path from git after an external move"
            );
        }
        WorktreePathResolution::Missing => tracing::warn!(
            target: "session.worktree",
            session = %inst.id,
            branch = %info.branch,
            path = %inst.project_path,
            "recorded worktree path is gone and no live worktree checks out the branch; leaving it alone"
        ),
        WorktreePathResolution::Ambiguous(candidates) => tracing::warn!(
            target: "session.worktree",
            session = %inst.id,
            branch = %info.branch,
            candidates = ?candidates,
            "several live worktrees check out the branch; refusing to guess which one this session owns"
        ),
        WorktreePathResolution::Current => {}
    }
    Ok(resolution)
}

/// Reconcile every session in one profile against git's worktree listing.
///
/// Returns true when a row was repointed, so the caller can refresh. One
/// [`ReconcileCache`] is shared across the pass, and a healthy row costs one
/// `stat`, so an untouched profile spawns no git at all.
///
/// Storage is opened unwatched: the callers that sweep a whole profile are
/// background workers whose writes the view picks up from the returned verdict
/// rather than from a local-change notification.
///
/// BLOCKING: opens repos and stats every recorded worktree. Never call it on an
/// event loop or the async runtime.
pub fn reconcile_profile(profile: &str) -> bool {
    let _identity = match crate::session::acquire_session_identity_lock() {
        Ok(guard) => guard,
        Err(error) => {
            tracing::warn!(target: "session.worktree", profile, "worktree path reconciliation skipped: {error}");
            return false;
        }
    };
    let storage = match Storage::open_unwatched(profile) {
        Ok(storage) => storage,
        Err(error) => {
            tracing::warn!(
                target: "session.worktree",
                profile = %profile,
                "worktree path reconciliation skipped: {error}",
            );
            return false;
        }
    };
    let Ok(mut instances) = storage.load() else {
        return false;
    };
    let mut cache = ReconcileCache::default();
    let mut changed = false;
    for instance in &mut instances {
        match reconcile_and_persist_locked(&storage, instance, &mut cache) {
            Ok(WorktreePathResolution::Moved(_)) => changed = true,
            Ok(_) => {}
            Err(error) => tracing::warn!(
                target: "session.worktree",
                session = %instance.id,
                "worktree path reconciliation skipped: {error}",
            ),
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &Path, branch: Option<&str>) -> WorktreeEntry {
        WorktreeEntry {
            path: path.to_path_buf(),
            branch: branch.map(str::to_string),
            is_detached: false,
        }
    }

    #[test]
    #[serial_test::serial]
    fn external_move_leaves_the_unresolved_attempt_at_its_original_path() -> anyhow::Result<()> {
        use crate::acp::establishment::EstablishmentBlockReason;

        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default")?;
        let (main, _repo) = crate::git::test_support::init_repo();
        let root = tempfile::tempdir()?;
        let original = root.path().join("original");
        let moved = root.path().join("moved");
        let git = GitWorktree::new(main.path().to_path_buf())?;
        git.create_worktree("feature", &original, true, None)?;

        let mut row = Instance::new("worktree", original.to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.acp_session_id = Some("retained".into());
        row.worktree_info = Some(WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: main.path().to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        let mut snapshot = row.clone();
        let attempt = row.arm_acp_establishment(&storage, None)?;
        row.block_acp_establishment(&storage, &attempt, EstablishmentBlockReason::Rejected)?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let before = storage.load_instances_complete()?.remove(0);
        let bytes = std::fs::read(storage.sessions_path())?;

        crate::git::test_support::run_git(
            main.path(),
            &["worktree", "unlock", original.to_str().unwrap()],
        );
        crate::git::test_support::run_git(
            main.path(),
            &[
                "worktree",
                "move",
                original.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        let _identity = crate::session::acquire_session_identity_lock()?;
        let error = reconcile_and_persist_locked(&storage, &mut snapshot, &mut Default::default())
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<EstablishmentRefusal>(),
            Some(&EstablishmentRefusal::Unresolved)
        );
        assert!(!original.exists());
        assert!(moved.is_dir());
        assert_eq!(snapshot.project_path, before.project_path);
        assert_eq!(std::fs::read(storage.sessions_path())?, bytes);
        let after = storage.load_instances_complete()?.remove(0);
        assert_eq!(after.project_path, before.project_path);
        assert_eq!(after.acp_establishment, before.acp_establishment);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn reconciliation_waits_for_resource_identity_exclusion() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        let live = root.path().join("live");
        let repo = git2::Repository::init(&main).unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        GitWorktree::new(main.clone())
            .unwrap()
            .create_worktree("work", &live, true, None)
            .unwrap();
        let profile = "reconcile-exclusion";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = Instance::new("moved", root.path().join("gone").to_str().unwrap());
        instance.worktree_info = Some(WorktreeInfo {
            branch: "work".into(),
            main_repo_path: main.to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let identity = crate::session::acquire_session_identity_lock().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let storage = Storage::open_unwatched(profile).unwrap();
            ready_tx.send(()).unwrap();
            done_tx
                .send(reconcile_and_persist(&storage, &mut instance))
                .unwrap();
        });
        ready_rx.recv().unwrap();
        let early = done_rx.recv_timeout(std::time::Duration::from_millis(300));
        let completed_before_release = early.is_ok();
        drop(identity);
        let result = match early {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            Err(error) => panic!("reconcile worker disconnected: {error}"),
        };
        worker.join().unwrap();
        assert!(
            !completed_before_release,
            "reconciliation introduced a resource reference while identity exclusion was held"
        );
        assert_eq!(
            result.unwrap(),
            WorktreePathResolution::Moved(live.canonicalize().unwrap())
        );
        assert_eq!(
            Path::new(&storage.load().unwrap()[0].project_path),
            live.canonicalize().unwrap()
        );
    }

    #[test]
    fn a_multi_repo_sessions_checkout_is_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("workspace/api");
        std::fs::create_dir_all(&live).unwrap();
        let found = live.canonicalize().unwrap();
        let mut workspace = Instance::new("both", dir.path().join("workspace").to_str().unwrap());
        workspace.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "feat".into(),
            workspace_dir: workspace.project_path.clone(),
            repos: vec![crate::session::WorkspaceRepo {
                name: "api".into(),
                source_path: "/repos/api".into(),
                branch: "feat".into(),
                worktree_path: live.to_str().unwrap().into(),
                main_repo_path: "/repos/api".into(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        let rows = [Instance::new("lost", "/gone"), workspace];

        let claimant = worktree_path_claimant(&rows, &rows[0].id, &found);
        assert_eq!(claimant.map(|row| &row.id), Some(&rows[1].id));
        assert!(worktree_path_claimant(&rows, &rows[1].id, &found).is_none());
    }

    #[test]
    fn select_live_worktree_never_guesses() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let other = dir.path().join("other");
        let gone = dir.path().join("gone");
        let main_repo = dir.path().join("main-repo");
        std::fs::create_dir(&live).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir(&main_repo).unwrap();
        let canon_live = live.canonicalize().unwrap();

        let cases = [
            (
                "the one live checkout of the branch is the new location",
                vec![entry(&live, Some("feat"))],
                WorktreePathResolution::Moved(canon_live.clone()),
            ),
            (
                "no entry for the branch",
                vec![entry(&live, Some("other-branch"))],
                WorktreePathResolution::Missing,
            ),
            (
                // A registration git kept but whose directory is gone (a plain
                // `mv`, or a reaped checkout) is not a candidate.
                "the branch's only entry no longer exists on disk",
                vec![entry(&gone, Some("feat"))],
                WorktreePathResolution::Missing,
            ),
            (
                "a detached checkout is never matched",
                vec![WorktreeEntry {
                    is_detached: true,
                    ..entry(&live, Some("feat"))
                }],
                WorktreePathResolution::Missing,
            ),
            (
                "branch comparison is exact, not case-folded",
                vec![entry(&live, Some("Feat"))],
                WorktreePathResolution::Missing,
            ),
            (
                "an entry with no readable branch is skipped",
                vec![entry(&live, None)],
                WorktreePathResolution::Missing,
            ),
            (
                "two live checkouts of one branch are left for a human",
                vec![entry(&live, Some("feat")), entry(&other, Some("feat"))],
                WorktreePathResolution::Ambiguous({
                    let mut both = vec![canon_live.clone(), other.canonicalize().unwrap()];
                    both.sort();
                    both
                }),
            ),
            (
                // `list_worktrees` canonicalizes linked worktrees but not the
                // main one, so one checkout can arrive under two spellings
                // wherever a parent is a symlink (every macOS tempdir).
                "one checkout under two spellings is not ambiguous",
                vec![entry(&live, Some("feat")), entry(&canon_live, Some("feat"))],
                WorktreePathResolution::Moved(canon_live.clone()),
            ),
            (
                // The main repo can be left on the branch once the linked
                // checkout is gone. Selecting it would point the session at
                // the user's primary checkout.
                "the main worktree on the branch is never selected",
                vec![entry(&main_repo, Some("feat"))],
                WorktreePathResolution::Missing,
            ),
            (
                // Nor does excluding it turn a real relocation into an
                // ambiguity.
                "the main worktree does not make a real move ambiguous",
                vec![entry(&main_repo, Some("feat")), entry(&live, Some("feat"))],
                WorktreePathResolution::Moved(canon_live.clone()),
            ),
        ];

        for (name, entries, expected) in cases {
            assert_eq!(
                select_live_worktree(&entries, "feat", &main_repo),
                expected,
                "{name}"
            );
        }
    }
}
