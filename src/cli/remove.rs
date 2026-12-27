//! `agent-of-empires remove` command implementation

use anyhow::Result;
use clap::Args;

use crate::acp::client::HttpClient;
use crate::cli::daemon_start::require_daemon;
use crate::daemon::{
    DeleteSessionBody, PurgeOutcome, RuntimeHealth, SessionResponse, TrashRelocationOutcome,
    TrashSessionBody, RUNTIME_PROTOCOL_VERSION,
};
use crate::session::deletion::CleanupIntent;

#[derive(Args)]
pub struct RemoveArgs {
    /// Session ID or title to remove
    identifier: String,

    /// With --purge, delete the worktree directory (default: keep it).
    ///
    /// Without --purge, trashing moves a managed worktree into a sibling
    /// `.aoe-trash` folder, unless another session uses it.
    #[arg(long = "delete-worktree")]
    delete_worktree: bool,

    /// Delete git branch after worktree removal (default: per config)
    #[arg(long = "delete-branch")]
    delete_branch: bool,

    /// Force worktree removal even with untracked/modified files
    #[arg(long)]
    force: bool,

    /// Keep container instead of deleting it (default: delete per config)
    #[arg(long = "keep-container")]
    keep_container: bool,

    /// For scratch sessions, keep the scratch directory on disk instead of
    /// removing it. The session record is still deleted; the kept path is
    /// logged so you can find the files later. No effect on non-scratch
    /// sessions.
    #[arg(long = "keep-scratch")]
    keep_scratch: bool,

    /// Permanently delete instead of moving to trash.
    ///
    /// By default `rm` moves the session to the trash (when
    /// `session.delete_to_trash` is enabled, the default) so it can be
    /// restored; `--purge` forces the irreversible
    /// teardown (worktree/branch/container cleanup per the other flags) and
    /// removes the session's structured-view transcript. Removing the sandbox
    /// container also attempts to remove its private agent stores, including
    /// its config home; keeping the container keeps those stores. Host agent
    /// conversation history outside these stores is not removed.
    #[arg(long)]
    purge: bool,

    /// Stop and remove the session's sandbox container when it keeps the worktree from moving to
    /// the trash folder. The files the session wrote outside its mounted folders are lost, also
    /// if you restore the session. Works on a session that is already in the trash. With this
    /// flag AoE does not try to keep the container, so add it only after a refusal.
    #[arg(long, conflicts_with = "purge")]
    remove_container: bool,
}

#[tracing::instrument(target = "cli.session", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, args: RemoveArgs) -> Result<()> {
    let client = HttpClient::new(require_daemon().await?)?;
    let profile = super::send::resolve_profile(&client, profile).await?;
    let mut sessions = client.list_sessions(None).await?.sessions;
    sessions.retain(|s| s.profile == profile);
    let session = super::resolve_session(&args.identifier, &sessions)?;

    let daemon = client.daemon_client().await?;
    let info = daemon.runtime_info().await?;
    anyhow::ensure!(
        info.protocol_version == RUNTIME_PROTOCOL_VERSION && info.health == RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );

    let title = &session.title;
    let id = &session.id;
    let retrying_trash = session.trashed_at.is_some()
        && session
            .lifecycle_reservation
            .as_ref()
            .is_some_and(|reservation| {
                reservation.op == crate::session::LifecycleOperation::Trash
                    && reservation.generation == session.lifecycle_generation
            });
    let moving_trashed = args.remove_container && session.trashed_at.is_some();
    if !args.purge && (session.cleanup_defaults.delete_to_trash || retrying_trash || moving_trashed)
    {
        let receipt = daemon
            .trash_session(
                id,
                &TrashSessionBody {
                    expected_generation: (retrying_trash || moving_trashed)
                        .then_some(session.lifecycle_generation),
                    remove_container: args.remove_container,
                    ..Default::default()
                },
                &info.epoch,
            )
            .await?;
        trash_result(receipt.outcome.relocation, title, id)?;
        println!("  Moved session to trash: {title} (from profile '{profile}')");
        println!(
            "  Restore with `aoe session restore {id}`, or delete permanently with `aoe rm --purge {id}`."
        );
        return Ok(());
    }

    let body = purge_body(session, &args)?;
    let outcome = daemon.purge_session(id, &body, &info.epoch).await?.outcome;
    match outcome {
        PurgeOutcome::Kept {
            messages,
            teardown_started: false,
        } => anyhow::bail!("{}: {title}; nothing changed", messages.join("; ")),
        PurgeOutcome::Kept { messages, .. } => {
            for msg in &messages {
                println!("  {msg}");
            }
            eprintln!(
                "Warning: session {title} was restored while its purge was running; kept the \
                 restored record, but its worktree, branch, container, or transcript may \
                 already have been removed by the purge. Inspect and repair it."
            );
            return Ok(());
        }
        PurgeOutcome::Deleted {
            messages,
            cleanup_errors,
        } => {
            for msg in &messages {
                println!("  {}", super::terminal_text(msg));
            }
            for err in &cleanup_errors {
                eprintln!("Warning: {}", super::terminal_text(err));
            }
        }
    }
    if session.is_sandboxed && args.keep_container {
        println!("Container preserved (--keep-container)");
    }
    println!("  Removed session: {title} (from profile '{profile}')");
    Ok(())
}

/// Teardown failure is an error; worktree relocation problems only warn.
fn trash_result(relocation: TrashRelocationOutcome, title: &str, id: &str) -> Result<()> {
    match relocation {
        TrashRelocationOutcome::TeardownFailed { reason } => {
            anyhow::bail!("{title} is in the trash. {reason}")
        }
        TrashRelocationOutcome::Relocated {
            warning: Some(warning),
        } => eprintln!("  Warning: {warning}"),
        TrashRelocationOutcome::Failed {
            reason,
            container_removal_required: true,
        } => eprintln!(
            "  Note: left the worktree in place. {reason} If you agree, run `aoe rm --remove-container {id}`."
        ),
        TrashRelocationOutcome::Failed { reason, .. } => {
            eprintln!("  Note: {title} is in the trash. {reason}")
        }
        TrashRelocationOutcome::Relocated { warning: None } | TrashRelocationOutcome::Skipped => {}
    }
    Ok(())
}

/// A trashed row carries its own consent so a concurrent restore is refused.
fn purge_body(session: &SessionResponse, args: &RemoveArgs) -> Result<DeleteSessionBody> {
    let mut body = DeleteSessionBody {
        cleanup_intent: Some(CleanupIntent {
            delete_worktree: args.delete_worktree,
            delete_branch: args.delete_branch,
            keep_container: args.keep_container,
        }),
        force_delete: args.force,
        keep_scratch: args.keep_scratch,
        ..Default::default()
    };
    if let (Some(trashed_at), Some(lifecycle_id)) =
        (&session.trashed_at, &session.trash_lifecycle_id)
    {
        body.expected_trash = true;
        body.expected_trashed_at = Some(crate::time::Timestamp::parse_rfc3339(trashed_at)?);
        body.expected_trash_lifecycle_id = Some(lifecycle_id.clone());
        body.expected_generation = Some(session.lifecycle_generation);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(extra: serde_json::Value) -> SessionResponse {
        let mut base = serde_json::json!({
            "id": "abc", "title": "t", "project_path": "/p",
            "has_cleanable_worktree": true, "is_sandboxed": true,
            "cleanup_defaults": {
                "delete_worktree": true, "delete_branch": true,
                "delete_sandbox": true, "delete_to_trash": true
            }
        });
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn args(f: impl FnOnce(&mut RemoveArgs)) -> RemoveArgs {
        let mut a = RemoveArgs {
            identifier: "x".into(),
            delete_worktree: false,
            delete_branch: false,
            force: false,
            keep_container: false,
            keep_scratch: false,
            purge: true,
            remove_container: false,
        };
        f(&mut a);
        a
    }

    #[test]
    fn purge_body_sends_cli_intent_not_resolved_policy() {
        let live = row(serde_json::json!({}));
        let b = purge_body(
            &live,
            &args(|a| {
                a.delete_worktree = true;
                a.keep_container = true;
                a.force = true;
            }),
        )
        .unwrap();
        let intent = b.cleanup_intent.unwrap();
        assert!(intent.delete_worktree && intent.keep_container && !intent.delete_branch);
        assert!(b.force_delete);
        assert!(!b.delete_worktree && !b.delete_branch && !b.delete_sandbox);
    }

    #[test]
    fn trash_result_fails_only_on_teardown_failure() {
        let outcomes = [
            (TrashRelocationOutcome::Skipped, false),
            (TrashRelocationOutcome::Relocated { warning: None }, false),
            (
                TrashRelocationOutcome::Relocated {
                    warning: Some("git degraded".into()),
                },
                false,
            ),
            (
                TrashRelocationOutcome::Failed {
                    reason: "busy".into(),
                    container_removal_required: false,
                },
                false,
            ),
            (
                TrashRelocationOutcome::TeardownFailed {
                    reason: "tmux gone".into(),
                },
                true,
            ),
        ];
        for (outcome, fails) in outcomes {
            let result = trash_result(outcome, "t", "id");
            assert_eq!(result.is_err(), fails);
            if let Err(error) = result {
                assert!(error.to_string().contains("tmux gone"));
            }
        }
    }

    #[test]
    fn purge_body_of_trashed_row_carries_consent() {
        let trashed = row(serde_json::json!({
            "trashed_at": "2026-01-02T03:04:05Z",
            "trash_lifecycle_id": "life-1",
            "lifecycle_generation": 7
        }));
        let b = purge_body(&trashed, &args(|_| {})).unwrap();
        assert!(b.expected_trash);
        assert_eq!(b.expected_generation, Some(7));
        assert_eq!(b.expected_trash_lifecycle_id.as_deref(), Some("life-1"));
        assert!(b.expected_trashed_at.is_some());
    }
}
