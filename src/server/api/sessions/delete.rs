//! Session and workspace deletion, plus worktree/trash reconciliation.

use super::*;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct PurgeCleanupFailed(String);

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum PurgeCheckpoint {
    CaptureRetirement,
    CleanupComplete,
}

#[cfg(test)]
type PurgeObserver<'a> = Option<&'a (dyn Fn(PurgeCheckpoint) + Sync)>;

/// Callers retain namespace, submission and instance exclusion through cleanup.
pub(crate) async fn purge_session_artifacts(
    state: &Arc<AppState>,
    id: &str,
    instance: Instance,
    body: &DeleteSessionBody,
    recent_entry: Option<crate::session::RecentProjectEntry>,
    additional_protection: Option<crate::session::path_identity::CleanupProtection>,
    selection: Option<crate::session::deletion::PurgeSelection>,
) -> anyhow::Result<PurgeOutcome> {
    let outcome = purge_session_artifacts_inner(
        state,
        id,
        instance,
        body,
        recent_entry,
        additional_protection,
        selection,
        #[cfg(test)]
        None,
    )
    .await?;
    if let PurgeOutcome::Deleted { cleanup_errors, .. } = &outcome {
        tracing::info!(target: "session.delete", session = %id, cleanup_errors = cleanup_errors.len(), "session purged");
    }
    Ok(outcome)
}

#[cfg_attr(
    test,
    expect(
        clippy::too_many_arguments,
        reason = "the test-only observer pauses specific purge checkpoints"
    )
)]
async fn purge_session_artifacts_inner(
    state: &Arc<AppState>,
    id: &str,
    instance: Instance,
    body: &DeleteSessionBody,
    recent_entry: Option<crate::session::RecentProjectEntry>,
    additional_protection: Option<crate::session::path_identity::CleanupProtection>,
    selection: Option<crate::session::deletion::PurgeSelection>,
    #[cfg(test)] observe: PurgeObserver<'_>,
) -> anyhow::Result<PurgeOutcome> {
    use crate::session::deletion::{DeletionDisposition, PurgeTransaction};
    if state.cityhall_mode && !instance.is_structured() {
        anyhow::bail!(super::lifecycle::LifecycleTargetError::CityHall);
    }
    if body.expected_trash && !instance.is_trashed() {
        return Ok(PurgeOutcome::Kept {
            messages: vec!["Session was restored before trash purge".into()],
            teardown_started: false,
        });
    }
    let profile = instance.source_profile.clone();
    anyhow::ensure!(!profile.is_empty(), "Session has no source profile");
    let consent = body
        .expected_trashed_at
        .zip(body.expected_generation)
        .zip(body.expected_trash_lifecycle_id.as_ref())
        .map(|((trashed_at, lifecycle_generation), trash_lifecycle_id)| {
            crate::session::deletion::TrashPurgeConsent {
                trashed_at,
                trash_lifecycle_id: trash_lifecycle_id.clone(),
                lifecycle_generation,
                force_failed: body.force_failed,
            }
        });
    anyhow::ensure!(
        !body.expected_trash || consent.is_some(),
        crate::session::LifecycleReservationError::Superseded
    );
    let abandon_attach = instance.pending_attach_move.is_some()
        && !body.use_cleanup_defaults
        && body.cleanup_intent.as_ref().is_some_and(|intent| {
            intent.keep_container && !intent.delete_worktree && !intent.delete_branch
        });
    if body.drop_failed || abandon_attach {
        let _retirement_admission = (abandon_attach && instance.is_structured())
            .then(|| state.acp_supervisor.fence_spawn_admission(id));
        let retirement = super::lifecycle::await_retirement_capture(
            id,
            super::lifecycle::retirement_capture_deadline(),
            || Ok(state.acp_supervisor.capture_retirement(id)?),
        )
        .await?;
        let worker_state = state.clone();
        let status_id = id.to_owned();
        let worker_profile = profile.clone();
        let instance = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let store = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                &worker_profile,
                None,
            )?;
            if abandon_attach {
                crate::session::attach_project::abandon_pending_move(&store, &instance)
            } else {
                let consent =
                    consent.ok_or(crate::session::LifecycleReservationError::Superseded)?;
                crate::session::deletion::drop_failed_purge(&store, &status_id, &consent)?
                    .ok_or_else(|| crate::session::LifecycleReservationError::Superseded.into())
            }
        })
        .await??;
        let mut cleanup_errors = Vec::new();
        if instance.is_structured() {
            if let Err(error) = finish_structured_purge(state, id, &retirement).await {
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "dropped purge structured cleanup failed");
                cleanup_errors.push("Structured worker cleanup remains unproven".into());
            }
        }
        let messages = if abandon_attach {
            let (original, moved) = instance
                .pending_attach_move
                .as_deref()
                .expect("abandoned row carried the selected attachment intent")
                .paths();
            vec![
                "Session removed; pending attachment abandoned without cleaning either checkout"
                    .into(),
                format!("Recorded original checkout path: {}", original.display()),
                format!("Recorded moved checkout path: {}", moved.display()),
            ]
        } else {
            vec![
                "Session record dropped after a forced purge failed; worktree files retained"
                    .into(),
            ]
        };
        let cleanup_state = state.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            cleanup_abandoned_native(cleanup_state, instance, abandon_attach)
        })
        .await?
        {
            cleanup_errors.push(format!(
                "Abandoned runtime cleanup remains unproven: {error}"
            ));
        }
        release_removed_session_locks(state, id, &profile).await?;
        return Ok(PurgeOutcome::Deleted {
            messages,
            cleanup_errors,
        });
    }
    // A later admission must not replace the construction frozen for this purge.
    let (_retirement_admission, retirement) = if instance.is_structured() {
        let admission = state.acp_supervisor.fence_spawn_admission(id);
        #[cfg(test)]
        if let Some(observe) = observe {
            observe(PurgeCheckpoint::CaptureRetirement);
        }
        let retirement = super::lifecycle::await_retirement_capture(
            id,
            super::lifecycle::retirement_capture_deadline(),
            || Ok(state.acp_supervisor.capture_retirement(id)?),
        )
        .await?;
        (Some(admission), Some(retirement))
    } else {
        (None, None)
    };
    let request = crate::session::deletion::DeletionRequest {
        session_id: id.to_owned(),
        instance,
        delete_worktree: body.delete_worktree,
        delete_branch: body.delete_branch,
        delete_sandbox: body.delete_sandbox,
        force_delete: body.force_delete,
        detach_hooks: true,
        keep_scratch: body.keep_scratch,
    };
    let worker_state = state.clone();
    let status_id = id.to_owned();
    let worker_profile = profile.clone();
    let reservation = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let store = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &worker_profile,
            Some(status_id),
        )?;
        match consent {
            Some(consent) => {
                PurgeTransaction::reserve_selected_trash(store, request, selection, consent)
            }
            None => PurgeTransaction::reserve(store, request, selection),
        }
    })
    .await??;
    let transaction = match reservation {
        Ok(transaction) => transaction,
        Err(result) => {
            return match result.disposition {
                DeletionDisposition::AlreadyGone => {
                    release_removed_session_locks(state, id, &profile).await?;
                    Ok(PurgeOutcome::Deleted {
                        messages: result.errors,
                        cleanup_errors: Vec::new(),
                    })
                }
                DeletionDisposition::KeptRestored => Ok(PurgeOutcome::Kept {
                    messages: result.errors,
                    teardown_started: false,
                }),
                DeletionDisposition::Busy | DeletionDisposition::Superseded => {
                    Err(result.conflict().expect("conflict disposition").into())
                }
                DeletionDisposition::Failed | DeletionDisposition::Removed => {
                    Err(anyhow::anyhow!(result.errors.join("; ")))
                }
            }
        }
    };
    let transaction = if body.use_cleanup_defaults {
        tokio::task::spawn_blocking(move || transaction.resolve_cleanup_defaults()).await??
    } else if let Some(intent) = body.cleanup_intent.clone() {
        tokio::task::spawn_blocking(move || transaction.resolve_cleanup_intent(&intent)).await??
    } else {
        transaction
    };
    let transaction = match additional_protection {
        Some(protection) => transaction.with_additional_protection(protection),
        None => transaction,
    };
    let transaction =
        tokio::task::spawn_blocking(move || transaction.refuse_unpushed_submodules()?.run_hooks())
            .await??;
    let retained_worktree = transaction
        .retained_worktree_path()
        .map(|path| format!("Worktree preserved at: {path}"));
    let transcript_purged = transaction.instance().is_structured();
    let result = if transcript_purged {
        let mut retirement =
            retirement.expect("structured purge captured worker ownership before reservation");
        let committed_retirement = retirement.clone();
        match tokio::task::spawn_blocking(move || {
            transaction.begin_irreversible(Some(&committed_retirement))
        })
        .await?
        {
            Err(result) => *result,
            Ok(committed) => {
                // Commit removal before destroying a transcript that cannot be restored.
                let shutdown = match committed.ensure_retirement_target(&mut retirement) {
                    Ok(()) => finish_structured_purge(state, id, &retirement).await,
                    Err(error) => Err(error),
                };
                let retired = match shutdown {
                    Ok(()) => committed
                        .complete_retirement(retirement.clone())
                        .await
                        .and_then(|committed| {
                            state.acp_supervisor.acknowledge_retirement(&retirement)?;
                            Ok(committed)
                        }),
                    Err(error) => {
                        drop(committed);
                        Err(error)
                    }
                };
                // Both paths removed the row; neither may retain its prompt lock.
                release_removed_session_locks(state, id, &profile).await?;
                let committed = match retired {
                    Ok(committed) => committed,
                    Err(error) => {
                        // A failed worker, checkpoint or ACK drops only the handle.
                        // The durable owner retains resource cleanup debt for recovery.
                        return Ok(PurgeOutcome::Deleted {
                            messages: retained_worktree.into_iter().collect(),
                            cleanup_errors: vec![format!("Session removed, but resources retained because structured shutdown is unproven: {error}")],
                        });
                    }
                };
                finish_committed_purge(state.clone(), committed).await?
            }
        }
    } else {
        let mut result = tokio::task::spawn_blocking(move || transaction.complete()).await?;
        // A pane Session records no worker events, but its plugin may have provided turns;
        // they belong to the Session that was removed, so ask the store rather than the
        // disposition, which reports `Failed` for a directory sync that failed after the
        // row was already replaced.
        if pane_session_row_removed(state, id, &profile, result.disposition).await {
            // A dropped row must not report a clean purge while its turns remain stored.
            if let Err(error) = state.acp_event_store.delete_session_checked(id) {
                result.success = false;
                result.errors.push(format!(
                    "Session removed, but its stored transcript was not dropped: {error}"
                ));
            }
        }
        result
    };
    let mut messages = result.messages;
    match result.disposition {
        DeletionDisposition::KeptRestored => {
            messages.extend(result.errors);
            return Ok(PurgeOutcome::Kept {
                messages,
                teardown_started: result.teardown_started,
            });
        }
        DeletionDisposition::Busy | DeletionDisposition::Superseded => {
            anyhow::bail!(crate::session::LifecycleReservationError::Superseded)
        }
        DeletionDisposition::Failed => {
            if let Some(refusal) = result.submodule_refusal {
                return Err(refusal.into());
            }
            if result
                .retained_instance
                .as_ref()
                .is_some_and(|row| row.failed_purge_forced().is_some())
            {
                anyhow::bail!(PurgeCleanupFailed(result.errors.join("; ")));
            }
            anyhow::bail!(result.errors.join("; "));
        }
        DeletionDisposition::Removed => messages.extend(retained_worktree),
        DeletionDisposition::AlreadyGone => {}
    }
    let cleanup_errors = if result.disposition == DeletionDisposition::AlreadyGone {
        messages.extend(result.errors);
        Vec::new()
    } else if !result.success {
        result.errors
    } else {
        Vec::new()
    };
    release_removed_session_locks(state, id, &profile).await?;
    if let Some(entry) = recent_entry {
        if let Err(error) = crate::session::record_recent_project(entry) {
            tracing::warn!(target: "http.api.sessions", %error, "recording recent project after delete failed");
        }
    }
    #[cfg(test)]
    if let Some(observe) = observe {
        observe(PurgeCheckpoint::CleanupComplete);
    }
    Ok(PurgeOutcome::Deleted {
        messages,
        cleanup_errors,
    })
}

/// Prune only unused mutex authority, under healthy native absence exclusion.
pub(super) async fn release_removed_session_locks(
    state: &Arc<AppState>,
    id: &str,
    profile: &str,
) -> anyhow::Result<bool> {
    let (state, id, profile) = (state.clone(), id.to_owned(), profile.to_owned());
    tokio::task::spawn_blocking(move || {
        release_removed_session_locks_blocking(state, &id, &profile)
    })
    .await?
}

pub(crate) fn release_removed_session_locks_blocking(
    state: Arc<AppState>,
    id: &str,
    profile: &str,
) -> anyhow::Result<bool> {
    use crate::session::SessionStore;
    let store =
        crate::server::session_store::NativeSessionStore::open(state.clone(), profile, None)?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _lifecycle = store.storage().acquire_instance_lifecycle_lock(id)?;
    store.check_available()?;
    if store.load()?.iter().any(|row| row.id == id) {
        return Ok(false);
    }
    prune_unused_session_locks(&state, id);
    Ok(true)
}

fn prune_unused_session_locks(state: &AppState, id: &str) {
    let mut locks = state.instance_locks.blocking_write();
    if locks
        .get(id)
        .is_some_and(|lock| Arc::strong_count(lock) == 1)
    {
        locks.remove(id);
    }
    drop(locks);
    state.session_service.forget_prompt_lock_blocking(id);
}

pub(super) async fn finish_structured_purge(
    state: &AppState,
    id: &str,
    retirement: &crate::acp::supervisor::RetirementTarget,
) -> anyhow::Result<()> {
    state
        .acp_supervisor
        .shutdown_captured_and_delete_and_wait(id, retirement, std::time::Duration::from_secs(5))
        .await?;
    Ok(())
}

/// Native bookkeeping is irreversible cleanup and shares the committed authority fence.
pub(super) async fn finish_committed_purge<S: crate::session::SessionStore + 'static>(
    state: Arc<AppState>,
    committed: crate::session::deletion::CommittedPurge<S>,
) -> anyhow::Result<crate::session::deletion::DeletionResult> {
    let structured = committed.is_structured();
    Ok(tokio::task::spawn_blocking(move || {
        committed.finish(|id, original_store| {
            use crate::session::SessionStore;
            let store = crate::server::session_store::NativeSessionStore::open(
                state.clone(),
                original_store.storage().profile(),
                None,
            )?;
            store.check_available()?;
            if structured {
                forget_structured_topic(&state, id, false)?;
            }
            // A pane Session holds no supervisor state, but a plugin may have recorded its
            // turns, so its rows go too. A failure keeps the journal owner, which retries.
            state.acp_event_store.delete_session_checked(id)?;
            crate::acp::mcp_stamp::McpStamp::forget(id)?;
            prune_unused_session_locks(&state, id);
            Ok(())
        })
    })
    .await?)
}

/// Forget a Structured view session's runtime and delete its events, for a permanent purge or a
/// handoff to Terminal. A failed Retry's rollback that resumes afterwards no longer owns the row,
/// and anything it already allocated is refused by the writer, so neither can recreate the deleted
/// topic. `checked` reports a failed delete.
pub(crate) fn forget_structured_topic(
    state: &AppState,
    id: &str,
    checked: bool,
) -> anyhow::Result<()> {
    state
        .retry_starting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
    state.session_service.forget_failed_handoffs(id);
    state.acp_supervisor.purge_session(id, checked)
}

/// Whether a pane Session's row is gone, which is what makes its provided turns orphaned.
/// Keeping an orphan is recoverable; dropping a surviving Session's turns is not, so a row
/// that cannot be read keeps them.
pub(super) async fn pane_session_row_removed(
    state: &Arc<AppState>,
    id: &str,
    profile: &str,
    disposition: crate::session::deletion::DeletionDisposition,
) -> bool {
    use crate::session::deletion::DeletionDisposition;
    match disposition {
        DeletionDisposition::Removed => true,
        DeletionDisposition::Failed => {
            let (worker_state, worker_id, worker_profile) =
                (state.clone(), id.to_owned(), profile.to_owned());
            let checked = tokio::task::spawn_blocking(move || {
                session_row_present(&worker_state, &worker_id, &worker_profile)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|present| present.map_err(|error| error.to_string()));
            match checked {
                Ok(present) => !present,
                Err(error) => {
                    tracing::warn!(
                        target: "http.api.sessions",
                        %error,
                        session = %id,
                        "could not confirm whether a failed pane purge removed its row"
                    );
                    false
                }
            }
        }
        _ => false,
    }
}

fn session_row_present(state: &Arc<AppState>, id: &str, profile: &str) -> anyhow::Result<bool> {
    // Read the rows without the canonical health gate: a failed directory sync marks the
    // profile `Degraded` only after it replaced the row, and that is the state this question
    // exists to resolve.
    let storage = crate::session::Storage::open(profile, state.file_watch.clone())?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _lifecycle = storage.acquire_instance_lifecycle_lock(id)?;
    Ok(storage.load()?.iter().any(|row| row.id == id))
}

fn cleanup_abandoned_native(
    state: Arc<AppState>,
    instance: Instance,
    keep_container: bool,
) -> anyhow::Result<()> {
    use crate::session::SessionStore;
    let store = crate::server::session_store::NativeSessionStore::open(
        state.clone(),
        &instance.source_profile,
        None,
    )?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _lifecycle = store
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    store.check_available()?;
    anyhow::ensure!(
        !store.load()?.iter().any(|row| row.id == instance.id),
        "session identity was reused before abandoned runtime cleanup"
    );
    if instance.is_structured() {
        forget_structured_topic(&state, &instance.id, false)?;
    }
    let id = instance.id.clone();
    prune_unused_session_locks(&state, &id);
    crate::session::deletion::cleanup_abandoned_session(instance, keep_container);
    // Report a transcript that stayed stored, but only after the rest of the cleanup ran:
    // nothing retries this path once its caller has dropped the row.
    state.acp_event_store.delete_session_checked(&id)?;
    Ok(())
}

/// Retry every committed purge whose row was removed before cleanup could be
/// proven. The durable plan is removed only by `CommittedPurge::finish` after all
/// resource stages succeed. A pass attempts each journal owner at most once,
/// so a permanently failing owner cannot spin the loop; the periodic caller
/// retries it, and the failing owner stays in the journal.
pub(crate) async fn recover_pending_purges(state: &Arc<AppState>) {
    if state.read_only {
        return;
    }
    let _namespace = state.profile_namespace.read().await;
    let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let selection = match tokio::task::spawn_blocking(move || {
            let mut attempted = attempted;
            let committed = crate::session::deletion::recover_committed_purge(&mut attempted);
            (committed, attempted)
        })
        .await
        {
            Ok(selection) => selection,
            Err(error) => {
                tracing::warn!(target: "session.purge_recovery", %error, "pending purge recovery worker failed");
                break;
            }
        };
        let (selection, returned_attempts) = selection;
        attempted = returned_attempts;
        // Recovery selects only owners whose worktree inspection passed under its preparation
        // fence. A refusal must precede structured shutdown, which can delete the transcript.
        let mut committed = match selection {
            Ok(Some(committed)) => committed,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(target: "session.purge_recovery", %error, "pending purge recovery retained");
                break;
            }
        };
        let token = committed.owner_token().to_owned();
        let id = committed.session_id().to_owned();
        let structured = committed.is_structured();
        let retirement = if structured {
            match committed.capture_retirement_target(|id| {
                state
                    .acp_supervisor
                    .capture_retirement(id)
                    .map_err(anyhow::Error::from)
            }) {
                Ok(retirement) => Some(retirement),
                Err(error) => {
                    attempted.insert(token);
                    tracing::warn!(target: "session.purge_recovery", session_id = %id, %error, "recovered retirement capture refused; purge retained");
                    continue;
                }
            }
        } else {
            None
        };
        committed.release_retirement_exclusion();
        if let Some(retirement) = retirement {
            if let Err(error) = finish_structured_purge(state, &id, &retirement).await {
                attempted.insert(token);
                tracing::warn!(target: "session.purge_recovery", session_id = %id, %error, "structured shutdown unproven; purge retained");
                continue;
            }
            committed = match committed.complete_retirement(retirement.clone()).await {
                Ok(committed) => committed,
                Err(error) => {
                    attempted.insert(token);
                    tracing::warn!(target: "session.purge_recovery", session_id = %id, %error, "producer settlement capture failed; purge retained");
                    continue;
                }
            };
            if let Err(error) = state.acp_supervisor.acknowledge_retirement(&retirement) {
                attempted.insert(token);
                tracing::warn!(target: "session.purge_recovery", session_id = %id, %error, "producer acknowledgement refused; purge retained");
                continue;
            }
        }
        let result = match finish_committed_purge(state.clone(), committed).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(target: "session.purge_recovery", session_id = %id, %error, "purge cleanup worker failed");
                break;
            }
        };
        if !result.success {
            attempted.insert(token);
            tracing::warn!(target: "session.purge_recovery", session_id = %id, errors = ?result.errors, "purge cleanup incomplete; owner retained");
            continue;
        }
        tracing::info!(target: "session.delete", session = %id, source = "recovery", "session purged");
    }
    drop(_namespace);
    if let Err(error) = state.runtime.publish(state).await {
        tracing::warn!(target: "session.purge_recovery", %error, "publishing purge recovery state failed");
    }
}

/// Repair moved worktree references through complete native profile publication.
pub(crate) async fn reconcile_worktree_paths(
    state: &Arc<AppState>,
) -> std::collections::HashSet<String> {
    let mut failed = std::collections::HashSet::new();
    use crate::session::SessionStore;

    if state.read_only {
        return failed;
    }
    let _namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return failed;
    }
    let candidates: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| {
            row.worktree_info
                .as_ref()
                .is_some_and(|info| info.managed_by_aoe)
        })
        .map(|row| row.id.clone())
        .collect();
    for id in candidates {
        let lock = state.instance_lock(&id).await;
        let _guard = lock.lock().await;
        let profile = {
            let rows = state.instances.read().await;
            let Some(row) = rows.iter().find(|row| row.id == id) else {
                continue;
            };
            row.source_profile.clone()
        };
        let worker_state = state.clone();
        let worker_id = id.clone();
        let cityhall = state.cityhall_mode;
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _identity = crate::session::acquire_session_identity_lock()?;
            anyhow::ensure!(!profile.is_empty(), "session has no source profile");
            let store = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                &profile,
                None,
            )?;
            let Some(mut row) = store.load()?.into_iter().find(|row| row.id == worker_id) else {
                return Ok(());
            };
            if cityhall && !row.is_structured() {
                anyhow::bail!(super::lifecycle::LifecycleTargetError::CityHall);
            }
            crate::session::worktree_reconcile::reconcile_and_persist_locked(
                &store,
                &mut row,
                &mut Default::default(),
            )?;
            Ok(())
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                failed.insert(id.clone());
                tracing::warn!(target: "http.api.sessions", session = %id, "worktree path reconcile skipped: {error}")
            }
            Err(error) => {
                failed.insert(id.clone());
                tracing::warn!(target: "http.api.sessions", session = %id, "worktree path reconcile join failed: {error}")
            }
        }
    }
    failed
}

/// Relocate any trashed managed worktree still sitting in the active dir into
/// the holding area, and heal a pointer left stale by a crash between the move
/// and its persist. Backfills rows trashed before relocation existed. Runs
/// once on daemon startup, best-effort and per-session locked; a failure on one
/// session logs and moves on. The git move is blocking, so it runs off the
/// async runtime.
pub(crate) async fn reconcile_trashed_worktrees(
    state: &Arc<AppState>,
) -> std::collections::HashSet<String> {
    use crate::session::SessionStore;
    let mut failed = std::collections::HashSet::new();
    if state.read_only {
        return failed;
    }
    let _namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return failed;
    }
    let candidates: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.is_trashed())
        .map(|row| row.id.clone())
        .collect();
    for id in candidates {
        let lock = state.instance_lock(&id).await;
        let _guard = lock.lock().await;
        let profile = {
            let rows = state.instances.read().await;
            let Some(row) = rows.iter().find(|row| row.id == id && row.is_trashed()) else {
                continue;
            };
            if state.cityhall_mode && !row.is_structured() {
                continue;
            }
            row.source_profile.clone()
        };
        let worker_state = state.clone();
        let worker_id = id.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let store = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                &profile,
                Some(worker_id.clone()),
            )?;
            let Some(mut instance) = store
                .load()?
                .into_iter()
                .find(|row| row.id == worker_id && row.is_trashed())
            else {
                return Ok(());
            };
            crate::session::trash::reconcile_trashed_transition(&store, &mut instance)?;
            Ok(())
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                failed.insert(id.clone());
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "trash reconcile failed; recovery excluded");
            }
            Err(error) => {
                failed.insert(id.clone());
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "trash reconcile join failed; recovery excluded");
            }
        }
    }
    failed
}

/// Auto-purge trashed sessions whose retention window has elapsed
/// (`trashed_at + session.trash_retention_minutes`). Runs on daemon startup and
/// hourly thereafter. Routed through [`purge_session_artifacts`] so the
/// permanent-delete path matches `DELETE` exactly. Each candidate is
/// per-instance locked and its trashed+expired state re-validated under the
/// lock, so a concurrent restore wins the race and is never purged. See
/// #2489.
pub(crate) async fn purge_expired_trash(state: &Arc<AppState>) {
    if state.read_only {
        return;
    }
    let _namespace = state
        .runtime
        .purge_namespace_lease(&state.profile_namespace)
        .await;
    let now = crate::time::Timestamp::now();
    let candidates: Vec<String> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.is_trashed())
        .map(|row| row.id.clone())
        .collect();
    for id in candidates {
        let Some(_submission) = state
            .session_service
            .prompt_submission_for_session(&id)
            .await
        else {
            continue;
        };
        let lock = state.instance_lock(&id).await;
        let _guard = lock.lock().await;
        let instance = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id && row.is_trashed())
            .cloned();
        let Some(instance) = instance else {
            continue;
        };
        let profile = instance.source_profile.clone();
        let worker_state = state.clone();
        let config = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            use crate::session::SessionStore;
            crate::server::session_store::NativeSessionStore::open(worker_state, &profile, None)?
                .configuration(Some(&profile))
        })
        .await;
        let config = match config {
            Ok(Ok(config)) => config,
            error => {
                tracing::warn!(target: "http.api.sessions", ?error, "retention configuration unavailable");
                continue;
            }
        };
        if !crate::session::trash::is_expired(
            &instance,
            config.session.trash_retention_minutes,
            now,
        ) {
            continue;
        }
        let recent_entry = crate::session::recent_project_entry_for(&instance);
        let body = DeleteSessionBody {
            delete_worktree: config.worktree.auto_cleanup
                && instance.has_managed_worktree_or_workspace(),
            delete_branch: config.worktree.should_delete_branch_on_cleanup(),
            delete_sandbox: config.sandbox.auto_cleanup,
            force_delete: true,
            keep_scratch: false,
            expected_trash: true,
            expected_trashed_at: instance.trashed_at,
            expected_trash_lifecycle_id: instance.trash_lifecycle_id.clone(),
            expected_generation: Some(instance.lifecycle_generation),
            use_cleanup_defaults: false,
            ..Default::default()
        };
        match purge_session_artifacts(state, &id, instance, &body, recent_entry, None, None).await {
            Ok(outcome) => {
                tracing::info!(target: "http.api.sessions", session = %id, removed = matches!(outcome, PurgeOutcome::Deleted { .. }), "expired trash purge completed")
            }
            Err(error) => {
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "expired trash purge failed")
            }
        }
    }
}

/// Next retention sweep delay, from the global window and every profile's, so
/// a session trashed into any profile is honored within its slack. Merges
/// without [`resolve_config`](crate::session::config::profile_config::resolve_config),
/// which reinstalls and re-warns about status rules on every call.
pub(crate) fn trash_sweep_interval() -> std::time::Duration {
    use crate::session::config::profile_config::{load_profile_config, merge_configs};
    let Ok(global) = crate::session::config::Config::load() else {
        return crate::session::trash::sweep_interval([]);
    };
    let profiles = crate::session::list_profiles().unwrap_or_default();
    let windows = profiles.iter().filter_map(|profile| {
        load_profile_config(profile).ok().map(|pc| {
            merge_configs(global.clone(), &pc)
                .session
                .trash_retention_minutes
        })
    });
    crate::session::trash::sweep_interval(
        std::iter::once(global.session.trash_retention_minutes).chain(windows),
    )
}

/// A row left Creating by a create the Daemon no longer runs, as a restart leaves it, keeps
/// that create's Launch reservation for its whole TTL; this frees it so Delete or Trash runs.
/// Call it inside a store update: a live create holds its registration until its row leaves
/// Creating, and that move needs the store.
pub(super) fn release_orphaned_launch(state: &AppState, row: &mut Instance) {
    if row.status == Status::Creating && !state.session_service.has_active_creation(&row.id) {
        let generation = row.lifecycle_generation;
        row.release_lifecycle_reservation_if_owned(
            crate::session::LifecycleOperation::Launch,
            generation,
        );
    }
}

pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<DeleteSessionBody>>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let has_consent = body.expected_trashed_at.is_some();
    if has_consent != body.expected_generation.is_some()
        || has_consent != body.expected_trash_lifecycle_id.is_some()
        || (body.expected_trash && !has_consent)
        || ((body.force_failed || body.drop_failed) && (!body.expected_trash || !has_consent))
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_trash_consent",
            "Trash consent requires a selected trash timestamp, UUID, and lifecycle generation",
        );
    }
    if (body.use_cleanup_defaults || body.cleanup_intent.is_some())
        && (body.delete_worktree || body.delete_branch || body.delete_sandbox)
        || (body.use_cleanup_defaults && body.cleanup_intent.is_some())
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cleanup_mode",
            "Resolved cleanup policy cannot be combined with explicit cleanup flags",
        );
    }
    let join = tokio::spawn(async move {
        let namespace = state
            .runtime
            .purge_namespace_lease(&state.profile_namespace)
            .await;
        if let Some(response) = cityhall_block_non_structured(&state, &id).await {
            return response;
        }
        let Some(submission) = state
            .session_service
            .prompt_submission_for_session(&id)
            .await
        else {
            return crate::server::api::session_not_found();
        };
        let lock = state.instance_lock(&id).await;
        let guard = lock.lock().await;
        let profile = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.source_profile.clone());
        let Some(profile) = profile else {
            return crate::server::api::session_not_found();
        };
        let worker_state = state.clone();
        let worker_id = id.clone();
        let instance = match tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            use crate::session::SessionStore;
            let store = crate::server::session_store::NativeSessionStore::open(
                worker_state.clone(),
                &profile,
                Some(worker_id.clone()),
            )?;
            let row = store.load()?.into_iter().find(|row| row.id == worker_id);
            if !row
                .as_ref()
                .is_some_and(|row| row.status == Status::Creating)
            {
                return Ok(row);
            }
            let _lifecycle = store
                .storage()
                .acquire_instance_lifecycle_lock(&worker_id)?;
            (&store as &dyn SessionStore).update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == worker_id) {
                    release_orphaned_launch(&worker_state, row);
                }
                Ok(())
            })?;
            Ok(store.load()?.into_iter().find(|row| row.id == worker_id))
        })
        .await
        {
            Ok(Ok(instance)) => instance,
            Ok(Err(error)) => {
                if let Some(response) = super::lifecycle::lifecycle_rejection(&state, &error) {
                    return response;
                }
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        let Some(instance) = instance else {
            return crate::server::api::session_not_found();
        };
        let recent_entry = crate::session::recent_project_entry_for(&instance);
        let result =
            purge_session_artifacts(&state, &id, instance, &body, recent_entry, None, None).await;
        drop(guard);
        drop(submission);
        drop(namespace);
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some(response) = super::lifecycle::lifecycle_rejection(&state, &error) {
                    return response;
                }
                if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let code = if error.is::<crate::session::deletion::UnpushedSubmodules>() {
                    Some(crate::daemon::ApiErrorCode::UnpushedSubmoduleCommits)
                } else if error.is::<PurgeCleanupFailed>() {
                    Some(crate::daemon::ApiErrorCode::PurgeFailed)
                } else {
                    None
                };
                if let Some(code) = code {
                    let snapshot = match state.runtime.publish(&state).await {
                        Ok(snapshot) => snapshot,
                        Err(publish_error) => {
                            tracing::debug!(target: "server.runtime", error = %publish_error, "runtime publish failed");
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                    };
                    return crate::server::runtime::mutation_response(
                        &snapshot.value.cursor,
                        crate::server::api::api_error_with_code_header(code, error.to_string()),
                    );
                }
                tracing::error!(target: "http.api.sessions", session = %id, %error, "purge failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "deletion_failed", "message": error.to_string()})),
                )
                    .into_response();
            }
        };
        if matches!(outcome, PurgeOutcome::Deleted { .. }) {
            crate::server::push::clear_session_pushes(&state, &id);
        }
        let snapshot = match state.runtime.publish(&state).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
    });
    match join.await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "Deletion task failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Deletion task failed",
            )
        }
    }
}

/// Purges every trashed row of one profile. The daemon selects the rows and binds
/// consent to each row's own trash lifecycle, so a client snapshot is never trusted.
pub async fn empty_trash(
    State(state): State<Arc<AppState>>,
    body: Result<Json<crate::daemon::EmptyTrashBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    match tokio::spawn(empty_trash_owned(state, body.profile)).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "empty trash task failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Empty trash task failed",
            )
        }
    }
}

async fn empty_trash_owned(state: Arc<AppState>, profile: String) -> axum::response::Response {
    use crate::daemon::{
        EmptyTrashOutcome, GroupSessionFailure, GroupSessionFailureCode, GroupSessionOutcome,
        RuntimeHealth,
    };
    let _namespace = state
        .runtime
        .purge_namespace_lease(&state.profile_namespace)
        .await;
    if *state.canonical_health.read().await != RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !state
        .canonical_metadata
        .read()
        .await
        .profiles
        .iter()
        .any(|known| known.name == profile)
    {
        return api_error(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            "Profile not found",
        );
    }
    // Consent is captured per row here, so a row restored and retrashed while an
    // earlier row purges is kept instead of purged under its new trash lifecycle.
    let mut selected: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.is_trashed() && row.source_profile == profile)
        .map(|row| {
            (
                row.id.clone(),
                row.trashed_at,
                row.trash_lifecycle_id.clone(),
                row.lifecycle_generation,
            )
        })
        .collect();
    selected.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut outcome = EmptyTrashOutcome {
        sessions: Vec::new(),
        failures: Vec::new(),
    };
    for (id, expected_trashed_at, expected_trash_lifecycle_id, expected_generation) in selected {
        let Some(_submission) = state
            .session_service
            .prompt_submission_for_session(&id)
            .await
        else {
            continue;
        };
        let lock = state.instance_lock(&id).await;
        let _guard = lock.lock().await;
        let instance = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id && row.is_trashed() && row.source_profile == profile)
            .cloned();
        let Some(instance) = instance else {
            continue;
        };
        let body = DeleteSessionBody {
            force_delete: true,
            expected_trash: true,
            expected_trashed_at,
            expected_trash_lifecycle_id,
            expected_generation: Some(expected_generation),
            use_cleanup_defaults: true,
            ..Default::default()
        };
        let recent_entry = crate::session::recent_project_entry_for(&instance);
        match purge_session_artifacts(&state, &id, instance, &body, recent_entry, None, None).await
        {
            Ok(purge) => outcome
                .sessions
                .push(GroupSessionOutcome { id, outcome: purge }),
            Err(error) => {
                if error.is::<crate::session::NativeStoreUnavailable>()
                    || *state.canonical_health.read().await != RuntimeHealth::Healthy
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let (code, message) =
                    match error.downcast_ref::<crate::session::LifecycleReservationError>() {
                        Some(crate::session::LifecycleReservationError::Busy(crate::session::LifecycleOperation::Trash)) => (
                            GroupSessionFailureCode::LifecycleBusy,
                            "Trash is in progress or unfinished; if interrupted, retry Trash before purging",
                        ),
                        Some(crate::session::LifecycleReservationError::Busy(_)) => (
                            GroupSessionFailureCode::LifecycleBusy,
                            "Session lifecycle is busy",
                        ),
                        Some(crate::session::LifecycleReservationError::Superseded) => (
                            GroupSessionFailureCode::Superseded,
                            "Session changed before purge",
                        ),
                        _ => (GroupSessionFailureCode::PurgeFailed, "Session purge failed"),
                    };
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "empty trash purge failed");
                outcome.failures.push(GroupSessionFailure {
                    id,
                    code,
                    message: message.to_owned(),
                });
            }
        }
    }
    tracing::info!(
        target: "session.delete",
        %profile,
        purged = outcome.sessions.len(),
        failed = outcome.failures.len(),
        "trash emptied"
    );
    match state.runtime.publish(&state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

pub async fn abandon_purge(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<crate::daemon::AbandonPurgeBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    use super::lifecycle::{lifecycle_rejection, LifecycleTargetError};
    use crate::session::{LifecycleOperation, SessionStore};

    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let namespace = state
        .runtime
        .abandon_namespace_lease(&state.profile_namespace)
        .await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let profile = {
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        row.source_profile.clone()
    };
    let capture = super::lifecycle::await_retirement_capture(
        &id,
        super::lifecycle::retirement_capture_deadline(),
        || Ok(state.acp_supervisor.capture_retirement(&id)?),
    )
    .await;
    let retirement = match capture {
        Ok(retirement) => retirement,
        Err(error) => {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "purge abandon retirement capture failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let worker_state = state.clone();
    let persist_id = id.clone();
    let committed = tokio::task::spawn_blocking(move || -> anyhow::Result<Instance> {
        anyhow::ensure!(!profile.is_empty(), "Session has no source profile");
        let cityhall = worker_state.cityhall_mode;
        let store =
            crate::server::session_store::NativeSessionStore::open(worker_state, &profile, None)?;
        let mut removed = None;
        // Abandon must not wait on the operation guards whose work it is forgetting.
        store.commit(&mut |rows, _| {
            let index = rows
                .iter()
                .position(|row| row.id == persist_id)
                .ok_or(LifecycleTargetError::Missing)?;
            let row = &rows[index];
            anyhow::ensure!(
                !cityhall || row.is_structured(),
                LifecycleTargetError::CityHall
            );
            if !row.lifecycle_reservation_is_owned(
                LifecycleOperation::Purge,
                body.expected_generation.get(),
            ) {
                let holder = row
                    .lifecycle_reservation
                    .as_ref()
                    .filter(|reservation| {
                        reservation.op != LifecycleOperation::Purge
                            && row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
                    })
                    .map(|reservation| reservation.op);
                return Err(holder
                    .map_or(
                        crate::session::LifecycleReservationError::Superseded,
                        crate::session::LifecycleReservationError::Busy,
                    )
                    .into());
            }
            removed = Some(rows.remove(index));
            Ok(())
        })?;
        removed.ok_or_else(|| LifecycleTargetError::Missing.into())
    })
    .await;
    let instance = match committed {
        Ok(Ok(instance)) => instance,
        Ok(Err(error)) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            tracing::error!(target: "http.api.sessions", session = %id, %error, "purge abandon commit failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(error) => {
            tracing::error!(target: "http.api.sessions", session = %id, %error, "purge abandon task failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    tracing::info!(target: "session.delete", session = %id, "purge abandoned");
    let cleanup_state = state.clone();
    state.runtime.work.spawn("abandoned purge cleanup", async move {
        let _namespace = namespace;
        if instance.is_structured() {
            if let Err(error) = finish_structured_purge(&cleanup_state, &instance.id, &retirement).await {
                tracing::warn!(target: "http.api.sessions", session = %instance.id, %error, "abandoned structured shutdown remains unproven");
            }
        }
        let cleanup = tokio::task::spawn_blocking(move || cleanup_abandoned_native(cleanup_state, instance, false))
            .await.map_err(anyhow::Error::from).and_then(|result| result);
        if let Err(error) = cleanup {
            tracing::error!(target: "http.api.sessions", %error, "abandoned purge cleanup task failed");
        }
    });
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    crate::server::runtime::mutation_response(&snapshot.value.cursor, StatusCode::ACCEPTED)
}

// --- Delete workspace (atomic multi-session) ---

/// Delete selected sessions, keeping shared-worktree cleanup with its owner.
#[derive(Default, Deserialize)]
pub struct DeleteWorkspaceBody {
    #[serde(default)]
    pub session_ids: Vec<String>,
    #[serde(default)]
    pub delete_worktree: bool,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub delete_sandbox: bool,
    #[serde(default)]
    pub force_delete: bool,
    #[serde(default)]
    pub keep_scratch: bool,
    #[serde(default)]
    pub expected_trash: bool,
    #[serde(default)]
    pub trash_consents: std::collections::HashMap<String, TrashPurgeConsent>,
}

#[derive(Clone, Deserialize)]
pub struct TrashPurgeConsent {
    pub expected_trashed_at: crate::time::Timestamp,
    pub expected_trash_lifecycle_id: String,
    pub expected_generation: u64,
}

#[derive(Serialize)]
pub(super) struct WorkspaceDeleteFailure {
    pub(super) id: String,
    pub(super) error: String,
    /// Another lifecycle operation holds the session; reported under `busy`.
    #[serde(skip)]
    pub(super) busy: bool,
}

/// Preserve first-seen order without deleting the same row twice.
pub(super) fn dedupe_session_ids(ids: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    ids.iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect()
}

/// Remove siblings before their worktree owner, retaining consent by session id.
pub(super) fn order_workspace_deletion(
    session_ids: &[String],
    body: &DeleteWorkspaceBody,
) -> Vec<(String, DeleteSessionBody)> {
    let Some((owner, siblings)) = session_ids.split_first() else {
        return Vec::new();
    };
    let deletion = |id: &str, owner: bool| {
        let consent = body.trash_consents.get(id);
        DeleteSessionBody {
            delete_worktree: owner && body.delete_worktree,
            delete_branch: owner && body.delete_branch,
            delete_sandbox: body.delete_sandbox,
            force_delete: body.force_delete,
            keep_scratch: body.keep_scratch,
            expected_trash: body.expected_trash || consent.is_some(),
            expected_trashed_at: consent.map(|consent| consent.expected_trashed_at),
            expected_trash_lifecycle_id: consent
                .map(|consent| consent.expected_trash_lifecycle_id.clone()),
            expected_generation: consent.map(|consent| consent.expected_generation),
            ..Default::default()
        }
    };
    let mut plan: Vec<(String, DeleteSessionBody)> = siblings
        .iter()
        .map(|id| (id.clone(), deletion(id, false)))
        .collect();
    plan.push((owner.clone(), deletion(owner, true)));
    plan
}

/// Owner-worktree dirty preflight for a workspace delete, mirroring the
/// per-session gate in `perform_deletion` so dirty plus non-force stays
/// all-or-nothing. A worktree kept for a session outside `session_ids` is not
/// removed, so its dirtiness does not block. Returns the first dirty message.
pub(super) async fn workspace_dirty_message(
    instance: Instance,
    session_ids: Vec<String>,
) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        let ids: Vec<&str> = session_ids.iter().map(String::as_str).collect();
        let kept = crate::session::deletion::paths_in_use_except(&ids);
        workspace_dirty_message_blocking(&instance, &kept)
    })
    .await
    .unwrap_or_else(|error| Some(format!("dirty check failed: {error}")))
}

fn workspace_dirty_message_blocking(
    instance: &Instance,
    kept: &crate::session::deletion::PathsInUse,
) -> Option<String> {
    if let Some(wt) = &instance.worktree_info {
        let path = std::path::PathBuf::from(&instance.project_path);
        if wt.managed_by_aoe && !kept.covers(&path) {
            let main_repo = std::path::Path::new(&wt.main_repo_path);
            if let Some(msg) = crate::git::cleanup::unsaved_work_message(main_repo, &path) {
                return Some(msg);
            }
        }
    }
    if let Some(ws) = &instance.workspace_info {
        // A Session at the root keeps every repo; one inside a repo keeps only that repo.
        if ws.cleanup_on_delete
            && !kept.contains_exact_path(std::path::Path::new(&ws.workspace_dir))
        {
            for repo in &ws.repos {
                let path = std::path::PathBuf::from(&repo.worktree_path);
                if repo.managed_by_aoe && !kept.covers(&path) {
                    let main_repo = std::path::Path::new(&repo.main_repo_path);
                    if let Some(msg) = crate::git::cleanup::unsaved_work_message(main_repo, &path) {
                        return Some(format!("{}: {}", repo.name, msg));
                    }
                }
            }
        }
    }
    None
}

/// Purge record-only siblings before their shared-worktree owner.
/// Hold submission guards, then instance guards, in stable id order so
/// overlapping batches cannot invert their locks. Reject a dirty owner before
/// touching siblings; stop before the owner if a sibling fails or was restored.
pub(super) async fn purge_workspace_artifacts(
    state: &Arc<AppState>,
    owner_id: String,
    plan: Vec<(String, DeleteSessionBody)>,
    owner_needs_dirty_check: bool,
) -> (
    Vec<String>,
    Vec<String>,
    Vec<WorkspaceDeleteFailure>,
    Vec<String>,
    Option<String>,
) {
    let _namespace = state
        .runtime
        .purge_namespace_lease(&state.profile_namespace)
        .await;
    let mut deleted = Vec::new();
    let mut failed = Vec::new();
    let mut messages = Vec::new();
    let mut kept = Vec::new();

    let mut ids: Vec<&str> = plan
        .iter()
        .map(|(id, _)| id.as_str())
        .chain(std::iter::once(owner_id.as_str()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut submission_guards = Vec::with_capacity(ids.len());
    for &id in &ids {
        if let Some(guard) = state
            .session_service
            .prompt_submission_for_session(id)
            .await
        {
            submission_guards.push(guard);
        }
    }
    let mut instance_guards = Vec::with_capacity(ids.len());
    for id in ids {
        instance_guards.push(state.instance_lock(id).await.lock_owned().await);
    }

    let mut owner_protection = None;
    if owner_needs_dirty_check {
        let (owner, selected) = {
            let instances = state.instances.read().await;
            (
                instances.iter().find(|i| i.id == owner_id).cloned(),
                instances
                    .iter()
                    .filter(|instance| plan.iter().any(|(id, _)| id == &instance.id))
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        if let Some(owner) = owner {
            let profile = owner.source_profile.clone();
            let protection = tokio::task::spawn_blocking(move || {
                crate::session::Storage::new_unwatched(&profile)?
                    .cleanup_protection_excluding(&selected)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(std::convert::identity);
            let protection = match protection {
                Ok(protection) => protection,
                Err(error) => {
                    failed.push(WorkspaceDeleteFailure {
                        id: owner_id,
                        error: format!("Resource ownership unavailable: {error:#}"),
                        busy: false,
                    });
                    return (deleted, kept, failed, messages, None);
                }
            };
            let ids = plan.iter().map(|(id, _)| id.clone()).collect();
            if let Some(msg) = workspace_dirty_message(owner, ids).await {
                failed.push(WorkspaceDeleteFailure {
                    id: owner_id,
                    error: format!("Workspace: {msg}"),
                    busy: false,
                });
                return (deleted, kept, failed, messages, Some(msg));
            }
            owner_protection = Some(protection);
        }
    }

    for (id, body) in plan {
        let instance = {
            let instances = state.instances.read().await;
            instances.iter().find(|i| i.id == id).cloned()
        };
        let Some(instance) = instance else {
            // A concurrent retention auto-purge won the race, so the row we
            // were asked to delete is gone. A no-op, not a failure.
            continue;
        };

        let recent_entry = crate::session::recent_project_entry_for(&instance);
        let protection = (id == owner_id).then(|| owner_protection.take()).flatten();
        match purge_session_artifacts(state, &id, instance, &body, recent_entry, protection, None)
            .await
        {
            Ok(PurgeOutcome::Deleted {
                messages: mut msgs,
                cleanup_errors,
            }) => {
                messages.append(&mut msgs);
                if !cleanup_errors.is_empty() {
                    failed.push(WorkspaceDeleteFailure {
                        id: id.clone(),
                        error: cleanup_errors.join("; "),
                        busy: false,
                    });
                    deleted.push(id);
                    break;
                }
                deleted.push(id);
            }
            Ok(PurgeOutcome::Kept {
                messages: mut msgs, ..
            }) => {
                messages.append(&mut msgs);
                kept.push(id);
                break;
            }
            Err(msg) => {
                failed.push(WorkspaceDeleteFailure {
                    id: id.clone(),
                    error: msg.to_string(),
                    busy: matches!(
                        msg.downcast_ref::<crate::session::LifecycleReservationError>(),
                        Some(crate::session::LifecycleReservationError::Busy(_))
                    ),
                });
                // The owner remains intact when a sibling cannot be safely removed.
                break;
            }
        }
    }

    (deleted, kept, failed, messages, None)
}

/// Delete siblings before their worktree owner under daemon-owned request execution.
pub async fn delete_workspace(
    State(state): State<Arc<AppState>>,
    body: Option<Json<DeleteWorkspaceBody>>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }

    let body = body.map(|Json(b)| b).unwrap_or_default();
    // Validate all selected lifecycles before any reservation or teardown.
    let mut session_ids = dedupe_session_ids(&body.session_ids);
    if session_ids.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "session_ids must not be empty",
        );
    }
    let selected_consents = session_ids
        .iter()
        .filter(|id| body.trash_consents.contains_key(*id))
        .count();
    if selected_consents != body.trash_consents.len()
        || (body.expected_trash && selected_consents != session_ids.len())
        || body
            .trash_consents
            .values()
            .any(|consent| uuid::Uuid::parse_str(&consent.expected_trash_lifecycle_id).is_err())
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_trash_consent",
            "Provide complete original trash consent for each selected session",
        );
    }
    // The owner is whichever session manages the worktree, not the client's first id.
    {
        let instances = state.instances.read().await;
        if let Some(index) = session_ids.iter().position(|id| {
            instances
                .iter()
                .any(|i| &i.id == id && i.has_managed_worktree_or_workspace())
        }) {
            session_ids[..=index].rotate_right(1);
        }
    }
    let owner_id = session_ids[0].clone();

    // Structured mode must reject every foreign sibling before teardown.
    if let Some(resp) = cityhall_block_any_non_structured(&state, &session_ids).await {
        return resp;
    }

    let owner_needs_dirty_check = body.delete_worktree && !body.force_delete;

    // Preflight: refuse a non-force delete of a dirty shared worktree before
    // tearing down any session. A fast early 409;
    // `purge_workspace_artifacts` re-checks authoritatively under the owner lock.
    if owner_needs_dirty_check {
        let owner = {
            let instances = state.instances.read().await;
            instances.iter().find(|i| i.id == owner_id).cloned()
        };
        if let Some(owner) = owner {
            if let Some(msg) = workspace_dirty_message(owner, session_ids.clone()).await {
                return api_error(StatusCode::CONFLICT, "dirty_worktree", msg);
            }
        }
    }
    let plan = order_workspace_deletion(&session_ids, &body);
    let join = tokio::spawn(async move {
        let owner = owner_id.clone();
        let (deleted, kept, failed, messages, dirty) =
            purge_workspace_artifacts(&state, owner_id, plan, owner_needs_dirty_check).await;
        if let Some(msg) = dirty {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": "dirty_worktree", "message": msg })),
            )
                .into_response();
        }
        let (busy, failed): (Vec<_>, Vec<_>) = failed.into_iter().partition(|f| f.busy);
        if deleted.is_empty() && !failed.is_empty() {
            let message = failed
                .iter()
                .map(|failure| failure.error.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "deletion_failed", "message": message, "failed": failed, "busy": busy,
                })),
            )
                .into_response();
        }
        if deleted.is_empty() && kept.is_empty() && !busy.is_empty() {
            return (
                StatusCode::CONFLICT,
                crate::daemon::ApiErrorCode::LifecycleLocked.header(),
                Json(serde_json::json!({
                    "error": "lifecycle_busy",
                    "message": "Sessions are busy with another operation; nothing changed, retry when it finishes",
                    "busy": busy,
                })),
            )
                .into_response();
        }
        tracing::info!(
            target: "session.delete",
            %owner,
            count = deleted.len(),
            kept = kept.len(),
            failed = failed.len(),
            busy = busy.len(),
            "workspace deleted"
        );
        let snapshot = match state.runtime.publish(&state).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        crate::server::runtime::mutation_response(
            &snapshot.value.cursor,
            Json(serde_json::json!({
                "status": if !failed.is_empty() || !busy.is_empty() || (!deleted.is_empty() && !kept.is_empty()) { "partial" } else if !kept.is_empty() { "kept" } else { "deleted" },
                "deleted": deleted, "kept": kept, "failed": failed, "busy": busy, "messages": messages,
            })),
        )
    });
    match join.await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "Workspace deletion task failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Workspace deletion task failed",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::supervisor::SupervisorError;
    use crate::git::test_support::{repo_with_nested_submodules, run_git};
    use std::path::Path as FsPath;

    fn submodule_purge_row(root: &FsPath, main_repo: &FsPath) -> Instance {
        let checkout = root.join("checkout");
        run_git(
            main_repo,
            &["worktree", "add", "-q", checkout.to_str().unwrap(), "feat"],
        );
        run_git(
            &checkout,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "-q",
                "--init",
            ],
        );
        assert_eq!(
            crate::git::cleanup::unpushed_submodule_message(main_repo, &checkout),
            None
        );
        let mut row = Instance::new("submodule purge", checkout.to_str().unwrap());
        row.source_profile = "default".into();
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "feat".into(),
            main_repo_path: main_repo.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        row
    }

    fn seed_purge_transcript(state: &AppState, id: &str) -> anyhow::Result<u64> {
        let turn = [
            crate::acp::state::Event::AgentMessageChunk {
                text: "keep this transcript".into(),
                message_id: Some("turn-1#0".into()),
            },
            crate::acp::state::Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
        ];
        state
            .acp_event_store
            .append_provider_turn(id, "turn-1", 1, &turn)?;
        let seq = state.acp_event_store.highest_seq(id)?;
        assert!(seq > 0);
        Ok(seq)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn post_hook_submodule_refusal_preserves_pane_and_structured_purges() -> anyhow::Result<()>
    {
        use crate::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER};
        use crate::session::{Storage, View};

        for view in [View::Terminal, View::Structured] {
            for incomplete in [false, true] {
                let root = tempfile::tempdir()?;
                let _home =
                    crate::session::test_support::isolate_app_dir_at(&root.path().join("home"));
                let app_dir = crate::session::get_app_dir()?;
                crate::session::purge_owners::initialize(&app_dir)?;
                crate::tmux::tool_retirement::initialize(&app_dir)?;
                let dirs = repo_with_nested_submodules("feat", FsPath::new("sub"));
                let main_repo = dirs[0].path();
                let mut row = submodule_purge_row(root.path(), main_repo);
                row.runtime = view;
                row.trash();
                let checkout = FsPath::new(&row.project_path);
                let sub = checkout.join("sub");
                let sub_config = std::path::PathBuf::from(
                    run_git(&sub, &["rev-parse", "--absolute-git-dir"]).trim(),
                )
                .join("config");
                let tag = "refs/tags/from-destroy-hook";
                let shell_path = |path: &FsPath| {
                    crate::session::environment::shell_escape(&path.to_string_lossy())
                };
                let hook = if incomplete {
                    format!("printf '%s\\n' '[invalid' >> {}", shell_path(&sub_config))
                } else {
                    // Restore the original checkout HEAD after recording local work. The
                    // parent worktree remains clean, so the submodule gate must find the tag.
                    format!(
                        "git -C {sub} -c user.name=T -c user.email=t@t commit -qm local --allow-empty && git -C {sub} tag from-destroy-hook && git -C {sub} reset -q --hard HEAD^",
                        sub = shell_path(&sub),
                    )
                };
                crate::session::config::update_config(|config| {
                    config.host_hooks.before_destroy = vec![hook];
                })?;
                let branch_head = run_git(main_repo, &["rev-parse", "refs/heads/feat"]);
                let id = row.id.clone();
                crate::server::test_support::seed_instances_on_disk_for_test(
                    "default",
                    vec![row.clone()],
                );
                let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
                crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
                let seq = seed_purge_transcript(&state, &id)?;
                let before = state.runtime.publish(&state).await?;
                let response = delete_session(
                    State(state.clone()),
                    Path(id.clone()),
                    Some(Json(DeleteSessionBody {
                        delete_worktree: true,
                        delete_branch: true,
                        expected_trash: true,
                        expected_trashed_at: row.trashed_at,
                        expected_generation: Some(row.lifecycle_generation),
                        expected_trash_lifecycle_id: row.trash_lifecycle_id.clone(),
                        ..Default::default()
                    })),
                )
                .await
                .into_response();
                assert_eq!(
                    response.status(),
                    StatusCode::CONFLICT,
                    "incomplete={incomplete}"
                );
                assert_eq!(
                    response.headers()[ERROR_CODE_HEADER],
                    "unpushed_submodule_commits"
                );
                let published = state.runtime.snapshot(&state).await?;
                let cursor = &published.value.cursor;
                assert!(cursor.revision > before.value.cursor.revision);
                assert_eq!(
                    response.headers()[RUNTIME_EPOCH_HEADER],
                    cursor.epoch.as_str()
                );
                assert_eq!(
                    response.headers()[RUNTIME_REVISION_HEADER],
                    cursor.revision.to_string().as_str()
                );
                let projected = &published.value.contents.sessions[0];
                assert_eq!(projected.id, id);
                assert_eq!(projected.failed_purge_forced, Some(false));
                assert!(projected.lifecycle_reservation.is_none());

                let stored = Storage::open_unwatched("default")?.load()?;
                let [stored] = stored.as_slice() else {
                    panic!("the refused row must survive");
                };
                assert_eq!(stored.id, id);
                assert_eq!(stored.lifecycle_generation, row.lifecycle_generation + 1);
                assert_eq!(stored.trashed_at, row.trashed_at);
                assert_eq!(stored.trash_lifecycle_id, row.trash_lifecycle_id);
                assert_eq!(stored.failed_purge_forced(), Some(false));
                assert!(stored.lifecycle_reservation.is_none());
                assert_eq!(state.acp_event_store.highest_seq(&id)?, seq);
                assert!(sub.join("mid.md").is_file());
                assert_eq!(
                    run_git(main_repo, &["rev-parse", "refs/heads/feat"]),
                    branch_head
                );
                if incomplete {
                    assert!(std::fs::read_to_string(&sub_config)?.ends_with("[invalid\n"));
                } else {
                    let local = run_git(&sub, &["rev-parse", tag]);
                    assert_ne!(local, run_git(&sub, &["rev-parse", "HEAD"]));
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn committed_purge_retry_retains_transcript_and_owner_on_incomplete_inspection(
    ) -> anyhow::Result<()> {
        use crate::session::deletion::{DeletionRequest, PurgeTransaction};
        use crate::session::{Storage, View};

        const CHILD: &str = "AOE_COMMITTED_PURGE_INSPECTION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let private = tempfile::tempdir_in("/tmp")?;
            let module = module_path!().split_once("::").unwrap().1;
            let test = format!(
                "{module}::committed_purge_retry_retains_transcript_and_owner_on_incomplete_inspection"
            );
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", &test, "--nocapture", "--test-threads=1"])
                .env(CHILD, private.path())
                .env("HOME", private.path())
                .env("XDG_CONFIG_HOME", private.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TEMPLATE_DIR", "")
                .env("AOE_TMUX_SOCKET", private.path().join("tmux.sock"))
                .env("AOE_HOOK_BASE", private.path().join("hooks"))
                .env_remove("TMUX")
                .env_remove("TMUX_PANE");
            for key in [
                "GIT_CONFIG",
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_PARAMETERS",
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_COMMON_DIR",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            ] {
                command.env_remove(key);
            }
            let output = crate::process::run_with_timeout_process_group(
                &mut command,
                std::time::Duration::from_secs(60),
            )?
            .ok_or_else(|| anyhow::anyhow!("committed purge inspection test child timed out"))?;
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "committed purge inspection test child did not pass exactly one test:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let private = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap());
        // SAFETY: this exact-test child changes libgit2's global search path before Git use.
        unsafe { git2::opts::set_search_path(git2::ConfigLevel::System, &private)? };

        let root = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(&root.path().join("home"));
        let app_dir = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app_dir)?;
        crate::tmux::tool_retirement::initialize(&app_dir)?;
        let dirs = repo_with_nested_submodules("feat", FsPath::new("sub"));
        let mut row = submodule_purge_row(root.path(), dirs[0].path());
        row.runtime = View::Structured;
        let id = row.id.clone();
        let checkout = std::path::PathBuf::from(&row.project_path);
        let sub_git = run_git(&checkout.join("sub"), &["rev-parse", "--absolute-git-dir"]);
        let config = FsPath::new(sub_git.trim()).join("config");
        let original_config = std::fs::read(&config)?;
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let seq = seed_purge_transcript(&state, &id)?;
        let request = DeletionRequest {
            session_id: id.clone(),
            instance: row,
            delete_worktree: true,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let committed = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let Ok(transaction) = PurgeTransaction::reserve_unwatched(request)? else {
                anyhow::bail!("fixture must reserve the original row");
            };
            transaction
                .begin_irreversible(None)
                .map_err(|result| anyhow::anyhow!(result.errors.join("; ")))
        })
        .await??;
        let token = committed.owner_token().to_owned();
        assert!(Storage::open_unwatched("default")?.load()?.is_empty());
        std::fs::write(&config, b"[invalid\n")?;
        let result = finish_committed_purge(state.clone(), committed).await?;
        assert!(!result.success && !result.teardown_started);
        assert_eq!(state.acp_event_store.highest_seq(&id)?, seq);
        // Startup/periodic recovery must refuse before its earlier structured shutdown/delete.
        recover_pending_purges(&state).await;
        assert_eq!(state.acp_event_store.highest_seq(&id)?, seq);
        assert!(checkout.join("sub/mid.md").is_file());
        std::fs::write(&config, original_config)?;

        // Make one location indeterminate at a time, with the other known absent. In
        // particular, a clean registration at the original must not mask an aside probe error.
        let aside = checkout.with_file_name(format!(".aoe-purge-{id}"));
        let parked = root.path().join("parked-checkout");
        let blocker = root.path().join("not-a-directory");
        std::fs::rename(&checkout, &parked)?;
        std::fs::write(&blocker, b"")?;
        for (indeterminate, absent) in [(&aside, &checkout), (&checkout, &aside)] {
            std::os::unix::fs::symlink(blocker.join("checkout"), indeterminate)?;
            assert!(!absent.try_exists()?);
            assert_eq!(
                indeterminate.try_exists().unwrap_err().kind(),
                std::io::ErrorKind::NotADirectory
            );
            recover_pending_purges(&state).await;
            assert_eq!(state.acp_event_store.highest_seq(&id)?, seq);
            assert!(parked.join("sub/mid.md").is_file());
            std::fs::remove_file(indeterminate)?;
        }
        std::fs::rename(parked, &checkout)?;

        let recovered = tokio::task::spawn_blocking(|| {
            crate::session::deletion::recover_committed_purge(&mut Default::default())
        })
        .await??
        .expect("the same owner must retry when inspection is possible again");
        assert_eq!(recovered.owner_token(), token);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_purge_fences_spawn_from_retirement_capture_through_cleanup(
    ) -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app_dir)?;
        crate::tmux::tool_retirement::initialize(&app_dir)?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("purge admission", project.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        let id = row.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let checkpoints = std::sync::Mutex::new(Vec::new());
        let observe = |checkpoint| {
            assert!(
                matches!(
                    state.acp_supervisor.begin_spawn_request(&id),
                    Err(SupervisorError::PurgeInProgress(session_id)) if session_id == id
                ),
                "spawn admission must be fenced at {checkpoint:?}"
            );
            checkpoints.lock().unwrap().push(checkpoint);
        };
        let outcome = purge_session_artifacts_inner(
            &state,
            &id,
            row,
            &DeleteSessionBody::default(),
            None,
            None,
            None,
            Some(&observe),
        )
        .await?;
        assert!(matches!(
            outcome,
            PurgeOutcome::Deleted { cleanup_errors, .. } if cleanup_errors.is_empty()
        ));
        assert_eq!(
            checkpoints.into_inner().unwrap(),
            [
                PurgeCheckpoint::CaptureRetirement,
                PurgeCheckpoint::CleanupComplete
            ]
        );
        assert!(state.acp_supervisor.begin_spawn_request(&id).is_ok());
        Ok(())
    }
}
