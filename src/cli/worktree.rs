//! `agent-of-empires worktree` command implementation

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use std::collections::HashSet;
use std::path::PathBuf;

use crate::git::cleanup::may_have_uncommitted_changes;
use crate::git::{GitWorktree, WorktreeEntry};
use crate::session::deletion::{scan_paths_in_use, PathsInUse};
use crate::session::orphans::{
    find_orphaned_sessions, find_orphaned_worktrees, is_orphaned_session,
};
use crate::session::{Instance, Storage};

#[derive(Subcommand)]
pub enum WorktreeCommands {
    /// List all worktrees in current repository
    #[command(alias = "ls")]
    List,

    /// Show worktree information for a session
    Info {
        /// Session ID or title
        identifier: String,
    },

    /// Cleanup orphaned worktrees
    Cleanup {
        /// Clean up only orphaned Session records through the Daemon; never remove checkouts
        ///
        /// Keeps records with runtime ownership or stored history.
        #[arg(long)]
        sessions_only: bool,

        /// Skip this many orphaned Session records before previewing a batch
        #[arg(long, requires = "sessions_only")]
        offset: Option<usize>,

        /// Ask for confirmation before removing eligible items (default is dry-run)
        #[arg(short = 'f', long = "force")]
        force: bool,
    },
}

#[tracing::instrument(target = "cli.session", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, command: WorktreeCommands) -> Result<()> {
    match command {
        WorktreeCommands::List => list_worktrees().await,
        WorktreeCommands::Info { identifier } => show_info(profile, &identifier).await,
        WorktreeCommands::Cleanup {
            force,
            sessions_only: false,
            ..
        } => cleanup_orphaned(profile, force).await,
        WorktreeCommands::Cleanup {
            force,
            sessions_only: true,
            offset,
        } => cleanup_session_records(profile, force, offset.unwrap_or_default()).await,
    }
}

async fn cleanup_session_records(profile: &str, force: bool, offset: usize) -> Result<()> {
    use super::terminal_text;
    use crate::acp::client::HttpClient;
    use crate::daemon::{
        ApiErrorCode, DaemonClientError, OrphanSessionApplyBody, OrphanSessionKeepReason,
        OrphanSessionPlanBody,
    };
    use std::io::{self, Write};

    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = super::daemon_start::require_config_daemon().await?;
    let (client, info, _) = HttpClient::new(endpoint)?.runtime_mutation_client().await?;
    anyhow::ensure!(
        info.cli_orphan_session_cleanup,
        "Daemon does not support Session-only cleanup; upgrade the Daemon"
    );
    let plan = client
        .plan_orphan_sessions(
            &OrphanSessionPlanBody {
                profile: (!profile.is_empty()).then(|| profile.to_owned()),
                prepare_apply: force,
                offset,
            },
            &info.epoch,
        )
        .await?
        .outcome;

    println!(
        "Orphaned Sessions in profile '{}':",
        terminal_text(&plan.profile)
    );
    for row in &plan.sessions {
        println!(
            "  {} ({})",
            terminal_text(&row.title),
            terminal_text(&row.id)
        );
        println!("    Missing checkout: {}", terminal_text(&row.missing_path));
    }
    if !plan.unchecked.is_empty() {
        println!("Sessions whose checkout could not be verified (not eligible for cleanup):");
        for row in &plan.unchecked {
            println!(
                "  {} ({})",
                terminal_text(&row.title),
                terminal_text(&row.id)
            );
            if let Some(reason) = &row.reason {
                println!("    {}", terminal_text(reason));
            }
        }
        if plan.more_unchecked > 0 {
            println!(
                "  {} more Sessions could not be verified.",
                plan.more_unchecked
            );
        }
    }
    if plan.sessions.is_empty() {
        println!(
            "No verified orphaned Sessions at this offset ({} total).",
            plan.total_candidates
        );
        return Ok(());
    }
    if plan.sessions.len() < plan.total_candidates {
        println!(
            "Showing {} of {} orphaned Sessions (offset {offset}). Use --offset to skip a busy batch.",
            plan.sessions.len(),
            plan.total_candidates
        );
    }
    if !force {
        println!("Dry-run: use --force to confirm removal of Session records.");
        return Ok(());
    }
    let plan_id = plan
        .plan_id
        .context("Daemon did not return an applicable cleanup plan")?;
    print!(
        "Remove these {} Session records (no checkouts)? (y/N): ",
        plan.sessions.len()
    );
    io::stdout().flush()?;
    let mut response = String::new();
    let input = io::stdin().read_line(&mut response);
    if input.is_err() || !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        let _ = client
            .apply_orphan_session_plan(
                &OrphanSessionApplyBody {
                    plan_id,
                    discard: true,
                },
                &info.epoch,
            )
            .await;
        input?;
        println!("Cleanup cancelled.");
        return Ok(());
    }
    let outcome = client
        .apply_orphan_session_plan(
            &OrphanSessionApplyBody {
                plan_id,
                discard: false,
            },
            &info.epoch,
        )
        .await
        .map_err(|error| match &error {
            DaemonClientError::Status {
                code: Some(ApiErrorCode::StaleTarget),
                ..
            } => anyhow!("Cleanup plan is no longer applicable; run a fresh preview."),
            DaemonClientError::Status {
                code:
                    Some(
                        ApiErrorCode::RuntimeEpochMismatch
                        | ApiErrorCode::CleanupInventoryUnavailable
                        | ApiErrorCode::ReadOnly
                        | ApiErrorCode::CityhallMode
                        | ApiErrorCode::AccessPolicyDenied,
                    ),
                ..
            } => error.into(),
            _ => anyhow!(error).context(
                "Cleanup outcome unconfirmed; inspect the same Daemon before trying again",
            ),
        })?
        .outcome;
    for id in &outcome.removed {
        println!("Removed Session {}", terminal_text(id));
    }
    for row in outcome.kept {
        let reason = match row.reason {
            OrphanSessionKeepReason::Busy => "busy",
            OrphanSessionKeepReason::Changed => "no longer matches the preview",
            OrphanSessionKeepReason::WorkerUnretired => "Worker retirement is not proven",
            OrphanSessionKeepReason::TerminalUnretired => "Terminal retirement is not proven",
            OrphanSessionKeepReason::SandboxUnretired => {
                "Sandbox container retirement is not proven"
            }
            OrphanSessionKeepReason::HistoryRetained => {
                "Conversation binding or history exists or could not be checked; use normal purge"
            }
        };
        println!("Kept Session {}: {reason}", terminal_text(&row.id));
    }
    Ok(())
}

async fn list_worktrees() -> Result<()> {
    let current_dir = std::env::current_dir()?;

    if !GitWorktree::is_git_repo(&current_dir) {
        bail!("Not in a git repository\nTip: Navigate to a git repository first");
    }

    let main_repo = GitWorktree::find_main_repo(&current_dir)?;
    let git_wt = GitWorktree::new(main_repo)?;

    let worktrees = git_wt.list_worktrees()?;

    println!("Git Worktrees:\n");
    println!("{:<40} {:<30} {:<10}", "PATH", "BRANCH", "TYPE");
    println!("{}", "=".repeat(80));

    for wt in &worktrees {
        let branch = wt.branch.clone().unwrap_or_else(|| {
            if wt.is_detached {
                "(detached)".to_string()
            } else {
                "(unknown)".to_string()
            }
        });

        let wt_type = if wt.path == git_wt.repo_path {
            "main"
        } else {
            "worktree"
        };

        let shortened_path = crate::util::collapse_tilde(&wt.path.to_string_lossy());

        println!("{:<40} {:<30} {:<10}", shortened_path, branch, wt_type);
    }

    println!("\nTotal: {} worktrees", worktrees.len());

    Ok(())
}

async fn show_info(profile: &str, identifier: &str) -> Result<()> {
    let storage = Storage::open_reference(profile)?;
    let (instances, _) = storage.load_with_groups()?;

    let session = super::resolve_session(identifier, &instances)?;

    if let Some(wt_info) = &session.worktree_info {
        println!("Worktree Information:\n");
        println!("  Session:       {}", session.title);
        println!("  Branch:        {}", wt_info.branch);
        println!("  Worktree Path: {}", session.project_path);
        println!("  Main Repo:     {}", wt_info.main_repo_path);
        println!(
            "  Managed by aoe: {}",
            if wt_info.managed_by_aoe { "Yes" } else { "No" }
        );
        println!("  Created at:    {}", wt_info.created_at.to_ymd_hms());

        let worktree_path = PathBuf::from(&session.project_path);
        if worktree_path.exists() {
            println!("\n  Status:        ✓ Worktree exists");
        } else {
            println!("\n  Status:        ✗ Worktree missing (orphaned session)");
            println!("  Tip:           Run 'aoe worktree cleanup' to remove orphaned sessions");
        }
    } else if let Some(ws_info) = &session.workspace_info {
        println!("Workspace Information:\n");
        println!("  Session:       {}", session.title);
        println!("  Branch:        {}", ws_info.branch);
        println!("  Workspace Dir: {}", ws_info.workspace_dir);
        println!("  Repos:         {}", ws_info.repos.len());
        println!(
            "  Cleanup on delete: {}",
            if ws_info.cleanup_on_delete {
                "Yes"
            } else {
                "No"
            }
        );
        println!("  Created at:    {}", ws_info.created_at.to_ymd_hms());
        println!();
        for repo in &ws_info.repos {
            println!("  Repository: {}", repo.name);
            println!("    Source:    {}", repo.source_path);
            println!("    Worktree:  {}", repo.worktree_path);
            println!("    Main Repo: {}", repo.main_repo_path);
            println!(
                "    Managed:   {}",
                if repo.managed_by_aoe { "Yes" } else { "No" }
            );
            let wt_path = PathBuf::from(&repo.worktree_path);
            if wt_path.exists() {
                println!("    Status:    Exists");
            } else {
                println!("    Status:    Missing");
            }
            println!();
        }
    } else {
        bail!(
            "Session '{}' is not associated with a worktree",
            session.title
        );
    }

    Ok(())
}

/// Removes the listed rows that are still orphaned, judged again under each row's lifecycle lock
/// and the store lock. Returns how many were removed.
pub(crate) fn remove_orphaned_sessions(storage: &Storage, orphans: &[Instance]) -> Result<usize> {
    let mut held = Vec::new();
    let mut ids = HashSet::new();
    for orphan in orphans {
        match storage.try_acquire_instance_lifecycle_lock(&orphan.id)? {
            Some(lock) => {
                held.push(lock);
                ids.insert(orphan.id.clone());
            }
            None => eprintln!("✗ Skipped session {}: it is busy", orphan.id),
        }
    }
    let mut removed = 0;
    storage.update(|instances, _groups| {
        let now = crate::time::Timestamp::now();
        let before = instances.len();
        instances.retain(|inst| !(ids.contains(&inst.id) && is_orphaned_session(inst, now)));
        removed = before - instances.len();
        Ok(())
    })?;
    Ok(removed)
}

/// The listed worktrees that are abandoned purges, which keep that classification until removal.
pub(crate) fn purging_paths(orphans: &[WorktreeEntry]) -> HashSet<PathBuf> {
    orphans
        .iter()
        .filter(|wt| GitWorktree::is_purging(&wt.path))
        .map(|wt| wt.path.clone())
        .collect()
}

/// Removes the listed orphaned worktrees and returns how many were removed. An abandoned purge is
/// removed only while it is still marked and its claim held: recovery may since have kept it for
/// a session to adopt. Any other checkout with uncommitted changes, now or when listed (`changed`),
/// is kept; an interrupted purge always looks changed, and its session was already deleted on
/// request.
pub(crate) fn remove_orphaned_worktrees(
    git_wt: &GitWorktree,
    orphans: &[WorktreeEntry],
    purging: &HashSet<PathBuf>,
    changed: &HashSet<PathBuf>,
) -> usize {
    let mut removed = 0;
    for wt in orphans {
        let _claim = if purging.contains(&wt.path) {
            let Some(claim) = GitWorktree::claim_abandoned_purge(&wt.path) else {
                eprintln!(
                    "✗ Skipped {}: its purge was resumed or kept",
                    wt.path.display()
                );
                continue;
            };
            Some(claim)
        } else if GitWorktree::is_purging(&wt.path) {
            eprintln!("✗ Skipped {}: its purge is in progress", wt.path.display());
            continue;
        } else if changed.contains(&wt.path) || may_have_uncommitted_changes(&wt.path) {
            // Git needs the second --force because AoE locks its worktrees.
            eprintln!(
                "✗ Kept {}: it had uncommitted changes, or could not be read. To remove it anyway:\n    git -C {} worktree remove --force --force {}",
                wt.path.display(),
                shell_words::quote(&git_wt.repo_path.to_string_lossy()),
                shell_words::quote(&wt.path.to_string_lossy()),
            );
            continue;
        } else {
            None
        };
        match git_wt.remove_worktree(&wt.path, true) {
            Ok(_) => {
                println!("✓ Removed worktree: {}", wt.path.display());
                removed += 1;
            }
            Err(e) => {
                eprintln!("✗ Failed to remove {}: {}", wt.path.display(), e);
            }
        }
    }
    removed
}

#[cfg(test)]
thread_local! {
    static AFTER_PROFILE_LISTING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Removes the confirmed worktrees that no session in any profile uses. The rows are
/// read, and the removal done, while every store is locked, so no session can adopt a path in
/// between. Fails closed: if a store cannot be read, nothing is removed.
pub(crate) fn remove_confirmed_worktrees(
    git_wt: &GitWorktree,
    orphans: &[WorktreeEntry],
    purging: &HashSet<PathBuf>,
    changed: &HashSet<PathBuf>,
) -> Result<usize> {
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
        let (kept, free): (Vec<_>, Vec<_>) = orphans
            .iter()
            .cloned()
            .partition(|wt| in_use.covers_checkout(&wt.path));
        for wt in &kept {
            eprintln!("✗ Skipped {}: a session now uses it", wt.path.display());
        }
        Ok(remove_orphaned_worktrees(git_wt, &free, purging, changed))
    })?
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

async fn cleanup_orphaned(profile: &str, force: bool) -> Result<()> {
    let storage = Storage::open_unwatched(profile)?;
    let (instances, _groups) = storage.load_with_groups()?;

    let orphaned_sessions = find_orphaned_sessions(&instances);
    let mut orphaned_worktrees = Vec::new();
    let mut protected_worktrees = Vec::new();
    let mut checked = Ok(());
    let current_dir = std::env::current_dir()?;
    if GitWorktree::is_git_repo(&current_dir) {
        let main_repo = GitWorktree::find_main_repo(&current_dir)?;
        let git_wt = GitWorktree::new(main_repo)?;
        match all_sessions() {
            Ok(all) => {
                (orphaned_worktrees, protected_worktrees) = find_orphaned_worktrees(&all, &git_wt)?;
            }
            Err(error) => {
                eprintln!("✗ Worktrees not checked: {error:#}");
                checked = Err(anyhow!("No worktree was checked or removed"));
            }
        }
    }
    let purging = purging_paths(&orphaned_worktrees);
    let changed: HashSet<PathBuf> = orphaned_worktrees
        .iter()
        .filter(|wt| !purging.contains(&wt.path) && may_have_uncommitted_changes(&wt.path))
        .map(|wt| wt.path.clone())
        .collect();
    let removable = orphaned_worktrees.len() - changed.len();

    if !protected_worktrees.is_empty() {
        println!("Skipped (default-branch checkouts, never removed):\n");
        for wt in &protected_worktrees {
            let unknown = "(unknown)".to_string();
            let branch = wt.branch.as_ref().unwrap_or(&unknown);
            println!("  • {}", wt.path.display());
            println!("    Branch: {}", branch);
        }
        println!();
    }

    if orphaned_sessions.is_empty() && orphaned_worktrees.is_empty() {
        checked?;
        println!("✓ No orphaned worktrees or sessions found");
        return Ok(());
    }

    if !orphaned_sessions.is_empty() {
        println!("Orphaned Sessions (worktree deleted but session remains):\n");
        for inst in &orphaned_sessions {
            println!("  • {} ({})", inst.title, inst.id);
            println!("    Missing worktree: {}", inst.project_path);
        }
        println!();
    }

    if !orphaned_worktrees.is_empty() {
        println!("Orphaned Worktrees (worktree exists but no session):\n");
        for wt in &orphaned_worktrees {
            let unknown = "(unknown)".to_string();
            let branch = wt.branch.as_ref().unwrap_or(&unknown);
            println!("  • {}", wt.path.display());
            println!("    Branch: {}", branch);
            if changed.contains(&wt.path) {
                println!("    Uncommitted changes: kept");
            }
        }
        println!();
    }

    if !force {
        println!("This is a dry-run. Use --force to actually remove orphaned items.");
        println!();
        println!("What would be cleaned up:");
        println!("  - {} orphaned sessions", orphaned_sessions.len());
        println!("  - {removable} orphaned worktrees");
        return checked;
    }

    use std::io::{self, Write};

    print!("\nProceed with cleanup? This will:\n");
    println!("  - Remove {} sessions from aoe", orphaned_sessions.len());
    println!("  - Delete {removable} worktree directories");
    print!("(y/N): ");
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    let response = response.trim().to_lowercase();

    if response != "y" && response != "yes" {
        println!("Cleanup cancelled");
        return checked;
    }

    let mut removed_count = 0;

    if !orphaned_sessions.is_empty() {
        let removed = remove_orphaned_sessions(&storage, &orphaned_sessions)?;
        removed_count += removed;
        println!("✓ Removed {removed} orphaned sessions");
    }

    if !orphaned_worktrees.is_empty() {
        let current_dir = std::env::current_dir()?;
        let main_repo = GitWorktree::find_main_repo(&current_dir)?;
        let git_wt = GitWorktree::new(main_repo)?;

        removed_count +=
            remove_confirmed_worktrees(&git_wt, &orphaned_worktrees, &purging, &changed)?;
    }

    checked?;
    println!("\n✓ Cleanup complete: {} items removed", removed_count);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
