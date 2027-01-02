//! `agent-of-empires worktree` command implementation

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use std::path::PathBuf;

use crate::git::GitWorktree;
use crate::session::Storage;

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
        ApiErrorCode, DaemonClientError, OrphanSessionApplyBody, OrphanSessionPlanBody,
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
        .await
        .map_err(super::maintenance_preview_error)?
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
    print_unchecked_sessions(&plan.unchecked, plan.more_unchecked);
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
        // Best effort: cancelling here never authorizes the plan, even if it cannot be discarded.
        _ = client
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
    print_kept_sessions(outcome.kept, &plan.sessions, &plan.profile);
    Ok(())
}

fn print_unchecked_sessions(rows: &[crate::daemon::UncheckedOrphanSession], more: usize) {
    use super::terminal_text;
    if rows.is_empty() {
        return;
    }
    println!("Sessions whose checkout could not be verified (not eligible for cleanup):");
    for row in rows {
        println!(
            "  {} ({})",
            terminal_text(&row.title),
            terminal_text(&row.id)
        );
        if let Some(reason) = &row.reason {
            println!("    {}", terminal_text(reason));
        }
    }
    if more > 0 {
        println!("  {more} more Sessions could not be verified.");
    }
}

fn print_kept_sessions(
    rows: Vec<crate::daemon::KeptOrphanSession>,
    candidates: &[crate::daemon::OrphanSessionCandidate],
    profile: &str,
) {
    use super::terminal_text;
    use crate::daemon::OrphanSessionKeepReason as Keep;

    if rows.is_empty() {
        return;
    }
    let titles: std::collections::HashMap<_, _> = candidates
        .iter()
        .map(|row| (row.id.as_str(), row.title.as_str()))
        .collect();
    for row in rows {
        let reason = match row.reason {
            Keep::Busy => "it is busy",
            Keep::Changed => "it no longer matches the preview",
            Keep::WorkerUnretired => "AoE could not confirm that its agent stopped",
            Keep::TerminalUnretired => "AoE could not confirm that its terminal closed",
            Keep::SandboxUnretired => "AoE could not confirm that its sandbox was removed",
            Keep::HistoryRetained => "it has a saved conversation, or AoE could not check",
        };
        let id = terminal_text(&row.id);
        if let Some(title) = titles.get(row.id.as_str()) {
            println!("Kept \"{}\" ({id}): {reason}.", terminal_text(title));
        } else {
            println!("Kept Session {id}: {reason}.");
        }
        if matches!(row.reason, Keep::HistoryRetained)
            && id == row.id
            && terminal_text(profile) == profile
        {
            print!("  To permanently delete the Session and its AoE transcript, run `aoe");
            if !profile.is_empty() {
                print!(" --profile {}", shell_words::quote(profile));
            }
            let separator = if id.starts_with('-') { " --" } else { "" };
            println!(" rm --purge{separator} {}`.", shell_words::quote(&id));
        }
    }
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

#[cfg(test)]
#[test]
fn cleanup_distinguishes_stale_preview_from_unknown_delivery() {
    use crate::daemon::{ApiErrorCode, DaemonClientError};
    let stale = cleanup_apply_error(DaemonClientError::Status {
        status: ApiErrorCode::StaleTarget.status(),
        code: Some(ApiErrorCode::StaleTarget),
        body: String::new(),
        truncated: false,
    })
    .to_string();
    assert!(
        stale.contains("Nothing was removed") && stale.contains("same profile"),
        "{stale}"
    );
    let uncertain = cleanup_apply_error(DaemonClientError::Timeout).to_string();
    assert!(
        uncertain.contains("outcome unconfirmed") && uncertain.contains("checkout paths"),
        "{uncertain}"
    );
}

fn cleanup_apply_error(error: crate::daemon::DaemonClientError) -> anyhow::Error {
    use crate::daemon::{ApiErrorCode, DaemonClientError};
    if matches!(
        &error,
        DaemonClientError::Status {
            code: Some(ApiErrorCode::StaleTarget),
            ..
        }
    ) {
        return anyhow!("Nothing was removed. This preview is no longer valid. Rerun the original cleanup command with the same profile and arguments.");
    }
    if super::maintenance_outcome_uncertain(&error) {
        return anyhow!("{}", super::terminal_text(&error.to_string())).context(
            "Cleanup outcome unconfirmed. Compare the preview's Session IDs and checkout paths with the same Daemon and its filesystem before confirming another cleanup",
        );
    }
    super::maintenance_apply_error(error)
}

async fn cleanup_orphaned(profile: &str, force: bool) -> Result<()> {
    use super::terminal_text;
    use crate::daemon::{ApplyMaintenancePlanBody, CleanupCheckoutStatus, WorktreeCleanupPlanBody};
    use std::io::{self, Write};

    let (daemon, info) = super::maintenance_daemon("CLI worktree cleanup", |info| {
        info.cli_worktree_cleanup_guarded
    })
    .await?;
    let plan = daemon
        .plan_worktree_cleanup(
            &WorktreeCleanupPlanBody {
                profile: (!profile.is_empty()).then(|| profile.into()),
                directory: std::env::current_dir()?,
                prepare_apply: force,
            },
            &info.epoch,
        )
        .await
        .map_err(super::maintenance_preview_error)?
        .outcome;

    print_unchecked_sessions(&plan.unchecked_sessions, plan.more_unchecked_sessions);
    if !plan.protected.is_empty() {
        println!("Skipped (default-branch checkouts, never removed):\n");
        for wt in &plan.protected {
            println!("  • {}", terminal_text(&wt.path));
            println!(
                "    Branch: {}",
                terminal_text(wt.branch.as_deref().unwrap_or("(unknown)"))
            );
        }
        println!();
    }
    let checked = |unchecked: bool| -> Result<()> {
        anyhow::ensure!(!unchecked, "No worktree was checked or removed");
        Ok(())
    };
    if plan.worktrees_unchecked {
        eprintln!("✗ Worktrees not checked: the Daemon could not verify the Session inventory");
    }
    if plan.sessions.is_empty() && plan.worktrees.is_empty() {
        checked(plan.worktrees_unchecked)?;
        println!("✓ No orphaned worktrees or sessions found");
        return Ok(());
    }

    if !plan.sessions.is_empty() {
        println!("Sessions whose checkout is gone. AoE keeps the Session record if it has a conversation, or if an agent, terminal, or sandbox may still exist:\n");
        for row in &plan.sessions {
            println!(
                "  • {} ({})",
                terminal_text(&row.title),
                terminal_text(&row.id)
            );
            println!("    Missing worktree: {}", terminal_text(&row.missing_path));
        }
        println!();
    }
    if !plan.worktrees.is_empty() {
        println!("Orphaned Worktrees (worktree exists but no session):\n");
        for wt in &plan.worktrees {
            println!("  • {}", terminal_text(&wt.path));
            println!(
                "    Branch: {}",
                terminal_text(wt.branch.as_deref().unwrap_or("(unknown)"))
            );
            if wt.changed {
                println!("    Uncommitted changes or unpushed submodule commits: kept");
            }
        }
        println!();
    }
    let removable = plan.worktrees.iter().filter(|wt| !wt.changed).count();
    if !force {
        println!("This is a dry-run. Use --force to actually remove orphaned items.");
        println!("\nWhat would be cleaned up:");
        println!(
            "  - {} Session records to check for removal",
            plan.sessions.len()
        );
        println!("  - {removable} orphaned worktrees");
        return checked(plan.worktrees_unchecked);
    }

    let plan_id = plan
        .plan_id
        .context("Daemon did not return an applicable cleanup plan")?;
    println!("\nProceed with cleanup? This will:");
    println!(
        "  - Check {} Session records for removal",
        plan.sessions.len()
    );
    println!("  - Delete {removable} worktree directories");
    print!("(y/N): ");
    io::stdout().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        println!("Cleanup cancelled");
        return checked(plan.worktrees_unchecked);
    }

    let outcome = daemon
        .apply_worktree_cleanup(&ApplyMaintenancePlanBody { plan_id }, &info.epoch)
        .await
        .map_err(cleanup_apply_error)?;
    let mut kept = outcome.kept_sessions;
    kept.extend(
        outcome
            .busy_sessions
            .into_iter()
            .map(|id| crate::daemon::KeptOrphanSession {
                id,
                reason: crate::daemon::OrphanSessionKeepReason::Busy,
            }),
    );
    print_kept_sessions(kept, &plan.sessions, profile);
    if !plan.sessions.is_empty() {
        println!("✓ Removed {} orphaned sessions", outcome.removed_sessions);
    }
    for result in outcome.worktrees {
        let path = terminal_text(&result.path);
        match result.status {
            CleanupCheckoutStatus::Removed => println!("✓ Removed worktree: {path}"),
            CleanupCheckoutStatus::InUse => eprintln!("✗ Skipped {path}: a session now uses it"),
            CleanupCheckoutStatus::PurgeUnavailable => {
                eprintln!("✗ Skipped {path}: its purge was resumed or kept")
            }
            CleanupCheckoutStatus::PurgeInProgress => {
                eprintln!("✗ Skipped {path}: its purge is in progress")
            }
            CleanupCheckoutStatus::Replaced => {
                eprintln!("✗ Skipped {path}: the checkout changed since preview")
            }
            CleanupCheckoutStatus::Failed => {
                eprintln!("✗ Failed to remove {path}: check the Daemon logs")
            }
            CleanupCheckoutStatus::Changed { repo } => {
                eprintln!(
                    "✗ Kept {path}: it had uncommitted changes or unpushed submodule commits, \
                     or could not be read."
                );
                // Do not suggest a command if either path changes when made printable.
                if path == result.path && terminal_text(&repo) == repo {
                    eprintln!("To remove it anyway, on the Daemon host:\n    git -C {} worktree remove --force --force {}",
                        shell_words::quote(&repo), shell_words::quote(&path));
                }
            }
        }
    }

    checked(outcome.worktrees_unchecked)?;
    let removed = outcome.removed_sessions + outcome.removed_worktrees;
    println!("\n✓ Cleanup complete: {removed} items removed");
    Ok(())
}
