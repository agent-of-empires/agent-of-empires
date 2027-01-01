//! Pin, archive, trash/restore, rename/summarize triggers, and
//! stop/start/snooze/unread endpoints.

use super::*;
use crate::daemon::{ApiErrorCode, StopTerminalBody, StopTerminalOutcome};
use crate::server::unused::{still_unused, ArchivedBy};

pub async fn update_session_pin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Result<Json<UpdatePinBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let pinned = match body {
        UpdatePinBody::Scoped {
            profile,
            selector,
            select_pinned,
        } => {
            use crate::daemon::{ApiErrorCode, PIN_BY_SELECTOR, RUNTIME_EPOCH_HEADER};
            if id != PIN_BY_SELECTOR {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if !headers.contains_key(RUNTIME_EPOCH_HEADER) {
                return crate::server::api::api_error_with_code_header(
                    ApiErrorCode::RuntimeEpochMismatch,
                    "An epoch is required for selector-based pin updates.",
                );
            }
            return update_pin_by_selector(&state, profile, selector, select_pinned).await;
        }
        UpdatePinBody::Unscoped { pinned } => pinned,
    };

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    let cityhall_mode = state.cityhall_mode;
    let profile = {
        let instances = state.instances.read().await;
        let target = instances.iter().find(|instance| instance.id == id);
        if cityhall_mode && !target.is_some_and(Instance::is_structured) {
            return crate::server::api::cityhall_response();
        }
        let Some(instance) = target else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let persist_id = id.clone();
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "pin update",
        move |instances| {
            let instance = instances
                .iter_mut()
                .find(|instance| instance.id == persist_id)
                .ok_or_else(crate::server::api::session_not_found)?;
            if cityhall_mode && !instance.is_structured() {
                return Err(crate::server::api::cityhall_response());
            }
            apply_pin(instance, pinned);
            Ok(())
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    tracing::info!(target: "session.sync", session = %id, field = "pinned", value = pinned, "session updated");
    drop(guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

fn apply_pin(row: &mut Instance, pinned: bool) {
    if pinned {
        row.pin();
    } else {
        row.unpin();
    }
}

async fn update_pin_by_selector(
    state: &Arc<AppState>,
    mut profile: String,
    selector: String,
    pinned: bool,
) -> axum::response::Response {
    use crate::daemon::{ApiErrorCode, PinOutcome, SessionLookupError};
    // A purge can hold a namespace lease past the client's request deadline.
    let admission = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        state.profile_namespace.write(),
    );
    let Ok(namespace) = admission.await else {
        return crate::server::api::api_error_with_code_header(
            ApiErrorCode::PinNamespaceBusy,
            "Profile namespace is busy; no pin change was made.",
        );
    };
    {
        let metadata = state.canonical_metadata.read().await;
        if profile.is_empty() {
            profile.clone_from(&metadata.default_profile);
        }
        if !metadata.profiles.iter().any(|entry| entry.name == profile) {
            return pin_selection_refused(crate::daemon::SessionLookupError::ProfileNotFound(
                profile,
            ));
        }
    }
    let cityhall_mode = state.cityhall_mode;
    let committed = commit_profile_update_with_refusal(
        state,
        profile,
        "pin update",
        move |rows| {
            if cityhall_mode
                && rows
                    .iter()
                    .any(|row| row.id == selector && !row.is_structured())
            {
                return Err(pin_selection_refused(SessionLookupError::NotFound));
            }
            let (index, _) = aoe_daemon_client::lookup_session(
                &selector,
                rows.iter()
                    .enumerate()
                    .filter(|(_, row)| !cityhall_mode || row.is_structured()),
            )
            .map_err(pin_selection_refused)?;
            let row = &mut rows[index];
            apply_pin(row, pinned);
            Ok(PinOutcome {
                title: row.title.clone(),
            })
        },
        None,
    )
    .await;
    let outcome = match committed {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    drop(namespace);
    match state.runtime.publish(state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "pin publication failed");
            outcome_unconfirmed_response()
        }
    }
}

fn pin_selection_refused(error: crate::daemon::SessionLookupError) -> axum::response::Response {
    session_selection_refused(error, crate::daemon::ApiErrorCode::PinSelectionRefused)
}

pub(super) fn session_selection_refused(
    mut error: crate::daemon::SessionLookupError,
    code: crate::daemon::ApiErrorCode,
) -> axum::response::Response {
    if let crate::daemon::SessionLookupError::Ambiguous { candidates, .. } = &mut error {
        candidates.sort_unstable();
        // Budget for worst-case JSON escaping within the client's error response limit.
        let mut remaining = 1000usize;
        let keep = candidates
            .iter()
            .take(12)
            .take_while(|(id, title)| {
                let bytes = id.len() + title.len();
                if bytes > remaining {
                    return false;
                }
                remaining -= bytes;
                true
            })
            .count();
        candidates.truncate(keep);
    }
    if let crate::daemon::SessionLookupError::ProfileNotFound(name) = &mut error {
        if name.len() > 1000 {
            name.truncate(name.floor_char_boundary(1000));
            name.push('…');
        }
    }
    (code.status(), code.header(), Json(error)).into_response()
}

/// 409 for ignore refusing a sunk row. The codes stay the ones clients already
/// switch on; the message names ignore instead of a start.
fn ignore_blocked_response(blocked: crate::session::StartBlocked) -> axum::response::Response {
    use crate::daemon::ApiErrorCode;
    let (code, message) = match blocked {
        crate::session::StartBlocked::Archived => (
            ApiErrorCode::SessionArchived,
            "An archived session cannot be ignored; unarchive it first",
        ),
        crate::session::StartBlocked::Trashed => (
            ApiErrorCode::SessionTrashed,
            "A session in trash cannot be ignored; restore it first",
        ),
    };
    crate::server::api::api_error_with_code_header(code, message)
}

/// Ignore or unignore a session managed by another session. The row stays
/// live and present; archive, snooze, and trash are untouched. Ignoring
/// requires a manager and refuses an archived or trashed session because
/// those states outrank it.
pub async fn update_session_ignored(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateIgnoredBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|instance| instance.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let ignored = body.ignored;
    let persist_id = id.clone();
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "ignore update",
        move |instances| {
            let Some(instance) = instances
                .iter_mut()
                .find(|instance| instance.id == persist_id)
            else {
                return Err(crate::server::api::session_not_found());
            };
            if ignored {
                // Archive and trash outrank ignore; ignoring a sunk row would persist a
                // state the rest of the dashboard reads as archived or trashed.
                if instance.is_trashed() {
                    return Err(ignore_blocked_response(
                        crate::session::StartBlocked::Trashed,
                    ));
                }
                if instance.is_archived() {
                    return Err(ignore_blocked_response(
                        crate::session::StartBlocked::Archived,
                    ));
                }
                // Only a managed row can be ignored; otherwise the marker would outlive
                // the manager link that gives it meaning.
                if instance.parent_session_id.is_none() {
                    return Err(crate::server::api::api_error(
                        axum::http::StatusCode::BAD_REQUEST,
                        "session_not_managed",
                        "Only a session managed by another session can be ignored",
                    ));
                }
                instance.ignore();
            } else {
                instance.unignore();
            }
            Ok(())
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    tracing::info!(target: "session.sync", session = %id, field = "ignored", value = ignored, "session updated");
    drop(guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Hide or unhide a session: it moves to the Hidden section and keeps running,
/// notifying and taking sends. Use does not clear the mark.
pub async fn update_session_hidden(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateHiddenBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|instance| instance.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let hidden = body.hidden;
    let persist_id = id.clone();
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "hide update",
        move |instances| {
            let Some(instance) = instances
                .iter_mut()
                .find(|instance| instance.id == persist_id)
            else {
                return Err(crate::server::api::session_not_found());
            };
            if hidden {
                instance.hide();
            } else {
                instance.unhide();
            }
            Ok(())
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    tracing::info!(target: "session.sync", session = %id, field = "hidden", value = hidden, "session updated");
    drop(guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Take ownership of a managed session: clear its manager link and ignore
/// marker while preserving the row, conversation, worktree, and every
/// unrelated triage timestamp.
pub async fn reclaim_session_ownership(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<ReclaimOwnershipBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    if !body.reclaim {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "reclaim must be true",
        );
    }

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|instance| instance.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let persist_id = id.clone();
    let committed = commit_profile_update(
        &state,
        profile,
        "reclaim ownership",
        move |instances| {
            if let Some(instance) = instances
                .iter_mut()
                .find(|instance| instance.id == persist_id)
            {
                instance.reclaim_ownership();
            }
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    tracing::info!(target: "session.sync", session = %id, field = "ownership", value = "reclaimed", "session updated");
    drop(guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

#[derive(Debug, thiserror::Error)]
#[error("archive outcome is unconfirmed")]
struct ArchiveOutcomeUnconfirmed;

struct ArchiveReservationRelease {
    native: Option<crate::server::session_store::NativeSessionStore>,
    id: String,
    generation: Option<u64>,
}

impl Drop for ArchiveReservationRelease {
    fn drop(&mut self) {
        if let (Some(native), Some(generation)) = (self.native.take(), self.generation.take()) {
            crate::session::SessionStore::defer_lifecycle_release(
                native,
                std::mem::take(&mut self.id),
                crate::session::LifecycleRelease::Reservation(LifecycleOperation::Stop),
                generation,
                None,
            );
        }
    }
}

struct TrashReservationRetirement<'a> {
    native: crate::server::session_store::NativeSessionStore,
    id: &'a str,
    generation: Option<u64>,
}

impl Drop for TrashReservationRetirement<'_> {
    fn drop(&mut self) {
        if let Some(generation) = self.generation {
            if let Err(error) = self.native.retire_trash_reservation(self.id, generation) {
                tracing::warn!(target: "session.trash", session = %self.id, %error, "unfinished trash lease retirement failed");
            }
        }
    }
}

#[cfg(test)]
mod trash_reservation_tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_trash_claim_retires_only_its_durable_owner() {
        for failure in [
            "returned",
            "claim_adoption",
            "terminal_adoption",
            "superseded",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = Instance::new("trash claim boundary", "/tmp/trash-claim-boundary");
            row.source_profile = "default".into();
            let id = row.id.clone();
            let initial_generation = row.lifecycle_generation;
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let worker_state = state.clone();
            let worker_id = id.clone();
            let peer_at = crate::time::Timestamp::now()
                + Instance::LIFECYCLE_RESERVATION_TTL
                + crate::time::Duration::seconds(1);
            let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let native = crate::server::session_store::NativeSessionStore::open(
                    worker_state.clone(),
                    "default",
                    Some(worker_id.clone()),
                )?;
                let mut retirement = TrashReservationRetirement {
                    native,
                    id: &worker_id,
                    generation: None,
                };
                let store: &dyn crate::session::SessionStore = &retirement.native;
                let _lifecycle = store
                    .storage()
                    .acquire_instance_lifecycle_lock(&worker_id)?;
                if failure == "claim_adoption" {
                    let state = worker_state.clone();
                    crate::server::session_store::before_next_adoption_for_test(move || {
                        state.canonical_metadata.blocking_write().profiles.clear();
                    });
                }
                let generation = store.update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == worker_id).unwrap();
                    let generation = row.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Trash,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        crate::time::Timestamp::now(),
                    )?;
                    retirement.generation = Some(generation);
                    row.trash();
                    Ok(generation)
                })?;
                if failure == "returned" {
                    anyhow::bail!("post-claim operation failed");
                }
                if failure == "terminal_adoption" {
                    let state = worker_state.clone();
                    crate::server::session_store::before_next_adoption_for_test(move || {
                        state.canonical_metadata.blocking_write().profiles.clear();
                    });
                }
                store.update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == worker_id).unwrap();
                    if failure == "superseded" {
                        row.try_acquire_lifecycle_reservation(
                            LifecycleOperation::Trash,
                            Instance::LIFECYCLE_RESERVATION_TTL,
                            peer_at,
                        )?;
                    } else {
                        row.release_lifecycle_reservation_if_owned(
                            LifecycleOperation::Trash,
                            generation,
                        );
                    }
                    Ok(())
                })?;
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(result.is_ok(), failure == "superseded");
            let stored = crate::session::Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .unwrap();
            assert!(stored.is_trashed());
            assert_eq!(stored.project_path, "/tmp/trash-claim-boundary");
            match failure {
                "terminal_adoption" => {
                    assert!(stored.lifecycle_reservation.is_none());
                    assert_eq!(stored.lifecycle_generation, initial_generation + 1);
                }
                "superseded" => {
                    assert_eq!(stored.lifecycle_generation, initial_generation + 2);
                    assert_eq!(stored.lifecycle_reservation.unwrap().at, peer_at);
                }
                _ => {
                    assert_eq!(stored.lifecycle_generation, initial_generation + 1);
                    assert!(stored.has_pending_trash());
                    assert!(!stored.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()));
                    let mut retry = stored;
                    assert_eq!(
                        retry
                            .try_acquire_lifecycle_reservation(
                                LifecycleOperation::Trash,
                                Instance::LIFECYCLE_RESERVATION_TTL,
                                crate::time::Timestamp::now(),
                            )
                            .unwrap(),
                        initial_generation + 2
                    );
                }
            }
        }
    }
}

pub async fn update_session_archive(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateArchiveBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    match body {
        Ok(Json(body)) => set_archived(state, id, body, None).await,
        Err(rejection) => rejection.into_response(),
    }
}

/// With `if_unused`, a Session in use after all counts as not found.
pub(super) async fn set_archived(
    state: Arc<AppState>,
    id: String,
    body: UpdateArchiveBody,
    if_unused: Option<ArchivedBy>,
) -> axum::response::Response {
    use crate::session::SandboxCleanupRecord;

    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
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
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let worker_state = state.clone();
    let worker_id = id.clone();
    let (archived, kill_pane) = (body.archived, body.kill_pane);
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let started = std::time::Instant::now();
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state.clone(), &profile, Some(worker_id.clone()),
        )?;
        let store: &dyn crate::session::SessionStore = &native;
        let _title = crate::session::acquire_session_title_lock(&worker_id)?;
        let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&worker_id)?;
        tracing::info!(target: "session.lifecycle", session = %worker_id, elapsed = ?started.elapsed(), "archive locks acquired");
        let mut candidate = None;
        let reserved = store.update(|rows, groups| {
            if let Some(by) = if_unused {
                let unused = still_unused(&worker_state, &worker_id, by, rows, groups)?;
                anyhow::ensure!(unused, LifecycleTargetError::Missing);
            }
            let row = rows.iter_mut().find(|row| row.id == worker_id)
                .ok_or(LifecycleTargetError::Missing)?;
            if worker_state.cityhall_mode && !row.is_structured() {
                return Err(LifecycleTargetError::CityHall.into());
            }
            if row.has_pending_trash() {
                return Err(crate::session::LifecycleReservationError::Busy(LifecycleOperation::Trash).into());
            }
            if row.is_trashed() {
                return Err(LifecycleTargetError::Blocked(crate::session::StartBlocked::Trashed).into());
            }
            let now = crate::time::Timestamp::now();
            if matches!(row.status, Status::Creating | Status::Deleting)
                || row.has_fresh_lifecycle_reservation(now) {
                return Err(LifecycleTargetError::Busy.into());
            }
            let previous_generation = row.lifecycle_generation;
            if !body.archived {
                if row.is_archived() {
                    SandboxCleanupRecord::carry_through_archive_change(row, previous_generation);
                }
                row.unarchive();
                return Ok(None);
            }
            let generation = row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop, Instance::LIFECYCLE_RESERVATION_TTL, now,
            )?;
            SandboxCleanupRecord::carry_through_archive_change(row, previous_generation);
            row.archive();
            candidate = Some((generation, row.created_at));
            Ok(Some((generation, row.clone())))
        });
        let reserved = match reserved {
            Ok(reserved) => reserved,
            Err(error) => {
                if let Some((generation, created_at)) = candidate {
                    let owned = if error.is::<crate::session::SessionCommitApplied>() {
                        true
                    } else {
                        let proof = (|| -> anyhow::Result<bool> {
                            store.storage().verify_bound_profile()?;
                            let (rows, _) = store.storage().load_complete_with_groups()?;
                            Ok(rows.iter().any(|row| row.id == worker_id
                                && row.created_at == created_at
                                && row.is_archived()
                                && row.lifecycle_reservation_is_owned(LifecycleOperation::Stop, generation)))
                        })();
                        match proof {
                            Ok(owned) => owned,
                            Err(proof_error) => return Err(error
                                .context(format!("Archive reservation ownership is unavailable: {proof_error:#}"))
                                .context(ArchiveOutcomeUnconfirmed)),
                        }
                    };
                    if owned {
                        let _release = ArchiveReservationRelease {
                            native: Some(native), id: worker_id.clone(), generation: Some(generation),
                        };
                        return Err(error.context(ArchiveOutcomeUnconfirmed));
                    }
                    return Err(error.context(ArchiveOutcomeUnconfirmed));
                }
                return Err(error);
            }
        };
        let Some((generation, mut instance)) = reserved else {
            return Ok(());
        };
        // Here too, since a later step can fail.
        crate::server::push::clear_session_pushes(&worker_state, &worker_id);
        let mut release = ArchiveReservationRelease {
            native: Some(native), id: worker_id.clone(), generation: Some(generation),
        };
        let native = release.native.as_ref().expect("owned archive store");
        let store: &dyn crate::session::SessionStore = native;
        instance.source_profile = profile;
        instance.file_watch = Some(worker_state.file_watch.clone());
        let stopped = if instance.is_structured() {
            match tokio::runtime::Handle::current().block_on(worker_state.acp_supervisor.shutdown(&worker_id)) {
                Ok(()) | Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) => {}
                Err(error) => tracing::warn!(target: "acp.supervisor", session = %worker_id, %error, "shutdown during archive failed"),
            }
            tracing::info!(target: "session.lifecycle", session = %worker_id, elapsed = ?started.elapsed(), "archive worker shut down");
            if body.kill_pane {
                instance.kill_ancillary_tmux_sessions_locked()
            } else { Ok(()) }
        } else if body.kill_pane {
            instance.kill_all_tmux_sessions_locked()
        } else { Ok(()) };
        tracing::info!(target: "session.lifecycle", session = %worker_id, elapsed = ?started.elapsed(), "archive teardown done");
        let finalized = store.update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == worker_id)
                .ok_or(LifecycleTargetError::Missing)?;
            let status = if stopped.is_err() {
                Status::Error
            } else if instance.is_structured() || body.kill_pane {
                Status::Stopped
            } else {
                row.status
            };
            if !row.finish_lifecycle_status(LifecycleOperation::Stop, generation, status) {
                return Err(LifecycleTargetError::Busy.into());
            }
            if let Err(error) = &stopped { row.last_error.set(error.to_string()); }
            Ok(())
        });
        if let Err(error) = finalized {
            if error.is::<crate::session::SessionCommitApplied>() {
                release.generation = None;
            }
            return Err(error.context(ArchiveOutcomeUnconfirmed));
        }
        release.generation = None;
        if instance.is_structured() || body.kill_pane {
            native.refresh_pane_observations(&instance)
                .map_err(|error| error.context(ArchiveOutcomeUnconfirmed))?;
        }
        stopped.map_err(|error| error.context(ArchiveOutcomeUnconfirmed))
    }).await.map_err(anyhow::Error::from).and_then(|result| result);
    if let Err(error) = result {
        if error.is::<ArchiveOutcomeUnconfirmed>()
            || error.is::<crate::session::SessionCommitApplied>()
        {
            return crate::server::api::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "outcome_unconfirmed",
                "Archive may have committed, but completion is unconfirmed. Check canonical state before retrying.",
            );
        }
        if let Some(response) = lifecycle_rejection(&state, &error) {
            return response;
        }
        if error.is::<crate::session::NativeStoreUnavailable>() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        tracing::warn!(target: "http.api.sessions", session = %id, %error, "archive commit failed");
        return persist_failed_response();
    }
    if archived {
        tracing::info!(target: "session.lifecycle", session = %id, kill_pane, "session archived");
        crate::server::push::clear_session_pushes(&state, &id);
    } else {
        tracing::info!(target: "session.lifecycle", session = %id, kill_pane, "session unarchived");
    }
    drop(guard);
    drop(submission);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Commit the engagement timestamp and unsink an archived or snoozed row together.
pub async fn touch_session_access(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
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
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let profile = {
        let instances = state.instances.read().await;
        let Some(row) = instances.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        if row.is_trashed() {
            // A trashed row is not mid-lifecycle: it is shelved, and the rest
            // of the surface answers that with its own code and a message the
            // caller can act on rather than a generic busy.
            return crate::server::api::start_blocked_response(
                crate::session::StartBlocked::Trashed,
            );
        }
        if matches!(row.status, Status::Creating | Status::Deleting) {
            return lifecycle_rejection(&state, &LifecycleTargetError::Busy.into())
                .unwrap_or_else(|| StatusCode::CONFLICT.into_response());
        }
        row.source_profile.clone()
    };
    let persist_id = id.clone();
    if let Err(response) = commit_profile_update(
        &state,
        profile,
        "session access",
        move |rows| {
            if let Some(row) = rows.iter_mut().find(|row| row.id == persist_id) {
                row.touch_last_accessed();
            }
        },
        None,
    )
    .await
    {
        return response;
    }
    drop(guard);
    drop(submission);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}
/// Recheck ownership under identity and lifecycle exclusion before relocation.
pub async fn trash_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<TrashSessionBody>>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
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
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    let worker_state = state.clone();
    let worker_id = id.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state.clone(), &profile, Some(worker_id.clone()),
        )?;
        let mut retirement = TrashReservationRetirement {
            native,
            id: &worker_id,
            generation: None,
        };
        let native = &retirement.native;
        let store: &dyn crate::session::SessionStore = native;
        let title = crate::session::acquire_session_title_lock(&worker_id)?;
        let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&worker_id)?;
        let instance = store.update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == worker_id)
                .ok_or(LifecycleTargetError::Missing)?;
            if worker_state.cityhall_mode && !row.is_structured() {
                return Err(LifecycleTargetError::CityHall.into());
            }
            if body.expected_profile.as_deref().is_some_and(|profile| profile != store.storage().profile()) {
                return Err(crate::session::LifecycleReservationError::Superseded.into());
            }
            if body.expected_generation.is_some_and(|generation| generation != row.lifecycle_generation) {
                return Err(crate::session::LifecycleReservationError::Superseded.into());
            }
            super::delete::release_orphaned_launch(&worker_state, row);
            let retrying = row.is_trashed();
            if retrying {
                if row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) {
                    return Err(LifecycleTargetError::Busy.into());
                }
                if !row.lifecycle_reservation_is_owned(LifecycleOperation::Trash, row.lifecycle_generation) {
                    return Ok(Err(row.clone()));
                }
            }
            row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Trash, Instance::LIFECYCLE_RESERVATION_TTL, crate::time::Timestamp::now(),
            )?;
            retirement.generation = Some(row.lifecycle_generation);
            row.trash();
            Ok(Ok((row.clone(), retrying)))
        })?;
        use crate::session::trash::{self, RelocateOutcome};
        let (mut instance, retrying) = match instance {
            Ok(reserved) => reserved,
            // The first answer may not have reached its client. Recheck ordinary Trash Stop,
            // but only report (never retry) a retained Structured Stop cleanup attempt.
            Err(trashed) => {
                let warning = if trashed.sandbox_cleanup.is_some() {
                    trash::retained_stop_warning(&trashed)
                } else {
                    let warning = trash::stop_trashed_sandbox(&trashed).err();
                    store.update(|rows, _| {
                        if let Some(row) = rows.iter_mut().find(|row| row.id == worker_id) {
                            record_trash_stop(row, warning.is_some());
                        }
                        Ok(())
                    })?;
                    warning
                };
                return Ok((add_trash_stop_warning(RelocateOutcome::Skipped, warning), None));
            }
        };
        // Here too, since a later step can fail.
        crate::server::push::clear_session_pushes(&worker_state, &worker_id);
        instance.source_profile = profile;
        instance.file_watch = Some(worker_state.file_watch.clone());
        let generation = instance.lifecycle_generation;
        let stopped = if instance.is_structured() {
            match tokio::runtime::Handle::current().block_on(worker_state.acp_supervisor.shutdown(&worker_id)) {
                Ok(()) | Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) => {}
                Err(error) => tracing::warn!(target: "acp.supervisor", session = %worker_id, %error, "shutdown during trash failed"),
            }
            if body.kill_pane {
                instance.kill_ancillary_tmux_sessions_locked()
            } else { Ok(()) }
        } else if body.kill_pane {
            instance.kill_all_tmux_sessions_locked()
        } else { Ok(()) };
        let stopped = stopped.map_err(|error| {
            tracing::warn!(target: "http.api.sessions", session = %worker_id, error = %format_args!("{error:#}"), "trash tmux teardown failed");
            let kept = if instance.is_sandboxed() {
                "folder and sandbox container as they were"
            } else {
                "folder as it was"
            };
            format!(
                "AoE could not stop all of the session's terminals, so it left the session's \
                 {kept}. Close the terminals, then delete the session from the trash or restore it."
            )
        });
        if instance.is_structured() || body.kill_pane {
            native.refresh_pane_observations(&instance)?;
        }
        drop(_lifecycle);
        drop(title);
        let _identity = crate::session::acquire_session_identity_lock()?;
        let _lifecycle = store.storage().acquire_instance_lifecycle_lock(&worker_id)?;
        instance = store.update(|rows, _| {
            let row = rows.iter().find(|row| row.id == worker_id)
                .ok_or(LifecycleTargetError::Missing)?;
            if !row.is_trashed() || !row.lifecycle_reservation_is_owned(LifecycleOperation::Trash, generation) {
                return Err(LifecycleTargetError::Busy.into());
            }
            Ok(row.clone())
        })?;
        instance.source_profile = store.storage().profile().to_owned();
        instance.file_watch = Some(worker_state.file_watch.clone());
        let (mut outcome, stop_warning) = match &stopped {
            Ok(()) => match trash::prepare_trashed_worktree(&mut instance) {
                Ok(outcome) => (outcome, None),
                Err(warning) => (RelocateOutcome::Skipped, Some(warning)),
            },
            Err(_) => (RelocateOutcome::Skipped, trash::retained_stop_warning(&instance)),
        };
        if retrying && !matches!(outcome, RelocateOutcome::Relocated { .. }) {
            outcome = trash::recover_trashed_worktree_move(&mut instance).unwrap_or(outcome);
        }
        let terminal = !retrying
            || matches!(outcome, crate::session::trash::RelocateOutcome::Relocated { .. })
            || crate::session::trash::trashed_worktree_location_is_verified(&instance)
            || crate::session::trash::trashed_worktree_paths_are_missing(&instance);
        // Never a move that landed: that is terminal.
        let outcome = if !terminal {
            crate::session::trash::RelocateOutcome::Failed {
                reason: "AoE could not confirm where its worktree is, so the move to the trash is not finished. Move the session to the trash again.".into(),
            }
        } else {
            outcome
        };
        let relocation = matches!(outcome, crate::session::trash::RelocateOutcome::Relocated { .. })
            .then(|| crate::session::trash::TrashRelocation {
                new_project_path: instance.project_path.clone(),
                pre_trash_project_path: instance.pre_trash_project_path.clone(),
                holds_sandbox_pin: instance.sandbox_pin.is_some(),
            });
        let mut superseded = false;
        let committed = store.update(|rows, _| {
            if let Some(relocation) = &relocation {
                match crate::session::claim::commit_trash_relocation(rows, &worker_id, generation, relocation) {
                    crate::session::claim::RelocationCommit::Persisted => {}
                    crate::session::claim::RelocationCommit::AlreadyGone => return Err(LifecycleTargetError::Missing.into()),
                    crate::session::claim::RelocationCommit::Superseded => {
                        superseded = true;
                        return Ok(());
                    }
                }
            } else {
                let row = rows.iter_mut().find(|row| row.id == worker_id)
                    .ok_or(LifecycleTargetError::Missing)?;
                if !row.lifecycle_reservation_is_owned(LifecycleOperation::Trash, generation) {
                    return Err(LifecycleTargetError::Busy.into());
                }
                if terminal {
                    row.release_lifecycle_reservation_if_owned(LifecycleOperation::Trash, generation);
                } else {
                    row.retire_trash_reservation_if_owned(generation, crate::time::Timestamp::now());
                }
            }
            if let Err(reason) = &stopped {
                let row = rows.iter_mut().find(|row| row.id == worker_id)
                    .ok_or(LifecycleTargetError::Missing)?;
                if row.sandbox_cleanup.is_none() {
                    row.status = Status::Error;
                }
                row.last_error.set(reason.clone());
            } else if let Some(row) = rows.iter_mut().find(|row| row.id == worker_id) {
                // The client may have given up on the request. Keep the warning on disk too.
                record_trash_stop(row, stop_warning.is_some());
            }
            Ok(())
        });
        if let Some(relocation) = relocation.filter(|_| superseded) {
            if let crate::session::trash::RestoreOutcome::Failed { reason } =
                crate::session::trash::undo_raced_relocation(&instance, &relocation)
            {
                tracing::warn!(target: "session.trash", session = %worker_id, %reason, "could not move superseded trash relocation back");
            }
            committed?;
            return Err(LifecycleTargetError::Busy.into());
        }
        committed?;
        retirement.generation = None;
        Ok((
            add_trash_stop_warning(outcome, stop_warning),
            stopped.err().map(|reason| match stop_warning {
                Some(warning) => format!("{reason} {warning}"),
                None => reason,
            }),
        ))
    }).await.map_err(anyhow::Error::from).and_then(|result| result);
    if result.is_ok() {
        tracing::info!(target: "session.trash", session = %id, "session trashed");
        crate::server::push::clear_session_pushes(&state, &id);
    }
    let relocation = match result {
        Ok((_, Some(reason))) => crate::daemon::TrashRelocationOutcome::TeardownFailed { reason },
        Ok((crate::session::trash::RelocateOutcome::Failed { reason }, None)) => {
            tracing::warn!(target: "http.api.sessions", session = %id, %reason, "trash worktree relocation skipped");
            crate::daemon::TrashRelocationOutcome::Failed { reason }
        }
        Ok((crate::session::trash::RelocateOutcome::KeptForContainer, None)) => {
            crate::daemon::TrashRelocationOutcome::Skipped {
                reason: Some(crate::session::trash::KEPT_FOR_CONTAINER.into()),
            }
        }
        Ok((crate::session::trash::RelocateOutcome::Skipped, None)) => {
            crate::daemon::TrashRelocationOutcome::Skipped { reason: None }
        }
        Ok((crate::session::trash::RelocateOutcome::Relocated { warning, .. }, None)) => {
            if let Some(warning) = &warning {
                tracing::warn!(target: "http.api.sessions", session = %id, %warning, "trashed worktree is degraded");
            }
            crate::daemon::TrashRelocationOutcome::Relocated { warning }
        }
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "trash transition failed");
            return persist_failed_response();
        }
    };
    drop(guard);
    drop(submission);
    drop(namespace);
    crate::server::runtime::session_mutation_response(
        &state,
        &id,
        Some(crate::daemon::TrashOutcome { relocation }),
    )
    .await
}

fn add_trash_stop_warning(
    outcome: crate::session::trash::RelocateOutcome,
    stop_warning: Option<&str>,
) -> crate::session::trash::RelocateOutcome {
    use crate::session::trash::RelocateOutcome;

    let Some(stop_warning) = stop_warning else {
        return outcome;
    };
    match outcome {
        RelocateOutcome::Relocated { from, to, warning } => RelocateOutcome::Relocated {
            from,
            to,
            warning: Some(match warning {
                Some(warning) => format!("{warning} {stop_warning}"),
                None => stop_warning.into(),
            }),
        },
        RelocateOutcome::Failed { reason } => RelocateOutcome::Failed {
            reason: format!("{reason} {stop_warning}"),
        },
        RelocateOutcome::KeptForContainer | RelocateOutcome::Skipped => RelocateOutcome::Failed {
            reason: stop_warning.into(),
        },
    }
}

/// Keeps a failed sandbox stop on the trashed row, and clears it once a stop works.
fn record_trash_stop(row: &mut Instance, failed: bool) {
    if row.sandbox_cleanup.is_some() {
        // Changing the status would revoke the stopped binding that Restore must carry.
        return;
    }
    if failed {
        row.status = Status::Error;
    } else if row.sandbox_stop_failed {
        row.status = Status::Stopped;
    }
    row.sandbox_stop_failed = failed;
}

pub async fn restore_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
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
    let profile = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.source_profile.clone()
    };
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct WorktreeFailure(String);

    let worker_state = state.clone();
    let worker_id = id.clone();
    let result =
        tokio::task::spawn_blocking(move || -> anyhow::Result<crate::daemon::RestoreOutcome> {
            let native = crate::server::session_store::NativeSessionStore::open(
                worker_state.clone(),
                &profile,
                Some(worker_id.clone()),
            )?;
            let store: &dyn crate::session::SessionStore = &native;
            let _identity = crate::session::acquire_session_identity_lock()?;
            let _lifecycle = store
                .storage()
                .acquire_instance_lifecycle_lock(&worker_id)?;
            let claimed = store.update(|rows, _| {
                let row = rows
                    .iter()
                    .find(|row| row.id == worker_id)
                    .ok_or(LifecycleTargetError::Missing)?;
                if worker_state.cityhall_mode && !row.is_structured() {
                    return Err(LifecycleTargetError::CityHall.into());
                }
                let now = crate::time::Timestamp::now();
                if !row.is_trashed() {
                    if row.has_fresh_lifecycle_reservation(now) {
                        return Err(row.lifecycle_reservation.as_ref().map_or(
                            LifecycleTargetError::Busy.into(),
                            |reservation| {
                                crate::session::LifecycleReservationError::Busy(reservation.op)
                                    .into()
                            },
                        ));
                    }
                    return Ok(None);
                }
                match crate::session::claim::decide_restore_claim(rows, &worker_id, now)? {
                    crate::session::claim::RestoreClaimDecision::Claimed(generation) => {
                        let row = rows
                            .iter()
                            .find(|row| row.id == worker_id)
                            .ok_or(LifecycleTargetError::Missing)?;
                        Ok(Some((generation, row.clone())))
                    }
                    crate::session::claim::RestoreClaimDecision::AlreadyGone => {
                        Err(LifecycleTargetError::Missing.into())
                    }
                    crate::session::claim::RestoreClaimDecision::Busy(holder) => {
                        Err(crate::session::LifecycleReservationError::Busy(holder).into())
                    }
                }
            })?;
            let Some((generation, mut instance)) = claimed else {
                return Ok(crate::daemon::RestoreOutcome::AlreadyRestored);
            };
            instance.source_profile = profile;
            instance.file_watch = Some(worker_state.file_watch.clone());
            let release_claim = || {
                store.update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == worker_id)
                        .ok_or(LifecycleTargetError::Missing)?;
                    if !row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Restore,
                        generation,
                    ) {
                        return Err(LifecycleTargetError::Busy.into());
                    }
                    Ok(())
                })
            };
            // Only a worktree that has to move consults its container. A restore removes none,
            // so like a purge it leaves one it cannot ask about and says where.
            let moves = instance
                .pre_trash_project_path
                .as_ref()
                .is_some_and(|original| original != &instance.project_path);
            // One that answers stays for the move below to judge.
            let left_behind = (moves && instance.sandbox_cleanup.is_none())
                .then(|| crate::session::worktree_edit::leave_unreachable_pin(&mut instance))
                .and_then(Result::ok)
                .flatten();
            let warning = match crate::session::trash::restore_worktree_location(&mut instance) {
                crate::session::trash::RestoreOutcome::Failed { reason } => {
                    release_claim()?;
                    return Err(WorktreeFailure(reason).into());
                }
                crate::session::trash::RestoreOutcome::Restored { warning, .. } => warning,
                crate::session::trash::RestoreOutcome::NoChange => None,
            };
            store.update(|rows, _| {
                match crate::session::claim::finalize_restore_commit(
                    rows,
                    &worker_id,
                    generation,
                    &instance.project_path,
                    &instance.pre_trash_project_path,
                ) {
                    crate::session::claim::RestoreCommit::Committed => Ok(()),
                    crate::session::claim::RestoreCommit::AlreadyGone => {
                        Err(LifecycleTargetError::Missing.into())
                    }
                    crate::session::claim::RestoreCommit::Superseded => {
                        Err(crate::session::LifecycleReservationError::Superseded.into())
                    }
                }
            })?;
            if let Some(warning) = &warning {
                tracing::warn!(target: "http.api.sessions", session = %worker_id, %warning, "restored worktree is degraded");
            }
            if left_behind.is_some() {
                crate::session::worktree_edit::forget_saved_pin(store, &worker_id);
            }
            let warnings: Vec<String> = warning.into_iter().chain(left_behind).collect();
            let warning = (!warnings.is_empty()).then(|| warnings.join(" "));
            Ok(crate::daemon::RestoreOutcome::Restored { warning })
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if let Some(WorktreeFailure(reason)) = error.downcast_ref::<WorktreeFailure>() {
                tracing::warn!(target: "session.restore", session = %id, %reason, "restore rejected: worktree conflict");
                return crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::WorktreeRestoreFailed,
                    format!("Could not restore the worktree: {reason}"),
                );
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "restore transition failed");
            return persist_failed_response();
        }
    };
    tracing::info!(target: "session.restore", session = %id, ?outcome, "session restored");
    drop(guard);
    drop(submission);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, Some(outcome)).await
}

/// `POST /api/sessions/:id/smart-rename`. Manual "Auto-name now" for a
/// structured session: clears the per-session attempted gate and regenerates the
/// title from the first prompt, even over one already chosen. Waits for the
/// rename: `200` once the title is saved, `409` when nothing could be applied,
/// `502` with the agent's reason on failure, `504` past the rename deadline.
/// A terminal session's rename runs detached, so it answers `202` with the row.
pub async fn force_smart_rename(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // CityHall rejects terminal targets before admitting any work.
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = crate::server::api::read_only_block(&state) {
        return resp;
    }

    let Some((profile, tool, command, config_path, sandboxed, title, structured)) = ({
        let instances = state.instances.read().await;
        instances.iter().find(|i| i.id == id).map(|i| {
            (
                i.source_profile.clone(),
                i.tool.clone(),
                i.command.clone(),
                i.repo_config_path().to_path_buf(),
                i.is_sandboxed(),
                i.title.clone(),
                i.is_structured(),
            )
        })
    }) else {
        return crate::server::api::session_not_found();
    };

    // Manual requests bypass the setting and current-title gates; the worker revalidates all others.
    let resolved = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        &profile,
        &config_path,
    );
    let config = &resolved.session;
    if let Err(reason) = crate::session::smart_rename::check_eligible_with_declarations(
        true,
        true,
        true,
        &title,
        &tool,
        &config.smart_rename_agent,
        sandboxed,
        &command,
        config,
    ) {
        return api_error(StatusCode::CONFLICT, reason.as_str(), reason.user_message());
    }

    // A sandboxed session's one-shot runs inside its container, so a stopped
    // container is the remaining way the spawned job would drop the session
    // after the static gate passed. Without probing here this would answer 202
    // while nothing renames. The spawned try_smart_rename re-probes and stays
    // the authority.
    if sandboxed {
        use crate::containers::Probe;
        let sid = id.clone();
        let probe = tokio::task::spawn_blocking(move || {
            crate::containers::DockerContainer::from_session_id(&sid).probe_running()
        })
        .await;
        // A failed inspection is not a stopped container: telling the user to
        // start one that may already be running sends them the wrong way, so the
        // runtime error is its own state. Same split as the TUI preflight.
        let unknown = match probe {
            Ok(Probe::Running) => None,
            Ok(Probe::NotRunning) => {
                return api_error(StatusCode::CONFLICT, "container_not_running", "The session's sandbox container is not running, so its agent cannot be asked for a name. Open the session to start it, then try again.");
            }
            Ok(Probe::Unknown(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(err) = unknown {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "container_state_unknown", format!("Couldn't check the session's sandbox container, so its agent cannot be asked for a name: {err}"));
        }
    }

    tracing::info!(target: "smart_rename", session = %id, structured, "manual rename requested");
    if !structured {
        state.runtime.work.spawn(
            "server.terminal_smart_rename",
            crate::server::smart_rename::try_terminal_smart_rename(
                state.clone(),
                profile,
                id.clone(),
                true,
            ),
        );
        return crate::server::runtime::accepted_session_mutation_response(&state, &id).await;
    }

    let Some((first_user_prompt, agent_prose)) = state
        .acp_event_store
        .first_turn_context(&id, crate::session::smart_rename::FIRST_TURN_AGENT_BYTES)
    else {
        return api_error(
            StatusCode::CONFLICT,
            "no_prompt",
            "No prompt to name this session from yet",
        );
    };
    let context = crate::session::smart_rename::render_first_turn(&first_user_prompt, &agent_prose);

    // Clear the attempted gate so try_smart_rename does not short-circuit on a
    // prior failed attempt. Its inflight guard still prevents a concurrent run.
    {
        let mut attempted = state
            .smart_rename_attempted
            .lock()
            .expect("smart_rename_attempted poisoned");
        attempted.remove(&id);
    }
    state.runtime.bump_projection();

    use crate::server::smart_rename::SmartRenameError;
    let Err(err) = crate::server::smart_rename::try_smart_rename(
        state.clone(),
        id.clone(),
        crate::session::smart_rename::SmartRenameInput {
            first_user_prompt,
            context,
        },
        // Manual action forces past the smart_rename-disabled gate (#3039).
        true,
    )
    .await
    else {
        return crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await;
    };
    use crate::daemon::ApiErrorCode;
    let (code, message) = match err {
        SmartRenameError::Skipped(_) => (
            ApiErrorCode::SmartRenameSkipped,
            "No session title could be applied",
        ),
        SmartRenameError::Failed(_) => (ApiErrorCode::SmartRenameFailed, "The naming agent failed"),
        SmartRenameError::TimedOut => (
            ApiErrorCode::SmartRenameTimeout,
            "The naming agent timed out",
        ),
    };
    crate::server::api::api_error_with_code_header(code, message)
}

/// On-demand "summarize the conversation so far" for a structured-view
/// session. Preflights the same eligibility gate the spawned task re-applies
/// so the caller never gets a 202 for a session that would silently drop, then
/// runs the summary one-shot detached (best-effort, like the automatic
/// trigger). A `202` means "summary started", not "summary ready"; the result
/// arrives later as a `ConversationSummary` event over the structured-view WS.
/// Bypasses the `conversation_summary` setting and the delta threshold: an
/// explicit request always runs if the session is eligible. See #2808.
pub async fn summarize_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // CityHall: only act on structured sessions this mode created; refuse a
    // non-structured (or unknown) target so a locked-down client cannot
    // respawn/destroy/edit an enumerated plain session. See #7.
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    if let Some(resp) = crate::server::api::read_only_block(&state) {
        return resp;
    }

    let Some((profile, tool, command, sandboxed, structured)) = ({
        let instances = state.instances.read().await;
        instances.iter().find(|i| i.id == id).map(|i| {
            (
                i.source_profile.clone(),
                i.tool.clone(),
                i.command.clone(),
                i.is_sandboxed(),
                i.is_structured(),
            )
        })
    }) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "message": "Session not found" })),
        )
            .into_response();
    };

    let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
    if let Err(reason) = crate::session::conversation_summary::resolve_summary_agent(
        structured,
        &tool,
        &config.session.smart_rename_agent,
        sandboxed,
        &command,
        &config.session,
    ) {
        use crate::session::smart_rename::SkipReason;
        let (status, message) = match reason {
            SkipReason::NotStructured => (
                StatusCode::BAD_REQUEST,
                "Session is not a structured-view session",
            ),
            SkipReason::Sandboxed => (
                StatusCode::CONFLICT,
                "Conversation summary is not available for sandboxed sessions",
            ),
            SkipReason::NoOneshot => (
                StatusCode::CONFLICT,
                "The summary agent has no one-shot mode",
            ),
            SkipReason::CommandOverridden => (
                StatusCode::CONFLICT,
                "The summary agent's command is overridden",
            ),
            // resolve_summary_agent never returns the rename-only reasons.
            SkipReason::NameNotDefault
            | SkipReason::Disabled
            | SkipReason::SandboxRenameAgentMismatch => (
                StatusCode::CONFLICT,
                "Conversation summary is unavailable for this session",
            ),
        };
        return (status, Json(serde_json::json!({ "message": message }))).into_response();
    }

    tracing::info!(target: "session.lifecycle", session = %id, "summary requested");
    state.runtime.work.spawn(
        "server.conversation_summary",
        crate::server::conversation_summary::try_conversation_summary(
            state.clone(),
            id,
            crate::server::conversation_summary::SummaryTrigger::Manual,
        ),
    );
    StatusCode::ACCEPTED.into_response()
}

#[derive(Debug, thiserror::Error)]
pub(in crate::server::api) enum LifecycleTargetError {
    #[error("session not found")]
    Missing,
    #[error("session is not writable in CityHall mode")]
    CityHall,
    #[error("session lifecycle is busy or superseded")]
    Busy,
    #[error("session is not in structured view")]
    NotStructured,
    #[error("the selected Terminal session changed")]
    TerminalTargetStale,
    /// A requested account swap that would not keep the conversation.
    #[error("{0}")]
    AccountSwapRefused(String),
    /// A sandboxed restart onto an agent that only runs on the host.
    #[error("{0}")]
    HostOnlyRefused(String),
    /// The same refusal, found after a structured worker was stopped.
    #[error("{0}")]
    HostOnlyRefusedAfterStop(String),
    /// An archived or trashed session refuses to launch or resume (#4116).
    #[error(transparent)]
    Blocked(#[from] crate::session::StartBlocked),
    #[error(transparent)]
    SandboxCleanup(#[from] crate::session::SandboxCleanupBlocked),
}

pub(crate) fn lifecycle_rejection(
    state: &AppState,
    error: &anyhow::Error,
) -> Option<axum::response::Response> {
    if let Some(&busy) = error.downcast_ref::<super::restart_all::TargetBusy>() {
        let mut response = crate::server::api::api_error_with_code_header(
            ApiErrorCode::LifecycleLocked,
            busy.to_string(),
        );
        response.extensions_mut().insert(busy);
        return Some(response);
    }
    match error.downcast_ref::<LifecycleTargetError>() {
        Some(LifecycleTargetError::Missing) => {
            return Some(if state.cityhall_mode {
                crate::server::api::cityhall_response()
            } else {
                crate::server::api::session_not_found()
            })
        }
        Some(LifecycleTargetError::CityHall) => {
            return Some(crate::server::api::cityhall_response())
        }
        Some(LifecycleTargetError::NotStructured) => {
            return Some(api_error(
                StatusCode::CONFLICT,
                "not_structured",
                "Switch the session to structured view before stopping an ACP worker",
            ))
        }
        Some(LifecycleTargetError::TerminalTargetStale) => {
            return Some(crate::server::api::api_error_with_code_header(
                ApiErrorCode::StaleTarget,
                "The selected Terminal session changed",
            ))
        }
        Some(LifecycleTargetError::AccountSwapRefused(message)) => {
            return Some(crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::AccountSwapUnavailable,
                message.clone(),
            ))
        }
        Some(LifecycleTargetError::HostOnlyRefused(message)) => {
            return Some(crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::HostOnlyAgentInSandbox,
                message.clone(),
            ))
        }
        Some(LifecycleTargetError::HostOnlyRefusedAfterStop(message)) => {
            return Some(crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::HostOnlyAgentWorkerStopped,
                message.clone(),
            ))
        }
        _ => {}
    }
    if let Some(blocked) = error
        .downcast_ref::<LifecycleTargetError>()
        .and_then(|error| match error {
            LifecycleTargetError::Blocked(blocked) => Some(*blocked),
            _ => None,
        })
        .or_else(|| {
            error
                .downcast_ref::<crate::session::StartBlocked>()
                .copied()
        })
    {
        return Some(crate::server::api::start_blocked_response(blocked));
    }
    let cleanup = error
        .downcast_ref::<crate::session::SandboxCleanupBlocked>()
        .or_else(|| match error.downcast_ref::<LifecycleTargetError>() {
            Some(LifecycleTargetError::SandboxCleanup(blocked)) => Some(blocked),
            _ => None,
        })
        .or_else(
            || match error.downcast_ref::<crate::session::LifecycleReservationError>() {
                Some(crate::session::LifecycleReservationError::SandboxCleanupBlocked(blocked)) => {
                    Some(blocked)
                }
                _ => None,
            },
        );
    if let Some(blocked) = cleanup {
        return Some(crate::server::api::api_error_with_code_header(
            blocked.code(),
            blocked.to_string(),
        ));
    }
    if let Some(required) = error.downcast_ref().or_else(|| {
        match error.downcast_ref::<crate::acp::supervisor::SupervisorError>() {
            Some(crate::acp::supervisor::SupervisorError::SandboxRequired(required)) => {
                Some(required)
            }
            _ => None,
        }
    }) {
        return Some(crate::server::api::sandbox_required_response(required));
    }
    if let Some(login) = error.downcast_ref::<crate::session::SandboxLoginRequired>() {
        return Some(crate::server::api::sandbox_login_required_response(login));
    }
    if let Some(unsupported) = error.downcast_ref::<crate::session::SandboxLoginUnsupported>() {
        return Some(crate::server::api::sandbox_login_unsupported_response(
            unsupported,
        ));
    }
    if let Some(hook) = error.downcast_ref::<crate::session::BeforeStartHookError>() {
        return Some(crate::server::api::before_start_hook_failed_response(hook));
    }
    // A row a peer purged between the memory check and this write: the caller
    // is talking to a session that no longer exists, not to a busy one.
    if error.is::<crate::session::SessionGone>() {
        return Some(crate::server::api::session_not_found());
    }
    if error.is::<crate::session::PaneNotRunning>() {
        return Some(crate::server::api::api_error_with_code_header(
            ApiErrorCode::SessionNotRunning,
            error.to_string(),
        ));
    }
    if let Some(refused) = error.downcast_ref::<crate::server::pane::ShellDuringSwitch>() {
        return Some(crate::server::api::api_error_with_code_header(
            ApiErrorCode::LifecycleLocked,
            refused.to_string(),
        ));
    }
    let (code, operation, message) = match error
        .downcast_ref::<crate::session::LifecycleReservationError>()
    {
        Some(crate::session::LifecycleReservationError::Busy(LifecycleOperation::Trash)) => (
            "trash_incomplete",
            Some(LifecycleOperation::Trash),
            "Trash is in progress or unfinished; if interrupted, retry Trash before another lifecycle action".to_owned(),
        ),
        Some(crate::session::LifecycleReservationError::Busy(operation)) => (
            "lifecycle_busy",
            Some(*operation),
            format!(
                "Session is busy with {}; nothing changed, retry when it finishes",
                serde_json::json!(operation)
                    .as_str()
                    .unwrap_or("another operation")
            ),
        ),
        Some(crate::session::LifecycleReservationError::Superseded) => (
            "lifecycle_superseded",
            None,
            "Session changed after it was selected; refresh and check before retrying".to_owned(),
        ),
        _ if matches!(
            error.downcast_ref::<LifecycleTargetError>(),
            Some(LifecycleTargetError::Busy)
        ) =>
        {
            (
                "lifecycle_busy",
                None,
                "Session lifecycle is busy".to_owned(),
            )
        }
        _ => return None,
    };
    let header = match code {
        "lifecycle_superseded" => crate::daemon::ApiErrorCode::LifecycleSuperseded.header(),
        "trash_incomplete" => crate::daemon::ApiErrorCode::TrashIncomplete.header(),
        _ => crate::daemon::ApiErrorCode::LifecycleLocked.header(),
    };
    Some(
        (
            StatusCode::CONFLICT,
            header,
            Json(serde_json::json!({"error": code, "operation": operation, "message": message})),
        )
            .into_response(),
    )
}

async fn adopt_lifecycle_commit<R>(
    state: &Arc<AppState>,
    profile: String,
    id: &str,
    result: anyhow::Result<(R, Vec<Instance>, Vec<crate::session::Group>)>,
    reload: &tokio::sync::OwnedRwLockWriteGuard<()>,
    publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
) -> Result<R, axum::response::Response> {
    if let Err(error) = &result {
        if let Some(response) = lifecycle_rejection(state, error) {
            return Err(response);
        }
    }
    let result = result.map_err(|error| {
        tracing::warn!(target: "http.api.sessions", session = %id, "lifecycle commit failed: {error}");
    });
    super::update::adopt_profile_update(
        state,
        profile,
        result,
        |row_id| row_id == id,
        reload,
        publication,
    )
    .await
}

fn structured_lifecycle_error(state: &AppState, error: anyhow::Error) -> axum::response::Response {
    if error.is::<crate::session::SessionCommitApplied>() {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "outcome_unconfirmed",
            "The change committed, but runtime publication is unconfirmed. Check canonical state before retrying.",
        );
    }
    if let Some(response) = lifecycle_rejection(state, &error) {
        return response;
    }
    tracing::warn!(target: "http.api.sessions", %error, "structured lifecycle failed");
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

pub(crate) fn reserve_structured_user_stop(row: &mut Instance) -> anyhow::Result<u64> {
    if !row.is_structured() {
        return Err(LifecycleTargetError::NotStructured.into());
    }
    if row.status == Status::Deleting || row.terminal_handoff.is_some() {
        return Err(LifecycleTargetError::Busy.into());
    }
    row.require_sandbox_cleanup_resolved()?;
    // Stop supersedes an unpublished launch and an older stop, not unrelated work.
    if let Some((operation, generation)) = row
        .lifecycle_reservation
        .as_ref()
        .map(|reservation| (reservation.op, reservation.generation))
    {
        if matches!(
            operation,
            LifecycleOperation::Launch | LifecycleOperation::Stop
        ) {
            row.release_lifecycle_reservation_if_owned(operation, generation);
        }
    }
    let generation = row.try_acquire_lifecycle_reservation(
        LifecycleOperation::Stop,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    // Even a row already presented as Stopped can own a live or pending worker.
    row.status = Status::Stopped;
    row.mark_idle_dormant();
    Ok(generation)
}

pub(crate) enum StructuredStopTarget {
    Session {
        turn: Option<crate::acp::acp_client::TurnProbe>,
        highest_seq: Option<u64>,
    },
    Worker {
        runner: crate::acp::runner_lifecycle::RunnerIdentity,
        term_grace: std::time::Duration,
        worker_only: bool,
        storage: crate::session::Storage,
        profile_retention: crate::server::state::WorkerProfileRetention,
    },
}

#[cfg(test)]
impl StructuredStopTarget {
    const SESSION: Self = Self::Session {
        turn: None,
        highest_seq: None,
    };
}

pub(crate) fn worker_stop_refused(message: impl Into<String>) -> axum::response::Response {
    crate::server::api::api_error_with_code_header(ApiErrorCode::StaleTarget, message)
}

struct StructuredStopCommit {
    native: crate::server::session_store::NativeSessionStore,
    generation: u64,
    target: crate::acp::supervisor::RetirementTarget,
    publication: anyhow::Result<()>,
    worker_fence: Option<ExactWorkerStopFence>,
    worker_only: bool,
    cancelled_before_guest_creation: bool,
}

struct ExactWorkerStopFence {
    _claim: crate::server::acp_reconciler::WorkerRetirementClaim,
    _profile: crate::server::state::WorkerProfileRetention,
}

/// A conditional stop's turn ended before the worker was captured.
#[derive(Debug)]
struct StaleStopTarget;

impl std::fmt::Display for StaleStopTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the turn a conditional stop named is no longer running")
    }
}

impl std::error::Error for StaleStopTarget {}

#[cfg(test)]
thread_local! {
    static BEFORE_CONDITIONAL_STOP_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// The turn is still live and runs on the worker of epoch `lease_epoch`.
fn turn_is_owned(turn: &crate::acp::acp_client::TurnProbe, lease_epoch: Option<u64>) -> bool {
    turn.is_live() && lease_epoch == Some(turn.generation())
}

/// `turn` is the claimed turn of a conditional stop, rechecked where the worker
/// is captured so a turn that ended since the claim is not stopped.
fn commit_structured_user_stop(
    state: Arc<AppState>,
    profile: &str,
    id: &str,
    selected: StructuredStopTarget,
) -> anyhow::Result<StructuredStopCommit> {
    use crate::server::session_store::NativeSessionStore;
    use crate::session::SessionStore;
    let worker_only = matches!(
        selected,
        StructuredStopTarget::Worker {
            worker_only: true,
            ..
        }
    );
    let (native, worker, turn, highest_seq) = match selected {
        StructuredStopTarget::Session { turn, highest_seq } => (
            NativeSessionStore::open(state.clone(), profile, Some(id.to_owned()))?,
            None,
            turn,
            highest_seq,
        ),
        StructuredStopTarget::Worker {
            runner,
            term_grace,
            storage,
            profile_retention,
            ..
        } => (
            NativeSessionStore::from_bound_storage(state.clone(), storage, id.to_owned())?,
            Some((runner, term_grace, profile_retention)),
            None,
            None,
        ),
    };
    let _title = crate::session::acquire_session_title_lock(id)?;
    if worker.is_some() {
        native
            .storage()
            .verify_bound_profile()
            .map_err(|_| crate::session::SessionGone)?;
    }
    let _lifecycle = native.storage().acquire_instance_lifecycle_lock(id)?;
    // Capture after the birth flock: a child born before this fence is ours to settle.
    let exact = worker.is_some();
    let (target, worker_fence) = if let Some((runner, term_grace, profile_retention)) = worker {
        native
            .storage()
            .verify_bound_profile()
            .map_err(|_| crate::session::SessionGone)?;
        // The orphan sweep can see the Stopped row before the supervisor takes ownership.
        let claim =
            crate::server::acp_reconciler::WorkerRetirementClaim::try_acquire(&state, id, runner)
                .ok_or(LifecycleTargetError::Busy)?;
        let target = state
            .acp_supervisor
            .capture_worker_retirement(id, profile, runner, term_grace)?;
        let fence = ExactWorkerStopFence {
            _claim: claim,
            _profile: profile_retention,
        };
        (target, Some(fence))
    } else {
        let target = state.acp_supervisor.capture_retirement(id)?;
        let epoch = target
            .lease
            .as_ref()
            .map(crate::acp::runner_lifecycle::Lease::epoch);
        if turn.is_some_and(|turn| !turn_is_owned(&turn, epoch)) {
            return Err(StaleStopTarget.into());
        }
        (target, None)
    };
    let mut generation = None;
    let mut cancelling_create = false;
    let mut cancelled_before_guest_creation = false;
    let mut mutation = |rows: &mut Vec<Instance>, _: &mut Vec<crate::session::Group>| {
        #[cfg(test)]
        if highest_seq.is_some() {
            BEFORE_CONDITIONAL_STOP_WRITE.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
        }
        let mut matching = rows.iter_mut().filter(|row| row.id == id);
        let row = matching.next().ok_or(crate::session::SessionGone)?;
        if exact && matching.next().is_some() {
            return Err(crate::acp::supervisor::SupervisorError::Superseded(id.into()).into());
        }
        cancelling_create = !exact
            && row.status == Status::Creating
            && row.lifecycle_reservation_is_owned(
                LifecycleOperation::Launch,
                row.lifecycle_generation,
            );
        cancelled_before_guest_creation =
            cancelling_create && row.can_cancel_initial_sandbox_preparation(native.storage());
        generation = Some(reserve_structured_user_stop(row)?);
        if !worker_only
            && row
                .pending_initial_turn
                .as_ref()
                .is_some_and(crate::session::PendingInitialTurn::is_acp_restart_continuation)
        {
            row.pending_initial_turn = None;
        }
        Ok(())
    };
    let result = match highest_seq {
        Some(boundary) => native.commit_stop_if_highest_seq(id, boundary, &mut mutation),
        None => (&native as &dyn SessionStore).commit(&mut mutation),
    };
    let publication = match result {
        Ok(()) => Ok(()),
        Err(error) if error.is::<crate::session::SessionCommitApplied>() => Err(error),
        Err(error) => return Err(error),
    };
    let generation = generation.ok_or_else(|| anyhow::anyhow!("stop commit has no generation"))?;
    if cancelling_create {
        // The Stop is durable. Cancel before the hook spawn gate can take the flock back,
        // whether this was a pre-guest pull or a Create with a recorded guest to stop.
        state.session_service.cancel_creation(id);
    }
    // Both flocks drop here, before a late constructor's admission or cleanup.
    Ok(StructuredStopCommit {
        native,
        generation,
        target,
        publication,
        worker_fence,
        worker_only,
        cancelled_before_guest_creation,
    })
}

async fn finish_structured_user_stop(
    state: &Arc<AppState>,
    id: &str,
    committed: StructuredStopCommit,
    initiator: Option<String>,
) -> Result<(), axum::response::Response> {
    let StructuredStopCommit {
        native,
        generation,
        target,
        publication,
        worker_fence,
        worker_only,
        cancelled_before_guest_creation,
    } = committed;
    let deadline = std::time::Duration::from_secs(5);
    let retirement = if worker_only {
        state
            .acp_supervisor
            .retire_captured_and_wait(id, &target, deadline, true)
            .await
    } else {
        state
            .acp_supervisor
            .shutdown_captured_and_wait_with_initiator(id, &target, deadline, initiator)
            .await
    };
    if let Err(error) = retirement {
        tracing::warn!(target: "http.api.sessions", session = %id, %error, "structured stop retirement unproven");
        let message = "The original structured worker is still stopping";
        if let Some(fence) = worker_fence {
            if let Err(error) = publication {
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "pending Worker stop could not be published");
            }
            let pending = state.clone();
            let id = id.to_owned();
            // The reaper owns teardown. Reacquire Session locks only to finalize a proven stop.
            state.runtime.work.spawn("acp.exact_stop_settlement", async move {
                    let _fence = fence;
                    let admission = async {
                        target.wait_for_exact_settlement().await;
                        let submission = pending.session_service.prompt_submission_for_session(&id).await?;
                        let instance = pending.instance_lock(&id).await.lock_owned().await;
                        Some((submission, instance))
                    };
                    let Some((_submission, _instance)) = (tokio::select! {
                        biased;
                        _ = pending.shutdown.cancelled() => None,
                        guards = admission => guards,
                    }) else {
                        return;
                    };
                    match release_structured_stop(
                        native, id.clone(), generation, worker_only, false,
                    ).await {
                        Ok(sandbox_error) => {
                            clear_structured_stop_revival(&pending, &id, generation).await;
                            if sandbox_error.is_some() {
                                tracing::warn!(target: "containers.runtime", session = %id, "settled Worker stop could not confirm sandbox stop");
                            }
                        }
                        Err(error) => tracing::warn!(target: "http.api.sessions", session = %id, %error, "settled Worker stop could not release its reservation"),
                    }
            });
            return Err(crate::server::api::api_error_with_code_header(
                ApiErrorCode::AcpWorkerRetirementPending,
                message,
            ));
        }
        publication.map_err(|error| structured_lifecycle_error(state, error))?;
        return Err(api_error(StatusCode::CONFLICT, "teardown_pending", message));
    }
    let released = release_structured_stop(
        native,
        id.to_owned(),
        generation,
        worker_only,
        cancelled_before_guest_creation,
    )
    .await;
    publication.map_err(|error| structured_lifecycle_error(state, error))?;
    let sandbox_error = released.map_err(|error| structured_lifecycle_error(state, error))?;
    clear_structured_stop_revival(state, id, generation).await;
    if let Some(status) = sandbox_error {
        return Err(sandbox_cleanup_response(status));
    }
    Ok(())
}

async fn release_structured_stop(
    native: crate::server::session_store::NativeSessionStore,
    id: String,
    generation: u64,
    worker_only: bool,
    cancelled_before_guest_creation: bool,
) -> anyhow::Result<Option<crate::daemon::SandboxCleanupStatus>> {
    use crate::session::SessionStore;
    tokio::task::spawn_blocking(move || {
        let lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
        native.storage().verify_bound_profile()?;
        let mut stopped = None;
        native.settle_lifecycle_row_locked(&id, &lifecycle, |row| {
            if row.lifecycle_reservation_is_owned(LifecycleOperation::Stop, generation) {
                if !worker_only && row.is_sandboxed() && !cancelled_before_guest_creation {
                    row.sandbox_cleanup = Some(crate::session::SandboxCleanupRecord::for_stop(row));
                }
                row.release_lifecycle_reservation_if_owned(LifecycleOperation::Stop, generation);
                stopped = Some(row.clone());
            }
            Ok(false)
        })?;
        let Some(row) = stopped else {
            return Ok(None);
        };
        crate::hooks::cleanup_hook_status_dir(&id);
        let Some(record) = row.sandbox_cleanup.as_ref().filter(|_| !worker_only) else {
            return Ok(None);
        };
        let result = if let Some(pin) = record.retry_pin(&row) {
            pin.retry_stop()
        } else {
            crate::session::worktree_edit::stop_pinned_sandbox_container(&row)
        };
        if let Err(error) = result {
            return cleanup_failure(&native, &id, &lifecycle, &row, record, error).map(Some);
        }
        settle_sandbox_cleanup(&native, &id, record, lifecycle)?;
        Ok(None)
    })
    .await?
}

fn sandbox_cleanup_response(
    status: crate::daemon::SandboxCleanupStatus,
) -> axum::response::Response {
    use crate::daemon::SandboxCleanupStatus;
    let (code, message) = match status {
        SandboxCleanupStatus::Retryable => (ApiErrorCode::SandboxCleanupPending,
            "The session is stopped. AoE could not confirm the sandbox container stopped. Choose Retry sandbox cleanup before starting again."),
        SandboxCleanupStatus::Manual => (ApiErrorCode::SandboxCleanupRecoveryRequired,
            "The session is stopped. AoE cannot safely find its sandbox container. Check the original runtime and container for manual recovery before starting again."),
    };
    crate::server::api::api_error_with_code_header(code, message)
}

fn cleanup_failure(
    native: &crate::server::session_store::NativeSessionStore,
    id: &str,
    lifecycle: &crate::session::StorageFlock,
    row: &Instance,
    record: &crate::session::SandboxCleanupRecord,
    error: anyhow::Error,
) -> anyhow::Result<crate::daemon::SandboxCleanupStatus> {
    use crate::daemon::SandboxCleanupStatus;
    tracing::warn!(target: "containers.runtime", session = %id, %error, "sandbox stop could not be confirmed");
    let status = record.projection(row).status;
    if status == SandboxCleanupStatus::Retryable
        && error
            .downcast_ref::<crate::session::SandboxCleanupBlocked>()
            .is_some_and(|blocked| blocked.code() == ApiErrorCode::SandboxCleanupRecoveryRequired)
    {
        native.settle_lifecycle_row_locked(id, lifecycle, |row| {
            let current = row
                .sandbox_cleanup
                .as_mut()
                .filter(|current| *current == record)
                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
            current.require_manual_recovery();
            Ok(false)
        })?;
        return Ok(SandboxCleanupStatus::Manual);
    }
    Ok(status)
}

fn settle_sandbox_cleanup(
    native: &crate::server::session_store::NativeSessionStore,
    id: &str,
    expected: &crate::session::SandboxCleanupRecord,
    lifecycle: crate::session::StorageFlock,
) -> anyhow::Result<()> {
    native.settle_lifecycle_row_locked(id, &lifecycle, |row| {
        anyhow::ensure!(
            row.sandbox_cleanup.as_ref() == Some(expected),
            crate::session::LifecycleReservationError::Superseded
        );
        row.sandbox_cleanup = None;
        Ok(false)
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySandboxCleanupBody {
    attempt_id: String,
}

pub async fn retry_sandbox_cleanup(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<RetrySandboxCleanupBody>,
) -> axum::response::Response {
    use crate::server::session_store::NativeSessionStore;
    use crate::session::SessionStore;
    if let Some(response) = crate::server::api::read_only_block(&state) {
        return response;
    }
    let retry_state = state.clone();
    let session_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Handle::current();
        let _namespace = runtime.block_on(retry_state.profile_namespace.read());
        let _submission = runtime
            .block_on(
                retry_state
                    .session_service
                    .prompt_submission_for_session(&id),
            )
            .ok_or(crate::session::SessionGone)?;
        let instance = runtime.block_on(retry_state.instance_lock(&id));
        let _guard = runtime.block_on(instance.lock());
        let profile = runtime
            .block_on(crate::server::api::find_instance(&retry_state, &id))
            .ok_or(crate::session::SessionGone)?
            .source_profile;
        let native = NativeSessionStore::open(retry_state.clone(), &profile, Some(id.clone()))?;
        let lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
        native.storage().verify_bound_profile()?;
        let rows = native.load()?;
        let mut matching = rows.iter().filter(|row| row.id == id);
        let row = matching.next().ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            matching.next().is_none(),
            crate::session::LifecycleReservationError::Superseded
        );
        anyhow::ensure!(
            !retry_state.cityhall_mode || row.is_structured(),
            LifecycleTargetError::CityHall
        );
        let record = row
            .sandbox_cleanup
            .as_ref()
            .filter(|record| record.matches_request(row, &body.attempt_id))
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            !row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()),
            LifecycleTargetError::Busy
        );
        let Some(pin) = record.retry_pin(row) else {
            return Ok(Some(crate::daemon::SandboxCleanupStatus::Manual));
        };
        if let Err(error) = pin.retry_stop() {
            return cleanup_failure(&native, &id, &lifecycle, row, record, error).map(Some);
        }
        settle_sandbox_cleanup(&native, &id, record, lifecycle)?;
        Ok(None)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|outcome| outcome);
    match result {
        Ok(None) => {
            crate::server::runtime::published_session_response(&state, &session_id, |_| {
                StatusCode::NO_CONTENT.into_response()
            })
            .await
        }
        Ok(Some(status)) => sandbox_cleanup_response(status),
        Err(error) => structured_lifecycle_error(&state, error),
    }
}

async fn clear_structured_stop_revival(state: &AppState, id: &str, generation: u64) {
    let _publication = state.publication.write().await;
    if let Some(row) = state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|row| row.id == id && row.lifecycle_generation == generation)
    {
        row.plugin_revival_pending = false;
    }
}

/// The caller retains submission and instance exclusion for the request.
pub(crate) async fn stop_structured_with_commit(
    state: &Arc<AppState>,
    profile: String,
    id: &str,
    selected: StructuredStopTarget,
    initiator: Option<String>,
) -> Result<(), axum::response::Response> {
    let worker_state = state.clone();
    let stop_id = id.to_owned();
    let exact = matches!(selected, StructuredStopTarget::Worker { .. });
    let committed = tokio::task::spawn_blocking(move || {
        commit_structured_user_stop(worker_state, &profile, &stop_id, selected)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let committed = match committed {
        Ok(committed) => committed,
        Err(error)
            if error.is::<StaleStopTarget>()
                || error.is::<crate::server::session_store::StopHistoryAdvanced>() =>
        {
            return Err(crate::server::api::acp::stale_target_response(state, id).await)
        }
        Err(error)
            if exact
                && (error.is::<crate::session::SessionGone>()
                    || error.is::<crate::acp::supervisor::SupervisorError>()) =>
        {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "exact worker stop refused");
            return Err(worker_stop_refused(
                "The selected worker changed or its Session could not be verified; nothing changed",
            ));
        }
        Err(error) => return Err(structured_lifecycle_error(state, error)),
    };
    finish_structured_user_stop(state, id, committed, initiator).await
}

/// A stop the restart reservation consumes, so any refusal before it keeps the stop.
struct PendingResume {
    observed_stop: Option<crate::process::worker_registry::StopIntent>,
}

/// Explicit resume consumes only the stop observed before original retirement.
pub(crate) async fn resume_structured_stop(
    state: &Arc<AppState>,
    expected: Instance,
) -> Result<Instance, axum::response::Response> {
    try_resume_structured_stop(state, expected)
        .await
        .map_err(|refused| refused.into_response(state))
}

/// [`resume_structured_stop`] for a caller with its own words for a refusal.
pub(in crate::server::api) async fn try_resume_structured_stop(
    state: &Arc<AppState>,
    expected: Instance,
) -> Result<Instance, ResumeRefused> {
    begin_structured_resume(state, expected, None)
        .await
        .map(|(row, _)| row)
}

pub(in crate::server::api) enum ResumeRefused {
    StillStopping(crate::acp::supervisor::SupervisorError),
    Failed(anyhow::Error),
}

impl ResumeRefused {
    fn into_response(self, state: &AppState) -> axum::response::Response {
        match self {
            Self::StillStopping(_) => api_error(
                StatusCode::CONFLICT,
                "teardown_pending",
                "The original structured worker is still stopping",
            ),
            Self::Failed(error) => structured_lifecycle_error(state, error),
        }
    }
}

/// With `restart`, the stop is left for the restart reservation to consume.
async fn begin_structured_resume(
    state: &Arc<AppState>,
    expected: Instance,
    restart: Option<Arc<crate::daemon::RestartSessionBody>>,
) -> Result<(Instance, Option<PendingResume>), ResumeRefused> {
    use crate::process::worker_registry::{self, ResumeAuthority};
    use crate::session::SessionStore;
    expected
        .require_sandbox_cleanup_resolved()
        .map_err(|error| ResumeRefused::Failed(error.into()))?;
    if expected.status != Status::Stopped && !expected.is_idle_dormant() {
        return Ok((expected, None));
    }
    let probe_state = state.clone();
    let probe_profile = expected.source_profile.clone();
    let probe_id = expected.id.clone();
    let probe_restart = restart.clone();
    let expected_generation = expected.lifecycle_generation;
    let (native, observed_stop) = tokio::task::spawn_blocking(move || {
        let native = crate::server::session_store::NativeSessionStore::open(
            probe_state,
            &probe_profile,
            Some(probe_id.clone()),
        )?;
        let _lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&probe_id)?;
        let row = native
            .load()?
            .into_iter()
            .find(|row| row.id == probe_id)
            .ok_or(crate::session::SessionGone)?;
        row.ensure_startable()?;
        row.require_sandbox_cleanup_resolved()?;
        crate::session::config::enforce_sandbox(row.is_sandboxed())?;
        // Before the stop is consumed: the early check ran on an unlocked row.
        if let Some(body) = &probe_restart {
            resume_host_only_check(&row, body)?;
        }
        anyhow::ensure!(row.is_structured(), LifecycleTargetError::NotStructured);
        if row.terminal_handoff.is_some()
            || matches!(row.status, Status::Creating | Status::Deleting)
            || (row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
                && !row
                    .lifecycle_reservation_is_owned(LifecycleOperation::Stop, expected_generation))
        {
            return Err(LifecycleTargetError::Busy.into());
        }
        anyhow::ensure!(
            row.lifecycle_generation == expected_generation,
            crate::session::LifecycleReservationError::Superseded
        );
        let observed_stop = worker_registry::stop_intent(&probe_id)?;
        Ok::<_, anyhow::Error>((native, observed_stop))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(ResumeRefused::Failed)?;
    let target = state
        .acp_supervisor
        .capture_retirement(&expected.id)
        .map_err(|error| ResumeRefused::Failed(error.into()))?;
    state.acp_supervisor.retire_captured_and_wait(
        &expected.id,
        &target,
        std::time::Duration::from_secs(5),
        false,
    ).await.map_err(|error| {
        tracing::warn!(target: "http.api.sessions", session = %expected.id, %error, "resume requires original retirement");
        ResumeRefused::StillStopping(error)
    })?;
    #[cfg(test)]
    launch_hook_gate::pause(&expected.id, launch_hook_gate::Stage::AfterResumeRetirement).await;
    if restart.is_some() {
        return Ok((expected, Some(PendingResume { observed_stop })));
    }
    tokio::task::spawn_blocking(move || {
        let _title = crate::session::acquire_session_title_lock(&expected.id)?;
        let _lifecycle = native
            .storage()
            .acquire_instance_lifecycle_lock(&expected.id)?;
        (&native as &dyn SessionStore).update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == expected.id)
                .ok_or(crate::session::SessionGone)?;
            row.ensure_startable()?;
            row.require_sandbox_cleanup_resolved()?;
            anyhow::ensure!(row.is_structured(), LifecycleTargetError::NotStructured);
            anyhow::ensure!(
                row.lifecycle_generation == expected.lifecycle_generation,
                crate::session::LifecycleReservationError::Superseded
            );
            // Retirement above, plus exact row/token comparison, excludes newer stops.
            worker_registry::admit_resume(&expected.id, ResumeAuthority::Explicit, &observed_stop)?;
            row.resume_structured_after_retirement(expected.lifecycle_generation)?;
            Ok((row.clone(), None))
        })
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(ResumeRefused::Failed)
}

/// Refuses a host-only destination before a resume changes anything.
fn resume_host_only_check(
    row: &Instance,
    body: &crate::daemon::RestartSessionBody,
) -> Result<(), LifecycleTargetError> {
    match host_only_refusal(row, body) {
        Some(message) => Err(LifecycleTargetError::HostOnlyRefused(format!(
            "{message} Nothing changed."
        ))),
        None => Ok(()),
    }
}

// The caller retains namespace, submission, and instance exclusion.
async fn stop_with_commit(
    state: &Arc<AppState>,
    profile: String,
    id: &str,
    turn: Option<crate::acp::acp_client::TurnProbe>,
    expected: Option<StopTerminalBody>,
    initiator: Option<String>,
    highest_seq: Option<u64>,
) -> Result<StopTerminalOutcome, axum::response::Response> {
    if expected.is_none()
        && state
            .instances
            .read()
            .await
            .iter()
            .any(|row| row.id == id && row.is_structured())
    {
        return stop_structured_with_commit(
            state,
            profile,
            id,
            StructuredStopTarget::Session { turn, highest_seq },
            initiator,
        )
        .await
        .map(|()| StopTerminalOutcome::Stopped);
    }
    let stop_profile = profile.clone();
    let stop_id = id.to_owned();
    let file_watch = state.file_watch.clone();
    let opened = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let storage = Storage::open(&stop_profile, file_watch)?;
        let title = crate::session::acquire_session_title_lock(&stop_id)?;
        let lifecycle = storage.acquire_instance_lifecycle_lock(&stop_id)?;
        Ok((storage, title, lifecycle))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let reload = state.session_service.disk_reload_guard().await;
    let (storage, title, lifecycle) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            let publication = state.publication.write().await;
            return adopt_lifecycle_commit(state, profile, id, Err(error), &reload, &publication)
                .await;
        }
    };
    let prepared = tokio::task::spawn_blocking(move || {
        let transition = storage.acquire_write_transition();
        (storage, title, lifecycle, reload, transition)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    let (storage, title, lifecycle, reload, transition) = prepared;
    let transition = transition.map_err(|error| {
        tracing::warn!(target: "http.api.sessions", %error, "stop storage transition failed");
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    })?;

    let publication = state.publication.write().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let reserve_id = id.to_owned();
    let cityhall = state.cityhall_mode;
    let reserved = tokio::task::spawn_blocking(move || {
        let result = transition.update_with_snapshot(&storage, |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == reserve_id)
                .ok_or(if cityhall {
                    LifecycleTargetError::CityHall
                } else {
                    LifecycleTargetError::Missing
                })?;
            if cityhall && !row.is_structured() {
                return Err(LifecycleTargetError::CityHall.into());
            }
            if let Some(expected) = &expected {
                check_terminal_stop_target(row, storage.profile(), expected)?;
            }
            // A peer changed the view after the caller selected the terminal stop path.
            if row.is_structured() {
                return Err(LifecycleTargetError::Busy.into());
            }
            if matches!(row.status, Status::Creating | Status::Deleting) {
                return Err(LifecycleTargetError::Busy.into());
            }
            let generation = row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
            if row.status == Status::Stopped {
                row.release_lifecycle_reservation_if_owned(LifecycleOperation::Stop, generation);
                return Ok(None);
            }
            Ok(Some(generation))
        });
        (storage, lifecycle, reload, transition, result)
    })
    .await;
    let (storage, lifecycle, reload, transition, result) = match reserved {
        Ok(reserved) => reserved,
        Err(error) => {
            tracing::warn!(target: "http.api.sessions", %error, "stop reservation task failed");
            return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
    };
    let generation =
        adopt_lifecycle_commit(state, profile.clone(), id, result, &reload, &publication).await?;
    drop(publication);
    drop(transition);
    drop(reload);
    let Some(generation) = generation else {
        return Ok(StopTerminalOutcome::AlreadyStopped);
    };
    let instance = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .ok_or_else(crate::server::api::session_gone_after_persist)?;

    let storage = Arc::new(storage);
    let capture_storage = Arc::clone(&storage);
    let (effect, pi_update) = match tokio::task::spawn_blocking(move || {
        // Pi may publish during sandbox shutdown.
        let publication_store = (!instance.uses_pi_session_sidecar())
            .then_some(capture_storage.as_ref() as &dyn crate::session::SessionStore);
        let result = instance.stop_resources_locked(publication_store);
        let pi = if result.is_ok() {
            instance.read_pi_sidecar_update()
        } else {
            None
        };
        (result, pi)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => (Err(error.into()), None),
    };
    let stopped = effect.is_ok();
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let panes = match crate::tmux::batch_pane_metadata() {
            Ok(panes) => Some(panes),
            Err(error) => {
                tracing::warn!(target: "http.api.sessions", "post-stop pane observation failed: {error}");
                None
            }
        };
        Ok((storage, lifecycle, panes))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let reload = state.session_service.disk_reload_guard().await;
    let (storage, lifecycle, panes) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let publication = state.publication.write().await;
            return adopt_lifecycle_commit(state, profile, id, Err(error), &reload, &publication)
                .await;
        }
    };
    let (storage, lifecycle, panes, reload, transition) = tokio::task::spawn_blocking(move || {
        let transition = storage.acquire_write_transition()?;
        Ok::<_, anyhow::Error>((storage, lifecycle, panes, reload, transition))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
    let publication = state.publication.write().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let commit_id = id.to_owned();
    let finished = tokio::task::spawn_blocking(move || {
        let result = transition.update_with_snapshot(&storage, |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == commit_id)
                .ok_or(LifecycleTargetError::Missing)?;
            if !row.finish_lifecycle_status(
                LifecycleOperation::Stop,
                generation,
                if stopped {
                    Status::Stopped
                } else {
                    Status::Error
                },
            ) {
                return Err(LifecycleTargetError::Busy.into());
            }
            if let Some(pi) = pi_update {
                pi.apply(row);
            }
            if !stopped {
                row.last_error.set("Failed to stop session resources");
            }
            Ok(())
        });
        Ok::<_, anyhow::Error>(((storage, lifecycle, reload, transition), result))
    })
    .await;
    let (prepared, result) = match finished {
        Ok(Ok(finished)) => finished,
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api.sessions", %error, "stop finalization failed");
            return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        Err(error) => {
            tracing::warn!(target: "http.api.sessions", %error, "stop finalization task failed");
            return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
    };
    adopt_lifecycle_commit(state, profile, id, result, &prepared.2, &publication).await?;
    {
        let metadata = state.canonical_metadata.read().await;
        let mut rows = state.instances.write().await;
        let legacy_scope = crate::server::pane::legacy_tool_scope_for_panes(
            &rows,
            &metadata.raw_tool_names,
            panes.as_ref(),
        );
        let row = rows
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or_else(crate::server::api::session_gone_after_persist)?;
        let tools = metadata
            .auxiliary_tools
            .get(&row.source_profile)
            .map(Vec::as_slice)
            .unwrap_or_default();
        crate::server::pane::sample_panes(row, tools, panes.as_ref(), legacy_scope.as_ref(), None);
        // Direct stop bypasses the status-intent path that clears revival debt.
        row.plugin_revival_pending = false;
        state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    drop(publication);
    drop(prepared);
    drop(title);
    if let Err(error) = effect {
        tracing::warn!(target: "http.api.sessions", session = %id, "stop resources failed: {error}");
        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stop_failed",
            "Failed to stop session resources",
        ));
    }
    let cleanup_id = id.to_owned();
    tokio::task::spawn_blocking(move || crate::hooks::cleanup_hook_status_dir(&cleanup_id))
        .await.map_err(|error| {
            tracing::warn!(target: "http.api.sessions", session = %id, "stop cleanup failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;
    Ok(StopTerminalOutcome::Stopped)
}

fn check_terminal_stop_target(
    row: &Instance,
    profile: &str,
    expected: &StopTerminalBody,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !row.is_structured() && profile == expected.expected_profile,
        LifecycleTargetError::TerminalTargetStale
    );
    Ok(())
}

/// Optional JSON body of `POST /api/sessions/{id}/stop`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StopSessionBody {
    if_turn_seq: Option<u64>,
    if_highest_seq: Option<u64>,
    initiator: Option<String>,
}

impl StopSessionBody {
    fn from_body(body: &[u8]) -> Result<Self, axum::response::Response> {
        let parsed: Self = if body.iter().all(u8::is_ascii_whitespace) {
            Self::default()
        } else {
            serde_json::from_slice(body).map_err(|e| {
                crate::server::api::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    e.to_string(),
                )
            })?
        };
        if parsed.if_turn_seq.is_some() && parsed.if_highest_seq.is_some() {
            return Err(crate::server::api::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "if_turn_seq and if_highest_seq cannot both be set".to_string(),
            ));
        }
        if parsed
            .initiator
            .as_deref()
            .is_some_and(|initiator| initiator.trim().is_empty())
        {
            return Err(crate::server::api::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "initiator must not be empty".to_string(),
            ));
        }
        Ok(parsed)
    }
}

#[derive(Debug, serde::Serialize)]
struct StopSessionOutcome {
    stopped_at_seq: u64,
}

/// Stop resources while retaining the session record for resume. An optional
/// body `{"if_turn_seq": n}` stops only while the turn that began at event `n`
/// is still running; `{"if_highest_seq": n}` stops only while the session's
/// highest event sequence equals `n` (returning `outcome.stopped_at_seq`).
/// Otherwise either condition returns 409 `stale_target` and changes nothing.
pub async fn stop_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let request = match StopSessionBody::from_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    stop_session_request(state, id, request, None).await
}

pub async fn stop_terminal_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(expected): Json<StopTerminalBody>,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::read_only_block(&state)
        .or_else(|| crate::server::api::cityhall_block(&state))
    {
        return response;
    }
    if !headers.contains_key(crate::daemon::RUNTIME_EPOCH_HEADER) {
        return crate::server::api::api_error_with_code_header(
            ApiErrorCode::RuntimeEpochMismatch,
            "A runtime epoch is required to stop the selected Terminal session",
        );
    }
    stop_session_request(state, id, StopSessionBody::default(), Some(expected)).await
}

async fn stop_session_request(
    state: Arc<AppState>,
    id: String,
    request: StopSessionBody,
    expected: Option<StopTerminalBody>,
) -> axum::response::Response {
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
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
    let (profile, view) = {
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        if let Some(expected) = &expected {
            if let Err(error) = check_terminal_stop_target(row, &row.source_profile, expected) {
                return lifecycle_rejection(&state, &error).expect("known Terminal stop refusal");
            }
        }
        let view = if row.is_structured() {
            "structured"
        } else {
            "terminal"
        };
        (row.source_profile.clone(), view)
    };
    if request.if_highest_seq.is_some() && view != "structured" {
        return crate::server::api::api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "if_highest_seq requires a structured session",
        );
    }
    let outcome = match request.if_highest_seq {
        Some(boundary) => match state.acp_event_store.highest_seq_checked(&id) {
            Ok(highest)
                if highest == boundary && state.acp_supervisor.latest_seq(&id) <= boundary =>
            {
                Some(StopSessionOutcome {
                    stopped_at_seq: highest,
                })
            }
            Ok(_) => {
                return crate::server::api::acp::stale_target_response(&state, &id).await;
            }
            Err(error) => {
                tracing::warn!(
                    target: "http.api.sessions",
                    session = %id,
                    %error,
                    "stop history read failed"
                );
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
        None => None,
    };
    let stop_claim = match crate::server::api::acp::claim_turn_for_stop(
        &state,
        &id,
        request.if_turn_seq,
    )
    .await
    {
        Ok(claim) => claim,
        Err(response) => return response,
    };
    let guarded = expected.is_some();
    let terminal_outcome = match stop_with_commit(
        &state,
        profile.clone(),
        &id,
        stop_claim.probe(),
        expected,
        request.initiator,
        request.if_highest_seq,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    stop_claim.keep();
    tracing::info!(target: "session.stop", session = %id, %profile, view, "session stopped");
    drop(guard);
    drop(submission);
    drop(namespace);
    let outcome = if guarded {
        Some(serde_json::to_value(terminal_outcome).expect("serialize stop outcome"))
    } else {
        outcome.map(|outcome| serde_json::json!({"stopped_at_seq": outcome.stopped_at_seq}))
    };
    let response = crate::server::runtime::session_mutation_response(&state, &id, outcome).await;
    if guarded && response.status() == StatusCode::SERVICE_UNAVAILABLE {
        return crate::server::api::api_error_with_code_header(
            ApiErrorCode::OutcomeUnconfirmed,
            "Stop may have taken effect, but the final state is unconfirmed. Check canonical state before retrying.",
        );
    }
    response
}

/// Resume a session; structured workers restart through reconciliation.
pub async fn start_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    principal: Option<axum::Extension<crate::server::principal::Principal>>,
    body: Result<
        Option<Json<crate::daemon::StartSessionRequest>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> impl IntoResponse {
    let body = match body {
        Ok(Some(Json(request))) => {
            if let Some(profile) = request.expected_terminal_profile {
                if !headers.contains_key(crate::daemon::RUNTIME_EPOCH_HEADER) {
                    return crate::server::api::api_error_with_code_header(
                        ApiErrorCode::RuntimeEpochMismatch,
                        "An epoch is required for guarded Terminal start",
                    );
                }
                let guarded_start = GuardedStart {
                    profile,
                    import: None,
                    local_owner: crate::server::principal::authorize(
                        principal.as_deref(),
                        crate::server::principal::Capability::OwnerDiagnostics,
                    ),
                };
                return Box::pin(prepare_agent_session_inner(
                    state,
                    id,
                    Ok(Some(Json(request.start))),
                    Some(guarded_start),
                    AgentPreparation::Start,
                    None,
                    None,
                    RestartOrigin::Explicit,
                    None,
                    None,
                ))
                .await;
            }
            Some(Json(request.start))
        }
        Ok(None) => None,
        Err(rejection) => {
            // Lifecycle admission takes precedence over JSON rejection.
            return prepare_agent_session(state, id, Err(rejection), AgentPreparation::Start, None)
                .await;
        }
    };
    let asleep_generation = crate::server::api::find_instance(&state, &id)
        .await
        .filter(is_asleep)
        .map(|row| row.lifecycle_generation);
    if let Some(asleep_generation) = asleep_generation {
        if let Some((tool, generation)) = preferred_account_move(&state, &id)
            .await
            .filter(|(_, generation)| *generation == asleep_generation)
        {
            let size = body.as_ref().and_then(|Json(body)| body.size);
            let response = restart_on_account(
                state.clone(),
                id.clone(),
                tool.clone(),
                size,
                Some(generation),
            )
            .await;
            if preferred_move_settled(&response) {
                return response;
            }
            tracing::warn!(target: "http.api.sessions", session = %id, to = %tool, status = %response.status(), "could not move a starting session to its preferred account");
        }
    }
    prepare_agent_session(state, id, Ok(body), AgentPreparation::Start, None).await
}

/// `expected_generation` makes the restart stand down when another lifecycle operation moved
/// the session on since it was observed.
async fn restart_on_account(
    state: Arc<AppState>,
    id: String,
    tool: String,
    size: Option<crate::daemon::TerminalSize>,
    expected_generation: Option<u64>,
) -> axum::response::Response {
    explicit_restart(
        state,
        id,
        crate::daemon::RestartSessionBody {
            size,
            tool: Some(tool),
            require_account_carry: true,
            ..Default::default()
        },
        expected_generation,
    )
    .await
}

/// A user restart. One that requires the conversation to move with the account and fails puts
/// the account it found back, so the session never sits on an account without its transcript.
pub(super) async fn explicit_restart(
    state: Arc<AppState>,
    id: String,
    body: crate::daemon::RestartSessionBody,
    expected_generation: Option<u64>,
) -> axum::response::Response {
    let swap = body
        .require_account_carry
        .then(|| (body.tool.clone(), Arc::new(FailoverClaim::default())));
    let attempt_ms = crate::time::Timestamp::now().as_millis();
    // Boxed so callers do not inline this future: it is large enough to overflow a 2 MiB
    // thread stack in a debug build.
    let response = Box::pin(prepare_agent_session_inner(
        state.clone(),
        id.clone(),
        Ok(None),
        None,
        AgentPreparation::Restart,
        Some(Arc::new(body)),
        expected_generation,
        RestartOrigin::Explicit,
        swap.as_ref().map(|(_, claim)| claim.clone()),
        None,
    ))
    .await;
    if response.status().is_success() {
        return response;
    }
    let Some((Some(tool), claim)) = swap else {
        return response;
    };
    let found = claim.found.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(before) = found else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let error = FailoverError::from_response(
        parts.status,
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .as_ref(),
    );
    if let Some(row) = crate::server::api::find_instance(&state, &id).await {
        crate::server::acp_reconciler::note_failed_swap(&state, &row, &tool, &error, attempt_ms)
            .await;
    }
    let owned = claim
        .owned_generation
        .load(std::sync::atomic::Ordering::Acquire);
    restore_account(&state, &id, &tool, before, owned).await;
    axum::response::Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// A session whose next start launches a new worker.
fn is_asleep(row: &Instance) -> bool {
    row.ensure_startable().is_ok()
        && !row.is_ignored()
        && (row.status == Status::Stopped || row.is_idle_dormant())
}

/// `row` moved onto `tool` with its conversation carried there, for a prompt wake to commit.
/// Runs under the wake's lifecycle lock. `None` leaves the session on its account.
pub(crate) fn wake_account_move(row: &Instance, tool: &str) -> Option<Instance> {
    use crate::session::conversation_carry;
    let body = crate::daemon::RestartSessionBody {
        tool: Some(tool.to_owned()),
        require_account_carry: true,
        ..Default::default()
    };
    if let Some(reason) = account_swap_refusal(row, &body) {
        tracing::debug!(target: "http.api.sessions", session = %row.id, to = %tool, %reason, "preferred account not taken");
        return None;
    }
    let conversation_carry::ToolSwap::KeepConversation(carry) =
        conversation_carry::classify(row, &row.source_profile, tool)
    else {
        return None;
    };
    let mut moved = row.clone();
    moved.swap_account_from(tool, conversation_carry::launched_account(row).is_some());
    if let Some(mut carry) = carry {
        carry.require();
        if let Err(error) = carry.run_for(&mut moved) {
            tracing::warn!(target: "http.api.sessions", session = %row.id, to = %tool, error = %format_args!("{error:#}"), "could not move a waking session to its preferred account");
            return None;
        }
    }
    Some(moved)
}

/// Commits a [`wake_account_move`] onto the stored `row`.
pub(crate) fn apply_wake_account_move(row: &mut Instance, moved: &Instance) {
    let launched = crate::session::conversation_carry::launched_account(row).is_some();
    row.swap_account_from(&moved.tool, launched);
    row.agent_session_binding
        .clone_from(&moved.agent_session_binding);
    row.resume_binding.clone_from(&moved.resume_binding);
}

/// The pool account a start or plain restart moves the session to under
/// `acp.rate_limit_prefer_first_account`, when the move keeps its conversation, and the
/// lifecycle generation it was chosen at.
async fn preferred_account_move(state: &Arc<AppState>, id: &str) -> Option<(String, u64)> {
    let row = crate::server::api::find_instance(state, id).await?;
    let tool = crate::server::acp_reconciler::preferred_account(state, &row).await?;
    let carry = crate::daemon::RestartSessionBody {
        tool: Some(tool.clone()),
        require_account_carry: true,
        ..Default::default()
    };
    let refusal = account_swap_refusal(&row, &carry);
    if let Some(reason) = &refusal {
        tracing::debug!(target: "http.api.sessions", session = %id, to = %tool, %reason, "preferred account not taken");
    }
    refusal
        .is_none()
        .then_some((tool, row.lifecycle_generation))
}

/// What a restart's `tool` means under `acp.rate_limit_prefer_first_account`.
enum PoolChoice {
    /// The tool names one pool account, so the session stays on it.
    Pin { on_pool: bool },
    /// The tool names the pool's agent as a whole, so the order picks the account.
    Automatic { on_pool: bool },
    /// The tool is not governed by the pool.
    AsRequested,
}

/// A restart's [`PoolChoice`] and the account the session runs on now. `on_pool`: that account
/// is one of the pool's.
struct PoolSession {
    choice: PoolChoice,
    running: String,
}

async fn pool_choice(row: &Instance, body: &crate::daemon::RestartSessionBody) -> PoolSession {
    use crate::session::account_pool;
    let as_requested = || PoolSession {
        choice: PoolChoice::AsRequested,
        running: row.tool.clone(),
    };
    let Some(tool) = body.tool.clone() else {
        return as_requested();
    };
    if !row.is_structured() || row.is_sandboxed() {
        return as_requested();
    }
    let profile = body
        .profile
        .clone()
        .unwrap_or_else(|| row.effective_profile());
    let fallback = as_requested();
    let row = row.clone();
    tokio::task::spawn_blocking(move || {
        let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
        let running = crate::session::conversation_carry::running_account(&row).to_owned();
        let on_pool = account_pool::is_pooled(&config, &running);
        let choice = if account_pool::pins(&config, &tool) {
            PoolChoice::Pin { on_pool }
        } else if account_pool::is_pooled(&config, &tool) {
            PoolChoice::Automatic { on_pool }
        } else {
            PoolChoice::AsRequested
        };
        PoolSession { choice, running }
    })
    .await
    .unwrap_or(fallback)
}

pub async fn restart_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<
        Option<Json<crate::daemon::RestartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let mut body = match body {
        Ok(body) => body.map(|Json(body)| body).unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    // The restart body sets the same spawn fields the create route accepts, so
    // it answers with the same gate and the same `400 validation_failed`.
    if let Err(message) = super::validate_shell_fields(&[(
        body.extra_args.as_deref().unwrap_or_default(),
        "extra_args",
    )]) {
        return api_error(StatusCode::BAD_REQUEST, "validation_failed", message);
    }
    if body.expected_terminal_profile.is_some() {
        if !headers.contains_key(crate::daemon::RUNTIME_EPOCH_HEADER) {
            return crate::server::api::api_error_with_code_header(
                ApiErrorCode::RuntimeEpochMismatch,
                "An epoch is required for guarded Terminal restart",
            );
        }
        if body.profile.is_some()
            || body.tool.is_some()
            || body.command_override.is_some()
            || body.extra_args.is_some()
            || body.require_account_carry
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                "A guarded Terminal restart cannot replace launch settings",
            );
        }
        return explicit_restart(state, id, body, None).await;
    }
    if let Some(row) = crate::server::api::find_instance(&state, &id).await {
        let PoolSession { choice, running } = pool_choice(&row, &body).await;
        // A move within the pool keeps the conversation or does not happen; with no
        // conversation there is nothing to keep, so the move cannot be refused for it.
        let has_conversation =
            !crate::session::conversation_carry::conversation_ids(&row).is_empty();
        let moves_on_pool = |body: &crate::daemon::RestartSessionBody, on_pool: bool| {
            on_pool
                && body.command_override.is_none()
                && body.tool.as_deref().is_some_and(|tool| tool != running)
        };
        match choice {
            PoolChoice::Pin { on_pool } => {
                body.account_pin = Some(true);
                body.require_account_carry = has_conversation
                    && (body.require_account_carry || moves_on_pool(&body, on_pool));
            }
            PoolChoice::Automatic { on_pool } => {
                body.account_pin = Some(false);
                if let Some(requested) = body.tool.clone() {
                    let profile = body
                        .profile
                        .clone()
                        .unwrap_or_else(|| row.effective_profile());
                    match super::first_free_pool_account(
                        &state,
                        &requested,
                        &profile,
                        &row.project_path,
                    )
                    .await
                    {
                        Some(tool) => body.tool = Some(tool),
                        // Nothing is free: a session already on the pool stays where it is.
                        None if on_pool => body.tool = Some(running.clone()),
                        None => {}
                    }
                }
                body.require_account_carry = has_conversation
                    && (body.require_account_carry || moves_on_pool(&body, on_pool));
                // Already on the account the order picks: the restart only unpins.
                if body.tool.as_deref() == Some(running.as_str()) {
                    body.tool = None;
                    body.require_account_carry = false;
                }
            }
            PoolChoice::AsRequested => {
                if body.tool.is_some() && row.account_pinned {
                    body.account_pin = Some(false);
                }
            }
        }
    }
    if body.tool.is_none()
        && body.profile.is_none()
        && body.command_override.is_none()
        && !body.require_account_carry
    {
        if let Some((tool, generation)) = preferred_account_move(&state, &id).await {
            let stay = body.clone();
            body.tool = Some(tool.clone());
            body.require_account_carry = true;
            let response =
                explicit_restart(state.clone(), id.clone(), body, Some(generation)).await;
            if preferred_move_settled(&response) {
                return response;
            }
            tracing::warn!(target: "http.api.sessions", session = %id, to = %tool, status = %response.status(), "could not move a restarting session to its preferred account");
            return explicit_restart(state, id, stay, None).await;
        }
    }
    explicit_restart(state, id, body, None).await
}

/// Whether a preferred-account move answered for the operation: it succeeded, or another lifecycle
/// operation moved the session on first. Anything else falls back to the current account.
fn preferred_move_settled(response: &axum::response::Response) -> bool {
    let refused =
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false)
            == Some(crate::daemon::ApiErrorCode::AccountSwapUnavailable);
    response.status().is_success() || (response.status() == StatusCode::CONFLICT && !refused)
}

/// Restart a sandboxed session on a new container, created from the current local image. The
/// container's filesystem outside its mounts is lost; the conversation resumes as on a restart.
pub async fn recreate_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::read_only_block(&state)
        .or_else(|| crate::server::api::cityhall_block(&state))
    {
        return response;
    }
    let sandboxed = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|row| row.id == id) else {
            return crate::server::api::session_not_found();
        };
        instance.is_sandboxed()
    };
    if !sandboxed {
        return api_error(
            StatusCode::CONFLICT,
            "not_sandboxed",
            "Only a sandboxed session has a container to recreate".to_string(),
        );
    }
    prepare_agent_session(
        state,
        id,
        Ok(None),
        AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            discard_sandbox_container: true,
            ..Default::default()
        })),
    )
    .await
}

/// `GET /api/sessions/{id}/account-targets`: the configured tool names this session can swap to
/// without losing its conversation. Names only; `agent_config_dir` paths never leave the host.
pub async fn session_account_targets(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::read_only_block(&state)
        .or_else(|| crate::server::api::cityhall_block(&state))
    {
        return response;
    }
    let Some(row) = crate::server::api::find_instance(&state, &id).await else {
        return crate::server::api::session_not_found();
    };
    match tokio::task::spawn_blocking(move || account_targets(&row)).await {
        Ok(targets) => Json(serde_json::json!({ "targets": targets })).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(super) fn account_targets(row: &Instance) -> Vec<String> {
    if !row.is_structured() {
        return Vec::new();
    }
    let profile = row.effective_profile();
    let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let mut names: Vec<&str> = crate::agents::agent_names();
    names.extend(config.session.custom_agents.keys().map(String::as_str));
    names.extend(
        config
            .session
            .agent_config_dir
            .iter()
            .filter(|(_, dir)| crate::session::config::is_resolvable_agent_config_dir(dir))
            .map(|(name, _)| name.as_str()),
    );
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter(|name| *name != row.tool || changes_account(row, name))
        .filter(|name| {
            let body = crate::daemon::RestartSessionBody {
                tool: Some((*name).to_owned()),
                require_account_carry: true,
                ..Default::default()
            };
            account_swap_refusal(row, &body).is_none()
        })
        .map(str::to_owned)
        .collect()
}

/// Whether switching to `tool` changes the account the row runs as: another tool, or the row's
/// own tool while its `agent_name` still launches another account.
fn changes_account(row: &Instance, tool: &str) -> bool {
    row.tool != tool || crate::session::conversation_carry::launched_account(row).is_some()
}

/// Why a restart that demands an account swap (`require_account_carry`) is malformed: the
/// tool to switch to, or what makes the swap impossible whatever the configuration says.
fn account_swap_precondition<'a>(
    row: &Instance,
    body: &'a crate::daemon::RestartSessionBody,
) -> Result<Option<&'a str>, String> {
    if !body.require_account_carry {
        return Ok(None);
    }
    let Some(tool) = body.tool.as_deref() else {
        return Err("An account swap needs the tool to switch to".to_owned());
    };
    if !changes_account(row, tool) {
        return Err(format!("Session already runs as '{tool}'"));
    }
    if body.command_override.is_some() {
        return Err("An account swap cannot also change the launch command".to_owned());
    }
    Ok(Some(tool))
}

/// Why a sandboxed or worktree-backed session cannot restart onto a host-only `body.tool`,
/// decided on `row` alone. Callers that run before any effect append "Nothing changed."
pub(super) fn host_only_refusal(
    row: &Instance,
    body: &crate::daemon::RestartSessionBody,
) -> Option<String> {
    let tool = body.tool.as_deref().filter(|tool| *tool != row.tool)?;
    let sandboxed = row.is_sandboxed();
    if !(sandboxed || row.worktree_info.is_some() || row.workspace_info.is_some())
        || !tool_is_host_only(tool, body.profile.as_deref().unwrap_or(&row.source_profile))
    {
        return None;
    }
    Some(if sandboxed {
        format!("'{tool}' can only run on the host, not in a sandbox.")
    } else {
        format!("'{tool}' does not support worktree mode.")
    })
}

/// Mirrors the host-only resolution of a new session: the registry entry, or a plugin or
/// custom agent whose launch is declared host-only.
fn tool_is_host_only(tool: &str, profile: &str) -> bool {
    if let Some(agent) = crate::agents::get_agent(tool) {
        return agent.host_only;
    }
    let config = crate::session::config::profile_config::resolve_config_or_warn(profile);
    if config
        .session
        .agent_command_override
        .get(tool)
        .is_some_and(|command| !command.trim().is_empty())
    {
        return false;
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        tool,
        config
            .session
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str()),
    )
    .is_some_and(|agent| {
        agent
            .contribution()
            .launch
            .as_ref()
            .is_some_and(|launch| launch.host_only)
    })
}

/// A plain tool swap would park the ids and start a fresh conversation instead.
fn park_refusal(session: &str, tool: &str, reason: &str) -> String {
    tracing::info!(target: "session.restart", %session, %tool, %reason, "account switch can't keep the conversation");
    // Only a pending store move is fixed by migrating, and migrating needs the Daemon stopped.
    let next = if reason == "the sandbox store move is pending" {
        " This session's sandbox store hasn't moved yet: stop this agent's sandboxed sessions, \
         run `aoe serve --stop`, then `aoe migrate`, and try again."
    } else {
        ""
    };
    format!(
        "Can't switch to '{tool}' and keep this conversation. Nothing changed. AoE can move a \
         conversation only between two accounts of the same agent, and only for agents that \
         support it (Claude does). The session also needs a saved conversation that '{tool}' can \
         reopen.{next}"
    )
}

/// Why a restart that demands an account swap cannot keep the conversation, decided on `row`
/// alone so it can run before anything mutates.
pub(super) fn account_swap_refusal(
    row: &Instance,
    body: &crate::daemon::RestartSessionBody,
) -> Option<String> {
    let tool = match account_swap_precondition(row, body) {
        Ok(Some(tool)) => tool,
        Ok(None) => return None,
        Err(message) => return Some(message),
    };
    let target_profile = body.profile.as_deref().unwrap_or(&row.source_profile);
    match crate::session::conversation_carry::classify(row, target_profile, tool) {
        // The launch later attests its destination; one whose retained command or arguments
        // name another agent fails there, after the worker stopped, so attest the swapped row now.
        crate::session::conversation_carry::ToolSwap::KeepConversation(carry) => {
            let launched = crate::session::conversation_carry::launched_account(row).is_some();
            let mut swapped = row.clone();
            swapped.source_profile = target_profile.to_owned();
            swapped.swap_account_from(tool, launched);
            if let Some(extra_args) = &body.extra_args {
                swapped.extra_args.clone_from(extra_args);
            }
            let destination = match carry {
                Some(carry) => carry.attested_destination(&swapped),
                None => swapped.attested_carry_destination(),
            };
            destination.err().map(|error| {
                tracing::warn!(target: "session.restart", session = %row.id, %tool, error = %format_args!("{error:#}"), "account switch can't keep the conversation");
                format!(
                    "Can't switch to '{tool}' and keep this conversation. Nothing changed. AoE \
                     couldn't confirm that '{tool}' would start the same agent and reopen it. The \
                     Daemon's log says why."
                )
            })
        }
        crate::session::conversation_carry::ToolSwap::Park(reason) => {
            Some(park_refusal(&row.id, tool, reason))
        }
    }
}

/// One argument string a restart replaced, as the value the restart admitted and the one
/// it superseded.
struct ReplacedArgument {
    admitted: String,
    previous: String,
}

/// The startup turns a restart's conversation already received, and what to put back if its
/// launch stops before its pane.
#[derive(Default)]
struct ReplacedLaunch {
    /// The leading positional words of each half the outgoing launch already delivered.
    /// `None` strips every positional word of the half; `Some` drops only those.
    delivered_extra_args: Option<Vec<String>>,
    delivered_command: Option<Vec<String>>,
    /// The values to put back if the launch never creates a pane, for the supplied halves
    /// that changed. A command edit can make an unchanged argument positional, and only
    /// restoring the edit lets a retry owe that turn again.
    previous_extra_args: Option<String>,
    previous_command: Option<String>,
}

/// The leading turns of each half a restart's conversation already received, and what to
/// restore if that launch stops before its pane.
///
/// The two launches are compared whole, so moving the same turn between the command and the
/// extra arguments is not a replacement, and an option one half leaves pending still owns the
/// first word of the other. `outgoing.0` is the effective command, so a row that stores none
/// is read as the agent's default one rather than as unreadable text, and a cleared override
/// reads as `default_command`, the launch it actually runs. `stored_command` is what a
/// rollback puts back, so a row that stored no override does not adopt the default one.
fn replaced_launch_fields(
    outgoing: (&str, &str),
    stored_command: &str,
    default_command: &str,
    body: &crate::daemon::RestartSessionBody,
    outgoing_launch: crate::session::capture::PreviousLaunch<'_>,
    declared: &crate::session::capture::StartupTurnOptions,
) -> ReplacedLaunch {
    if body.command_override.is_none() && body.extra_args.is_none() {
        return ReplacedLaunch::default();
    }
    let command = match body.command_override.as_deref() {
        None => outgoing.0,
        Some("") => default_command,
        Some(command) => command,
    };
    let candidate = (command, body.extra_args.as_deref().unwrap_or(outgoing.1));
    if !crate::session::capture::replaces_startup_turn(
        outgoing,
        outgoing_launch,
        candidate,
        declared,
    ) {
        return ReplacedLaunch::default();
    }
    let (delivered_extra_args, delivered_command) =
        crate::session::capture::delivered_startup_turns(
            outgoing,
            outgoing_launch,
            candidate,
            declared,
        );
    ReplacedLaunch {
        delivered_extra_args,
        delivered_command,
        previous_extra_args: body.extra_args.is_some().then(|| outgoing.1.to_owned()),
        previous_command: body
            .command_override
            .is_some()
            .then(|| stored_command.to_owned()),
    }
}

/// Record which words of the launch its conversation already received, so
/// `launch_extra_args` and `launch_base_command` drop only those, and remember the superseded
/// values for a launch that stops before it creates its pane.
fn record_replaced_arguments(started: &mut Instance, replaced: &ReplacedLaunch) {
    started.extra_args_delivered_turns = replaced.delivered_extra_args.clone();
    started.replaced_extra_args = replaced.previous_extra_args.clone();
    started.command_delivered_turns = replaced.delivered_command.clone();
    started.replaced_command = replaced.previous_command.clone();
}

/// Put back the arguments a restart replaced when that restart's launch fails before it
/// creates a pane, taking the admitted values from the row as the restart left it.
fn restore_replaced_arguments(
    started: &mut Instance,
    generation: u64,
    store: &dyn crate::session::SessionStore,
) {
    let replaced_extra_args = started
        .replaced_extra_args
        .take()
        .map(|previous| ReplacedArgument {
            admitted: started.extra_args.clone(),
            previous,
        });
    let replaced_command = started
        .replaced_command
        .take()
        .map(|previous| ReplacedArgument {
            admitted: started.command.clone(),
            previous,
        });
    restore_undelivered_arguments(
        started,
        replaced_extra_args,
        replaced_command,
        generation,
        store,
    );
}

/// Put back the arguments a restart replaced when the launch it admitted never created a pane.
///
/// Nothing delivered that prompt, so the row keeps describing the launch its conversation
/// last ran with and a retry of the same restart still owes it. The writes are conditional on
/// `generation` owning the row and the row still carrying `admitted`, because hooks run
/// without the lifecycle lock: a superseded launch must not overwrite a newer restart's
/// arguments.
fn restore_undelivered_arguments(
    started: &mut Instance,
    replaced_extra_args: Option<ReplacedArgument>,
    replaced_command: Option<ReplacedArgument>,
    generation: u64,
    store: &dyn crate::session::SessionStore,
) {
    if replaced_extra_args.is_none() && replaced_command.is_none() {
        return;
    }
    if let Some(replaced) = &replaced_extra_args {
        started.extra_args.clone_from(&replaced.previous);
    }
    if let Some(replaced) = &replaced_command {
        started.command.clone_from(&replaced.previous);
    }
    started.extra_args_delivered_turns = None;
    started.command_delivered_turns = None;
    let restored_extra_args = started.extra_args.clone();
    let restored_command = started.command.clone();
    let id = started.id.clone();
    if let Err(error) = store.update(|rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or_else(|| anyhow::anyhow!("the restarted session is gone"))?;
        if row.lifecycle_generation != generation {
            return Ok(());
        }
        if replaced_extra_args
            .as_ref()
            .is_some_and(|replaced| row.extra_args == replaced.admitted)
        {
            row.extra_args.clone_from(&restored_extra_args);
        }
        if replaced_command
            .as_ref()
            .is_some_and(|replaced| row.command == replaced.admitted)
        {
            row.command.clone_from(&restored_command);
        }
        Ok(())
    }) {
        tracing::warn!(target: "session.restart", session = %id, %error, "could not restore the arguments a failed launch never delivered");
    }
}

fn admit_restart(
    row: &mut Instance,
    body: &crate::daemon::RestartSessionBody,
    account_swap: bool,
    launched: bool,
    preserve_triage: bool,
) -> anyhow::Result<()> {
    let now = crate::time::Timestamp::now();
    if let Err(blocked) = row.ensure_startable() {
        return Err(LifecycleTargetError::Blocked(blocked).into());
    }
    if matches!(row.status, Status::Creating | Status::Deleting)
        || row.has_fresh_lifecycle_reservation(now)
    {
        return Err(LifecycleTargetError::Busy.into());
    }
    crate::session::config::enforce_sandbox(row.is_sandboxed())?;
    row.try_acquire_lifecycle_reservation(
        LifecycleOperation::Launch,
        Instance::LIFECYCLE_RESERVATION_TTL,
        now,
    )?;
    if let Some(tool) = &body.tool {
        if account_swap {
            row.swap_account_from(tool, launched);
        } else {
            row.swap_tool_from(tool, launched);
        }
    }
    if let Some(pin) = body.account_pin {
        row.account_pinned = pin;
    }
    if let Some(command) = &body.command_override {
        row.command.clone_from(command);
    }
    if let Some(extra_args) = &body.extra_args {
        row.extra_args.clone_from(extra_args);
    }
    if body.unsnooze {
        row.unsnooze();
    }
    if !preserve_triage {
        row.touch_last_accessed();
    }
    row.idle_dormant_since = None;
    row.set_idle_entry(None);
    row.last_error.clear();
    row.last_error_evidence = None;
    row.last_error_check = None;
    row.status = Status::Starting;
    Ok(())
}

/// Whether the restart changes the agent and keeps the old container until the new one runs.
fn switches_agent(row: &Instance, body: &crate::daemon::RestartSessionBody) -> bool {
    !body.discard_sandbox_container && body.tool.as_ref().is_some_and(|tool| *tool != row.tool)
}

fn restore_refused_restart(
    store: &dyn crate::session::SessionStore,
    before: &Instance,
    admitted: &Instance,
    refused_status: Status,
) -> anyhow::Result<Option<Instance>> {
    store.update(|rows, _| {
        let Some(row) = rows.iter_mut().find(|row| row.id == admitted.id) else {
            return Ok(None);
        };
        Ok(row
            .restore_refused_restart_fields(before, admitted, refused_status)
            .then(|| row.clone()))
    })
}

/// Added to the error of a failed switch that left the session on the agent it had.
#[derive(Debug, thiserror::Error)]
#[error("the session stays on its current agent")]
struct SwitchUndone;

/// Puts back the agent of a switch that failed with `error` before the new agent ran. The
/// caller holds the title and lifecycle locks.
fn undo_failed_switch(
    store: &dyn crate::session::SessionStore,
    (before, admitted): &(Box<Instance>, Box<Instance>),
    refused_status: Status,
    error: anyhow::Error,
) -> (anyhow::Error, Option<Instance>) {
    match restore_refused_restart(store, before, admitted, refused_status) {
        Ok(Some(row)) => (error.context(SwitchUndone), Some(row)),
        Ok(None) => (error, None),
        Err(failed) => {
            tracing::warn!(target: "session.restart", session = %admitted.id, error = %format_args!("{failed:#}"),
                "could not put the session back on its agent after a failed switch");
            (error, None)
        }
    }
}

/// [`undo_failed_switch`] once the launch may have created a container for the new agent. When
/// that one cannot be removed the row keeps the new agent: the old agent's next launch would
/// otherwise take the new container for its own and delete the old one.
fn undo_failed_switch_launch(
    store: &dyn crate::session::SessionStore,
    admission: &(Box<Instance>, Box<Instance>),
    set_aside: bool,
    error: anyhow::Error,
) -> (anyhow::Error, Option<Instance>) {
    let admitted = &admission.1;
    let undone = (|| {
        let current = store.load()?.iter().any(|row| {
            row.id == admitted.id
                && row.lifecycle_generation == admitted.lifecycle_generation
                && row.lifecycle_reservation.is_none()
        });
        anyhow::ensure!(
            current,
            crate::session::LifecycleReservationError::Superseded
        );
        if set_aside {
            crate::containers::DockerContainer::from_session_id(&admitted.id)
                .undo_switch(&admitted.container_agent_identity()?)?;
        }
        Ok(())
    })();
    match undone {
        Ok(()) => undo_failed_switch(store, admission, Status::Starting, error),
        Err(failed) => {
            tracing::warn!(target: "session.restart", session = %admitted.id, error = %format_args!("{failed:#}"),
                "could not take the old sandbox container back after a failed switch");
            (error, None)
        }
    }
}

/// Shows `text` as the session's launch error.
async fn publish_launch_error(state: &AppState, id: &str, text: &str) {
    let mut instances = state.instances.write().await;
    if let Some(row) = instances.iter_mut().find(|row| row.id == id) {
        row.last_error.set(text);
        row.last_error_evidence = None;
        state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.runtime.request_publish();
    }
}

/// The gate every failed account copy passes, Terminal and structured. Run it once the launch
/// released its reservation. Without an `admission` the row keeps the new account, whose
/// container could not be replaced by the old one.
fn restore_failed_carry(
    native: &crate::server::session_store::NativeSessionStore,
    started: &Instance,
    admission: Option<&(Box<Instance>, Box<Instance>)>,
) -> Option<Instance> {
    use crate::session::SessionStore;
    let restored = admission.map_or(Ok(None), |(before, admitted)| {
        (native as &dyn SessionStore).update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == admitted.id);
            Ok(row.and_then(|row| {
                row.restore_failed_carry_fields(before, admitted)
                    .then(|| row.clone())
            }))
        })
    });
    if !matches!(restored, Ok(Some(_))) {
        tracing::warn!(target: "session.restart", session = %started.id, ?restored, "could not restore the account after a failed copy");
    }
    // `last_error` is not stored, and a Terminal row adopts none from the launched copy.
    let next = if matches!(restored, Ok(Some(_))) {
        "Switch to that account again to retry."
    } else {
        "The session still shows the new account. Switch back to the previous one, then try again."
    };
    let message = format!("{} {next}", crate::session::conversation_carry::CarryFailed);
    if let Err(error) = native.adopt_last_error(started, message) {
        tracing::warn!(target: "session.restart", session = %started.id, %error, "could not publish the failed copy");
    }
    restored.ok().flatten()
}

/// What [`restore_failed_carry`] published on the row, which says what to do next.
async fn carry_failure_message(state: &AppState, id: &str) -> String {
    let copy = crate::session::conversation_carry::CarryFailed.to_string();
    let rows = state.instances.read().await;
    rows.iter()
        .find(|row| row.id == id)
        .and_then(|row| row.last_error.as_deref())
        .filter(|published| published.starts_with(&copy))
        .map_or_else(|| copy.clone(), str::to_owned)
}

/// Another typed refusal can pick the answer to a failed account copy. It keeps its status and
/// code, and its message still leads with the copy.
async fn keep_carry_failure(
    state: &AppState,
    id: &str,
    error: &anyhow::Error,
    response: axum::response::Response,
) -> axum::response::Response {
    if !error.is::<crate::session::conversation_carry::CarryFailed>() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let mut body = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
    let copy = crate::session::conversation_carry::CarryFailed.to_string();
    let Some(refusal) = body["message"]
        .as_str()
        .filter(|message| !message.starts_with(&copy))
    else {
        return axum::response::Response::from_parts(parts, bytes.into());
    };
    let message = format!("{} Also: {refusal}", carry_failure_message(state, id).await);
    body["message"] = message.into();
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    axum::response::Response::from_parts(parts, body.to_string().into())
}

/// Whether a restart into `tool` (under `target`, when it moves profile) swaps the account of
/// the same agent and so keeps the row's conversation and provider, as the restart itself
/// decides.
fn keeps_account(
    row: &Instance,
    target: Option<&str>,
    tool: Option<&str>,
    command: Option<&str>,
) -> bool {
    let Some(tool) = tool.filter(|tool| changes_account(row, tool)) else {
        return false;
    };
    matches!(
        crate::session::conversation_carry::classify_restart(
            row,
            target.unwrap_or(&row.source_profile),
            tool,
            command
        ),
        crate::session::conversation_carry::ToolSwap::KeepConversation(_)
    )
}

/// The restart's profile, tool and command over `row`, as the restart itself applies them:
/// an account of the same agent keeps the conversation (`swap_account`), any other tool
/// parks it (`swap_tool`). The launch the pre-lock admission decides on.
pub(super) fn apply_restart_settings(
    row: &mut Instance,
    target: Option<&str>,
    tool: Option<&str>,
    command: Option<&str>,
) {
    let account_swap = keeps_account(row, target, tool, command);
    let launched = crate::session::conversation_carry::launched_account(row).is_some();
    let changes = tool.filter(|tool| row.tool != *tool || launched);
    if let Some(target) = target {
        row.source_profile = target.to_owned();
    }
    if let Some(tool) = changes {
        if account_swap {
            row.swap_account_from(tool, launched);
        } else {
            row.swap_tool_from(tool, launched);
        }
    }
    if let Some(command) = command {
        row.command = command.to_owned();
    }
}

fn launch_rejection(
    state: &AppState,
    error: &anyhow::Error,
    report_terminal: bool,
) -> Option<axum::response::Response> {
    let Some(mut response) = lifecycle_rejection(state, error) else {
        // An undone switch has its own answer.
        return if error.is::<SwitchUndone>() {
            None
        } else {
            crate::server::api::container_kept_response(error)
        };
    };
    if report_terminal {
        let code = if error.is::<crate::session::SandboxLoginRequired>() {
            Some(ApiErrorCode::SandboxLoginRequired)
        } else if error.is::<crate::session::SandboxLoginUnsupported>() {
            Some(ApiErrorCode::SandboxLoginUnsupported)
        } else if error.is::<crate::session::BeforeStartHookError>() {
            Some(ApiErrorCode::BeforeStartHookFailed)
        } else {
            None
        };
        if let Some(code) = code {
            response.headers_mut().insert(
                crate::daemon::ERROR_CODE_HEADER,
                axum::http::HeaderValue::from_static(code.as_str()),
            );
        }
    }
    Some(response)
}

/// The sandbox login admission of a restart, before it takes any lock or stops or discards
/// anything: a refusal leaves the running agent and its container as they are. It resolves a
/// `before_start` hook the cheap decision cannot see, here and not under the locks (a hook may
/// call `aoe` on this session), and the strict re-checks under the locks then find the result.
/// `None` admits the restart, or leaves a refusal it cannot decide (a store that will not
/// open) to the restart's own steps.
async fn admit_restart_sandbox_login(
    state: &Arc<AppState>,
    id: &str,
    body: &crate::daemon::RestartSessionBody,
    batch_generation: Option<u64>,
) -> Option<axum::response::Response> {
    let mut row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id && row.is_sandboxed())
        .cloned()?;
    // A restart a cheaper check refuses never runs the hook: those checks answer first.
    if row.ensure_startable().is_err()
        || row.sandbox_cleanup.is_some()
        || matches!(row.status, Status::Creating | Status::Deleting)
        || (state.cityhall_mode && !row.is_structured())
        || *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy
    {
        return None;
    }
    let target = body
        .profile
        .as_deref()
        .filter(|target| *target != row.source_profile)
        .map(str::to_owned);
    if let Some(target) = &target {
        if !state
            .canonical_metadata
            .read()
            .await
            .profiles
            .iter()
            .any(|profile| profile.name == *target)
        {
            return None;
        }
    }
    let (tool, command) = (body.tool.clone(), body.command_override.clone());
    let expected_profile = body.expected_terminal_profile.clone();
    let native_state = state.clone();
    let checked = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use crate::session::SessionStore;
        let id = row.id.clone();
        let open = |profile: &str| {
            let store = crate::server::session_store::NativeSessionStore::open(
                native_state.clone(),
                profile,
                Some(id.clone()),
            )?;
            store.configuration(Some(profile))?;
            anyhow::Ok(store)
        };
        // The persisted row first, then the restart's settings over it: a reload after them
        // would undo them, and the hook and the gate decide on the launch the restart makes.
        let source = open(&row.source_profile)?;
        if let Err(error) = row.reconcile_from_store(&source) {
            return match error.downcast_ref::<crate::session::LifecycleReservationError>() {
                // The row is gone: the restart itself answers.
                Some(crate::session::LifecycleReservationError::Superseded) => Ok(()),
                _ => Err(error),
            };
        }
        check_terminal_launch_target(&row, &row.source_profile, expected_profile.as_deref())?;
        check_restart_batch_admission(&row, batch_generation)?;
        apply_restart_settings(
            &mut row,
            target.as_deref(),
            tool.as_deref(),
            command.as_deref(),
        );
        let launch_store = match &target {
            Some(target) => open(target)?,
            None => source,
        };
        row.resolve_before_start_for_restart(&launch_store, false)?;
        row.ensure_sandbox_launchable_strict(&launch_store)
    })
    .await;
    match checked {
        Ok(Ok(())) => None,
        Ok(Err(error)) => {
            if batch_generation.is_some() && error.is::<LifecycleTargetError>() {
                return lifecycle_rejection(state, &error);
            }
            launch_rejection(state, &error, body.expected_terminal_profile.is_some())
        }
        Err(_) => Some(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

fn reserve_structured_restart(
    state: Arc<AppState>,
    instance: &Instance,
    expected_generation: Option<u64>,
    body: &crate::daemon::RestartSessionBody,
    restart_origin: RestartOrigin,
    pending: Option<PendingResume>,
) -> anyhow::Result<(crate::server::session_store::NativeSessionStore, Instance)> {
    use crate::session::SessionStore;
    let native = crate::server::session_store::NativeSessionStore::open(
        state.clone(),
        &instance.source_profile,
        Some(instance.id.clone()),
    )?;
    native.configuration(Some(&instance.source_profile))?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _title = crate::session::acquire_session_title_lock(&instance.id)?;
    let _lifecycle = native
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    let mut probe = native
        .load()?
        .into_iter()
        .find(|row| row.id == instance.id)
        .ok_or(crate::session::SessionGone)?;
    anyhow::ensure!(
        probe.lifecycle_generation == instance.lifecycle_generation
            && expected_generation.is_none_or(|expected| expected == probe.lifecycle_generation),
        crate::session::LifecycleReservationError::Superseded
    );
    probe.require_sandbox_cleanup_resolved()?;
    if pending.is_some() {
        // Checks below see the row as resumed; only the reservation write resumes it.
        probe.resume_structured_after_retirement(instance.lifecycle_generation)?;
    }
    // Decided on the durable row, before the reservation and before the worker stops.
    if let Some(message) = account_swap_refusal(&probe, body) {
        return Err(LifecycleTargetError::AccountSwapRefused(message).into());
    }
    if matches!(restart_origin, RestartOrigin::StartupRecovery) {
        // Preserve archived/trashed refusals.
        probe
            .ensure_startable()
            .map_err(LifecycleTargetError::Blocked)?;
        return Err(LifecycleTargetError::Busy.into());
    }
    // A row a peer shelved since the early check keeps its own refusal.
    probe
        .ensure_startable()
        .map_err(LifecycleTargetError::Blocked)?;
    // The early check ran on an unlocked row; admit_restart swaps the tool, so check first.
    if let Some(message) = host_only_refusal(&probe, body) {
        return Err(
            LifecycleTargetError::HostOnlyRefused(format!("{message} Nothing changed.")).into(),
        );
    }
    let launched = crate::session::conversation_carry::launched_account(&probe).is_some();
    let account_swap = keeps_account(
        &probe,
        body.profile
            .as_deref()
            .filter(|target| *target != instance.source_profile),
        body.tool.as_deref(),
        body.command_override.as_deref(),
    );
    admit_restart(&mut probe, body, account_swap, launched, false)?;
    if probe.is_sandboxed() {
        // Strictly, under the locks, before the caller stops the worker; the target
        // profile's store when the restart moves the session.
        let target_native = body
            .profile
            .as_deref()
            .filter(|target| *target != instance.source_profile)
            .map(|target| {
                crate::server::session_store::NativeSessionStore::open(
                    state.clone(),
                    target,
                    Some(instance.id.clone()),
                )
            })
            .transpose()?;
        let mut gated = probe.clone();
        if let Some(target) = &target_native {
            gated.source_profile = target.storage().profile().to_owned();
        }
        gated.ensure_sandbox_launchable_strict(
            target_native
                .as_ref()
                .map_or(&native as &dyn SessionStore, |target| target),
        )?;
        if switches_agent(instance, body) {
            gated.ensure_agent_can_change()?;
        }
    }
    if let Some(target) = body
        .profile
        .as_deref()
        .filter(|target| *target != instance.source_profile)
    {
        let target_native = crate::server::session_store::NativeSessionStore::open(
            state.clone(),
            target,
            Some(instance.id.clone()),
        )?;
        (&target_native as &dyn SessionStore).launch_configuration(instance.repo_config_path())?;
        let rows = target_native.load()?;
        if rows.iter().any(|row| row.id == instance.id)
            || is_duplicate_session(rows.iter(), &probe.title, &probe.project_path, None)
        {
            return Err(duplicate_session_error(&probe.title));
        }
    } else {
        (&native as &dyn SessionStore).launch_configuration(instance.repo_config_path())?;
    }
    let reserved = (&native as &dyn SessionStore).update(|rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == instance.id)
            .ok_or(crate::session::SessionGone)?;
        row.ensure_startable()?;
        anyhow::ensure!(
            row.lifecycle_generation == instance.lifecycle_generation,
            crate::session::LifecycleReservationError::Superseded
        );
        let resumes_stop = pending.is_some()
            && row.lifecycle_reservation_is_owned(
                LifecycleOperation::Stop,
                instance.lifecycle_generation,
            );
        if matches!(row.status, Status::Creating | Status::Deleting)
            || (row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) && !resumes_stop)
        {
            return Err(LifecycleTargetError::Busy.into());
        }
        if let Some(pending) = &pending {
            use crate::process::worker_registry::{self, ResumeAuthority};
            row.resume_structured_after_retirement(instance.lifecycle_generation)?;
            // Last, so every refusal above keeps the stop.
            worker_registry::admit_resume(
                &instance.id,
                ResumeAuthority::Explicit,
                &pending.observed_stop,
            )?;
        }
        row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        row.status = Status::Starting;
        Ok(row.clone())
    })?;
    Ok((native, reserved))
}

struct StructuredRestartLaunch {
    generation: u64,
    started: Instance,
    native: crate::server::session_store::NativeSessionStore,
    hooks: anyhow::Result<()>,
    /// The restart changed only the account, so the conversation continues where it stopped.
    account_swap: bool,
    carry: Option<crate::session::conversation_carry::ConversationCarry>,
    /// The row before and after admission, for a carry that fails.
    admission: Option<(Box<Instance>, Box<Instance>)>,
    reason: &'static str,
    /// A limit rejecting this launch is the target account's: it comes back on the error and
    /// parks nothing.
    defers_rate_limit: bool,
    /// A restart the user asked for may begin a new conversation.
    user_requested: bool,
    /// The row before and after a switch to another agent, and whether that set the container
    /// aside.
    switch: Option<((Box<Instance>, Box<Instance>), bool)>,
}

/// Whether the launch failed before it started a process of the agent.
fn failed_before_agent(error: &anyhow::Error) -> bool {
    use crate::acp::acp_client::AcpError;
    use crate::acp::supervisor::SupervisorError;
    match error.downcast_ref::<SupervisorError>() {
        None => true,
        Some(SupervisorError::Acp(error)) => matches!(
            error,
            AcpError::AdapterSetup { .. }
                | AcpError::AgentCliMissing { .. }
                | AcpError::AdapterUnavailable { .. }
                | AcpError::ProjectPathMissing { .. }
                | AcpError::AdapterDefinitionChanged { .. }
                | AcpError::ProxyLaunchConfig(_)
                | AcpError::FsRootIdentityMismatch { .. }
        ),
        Some(error) => matches!(
            error,
            SupervisorError::UnknownAgent(_)
                | SupervisorError::AgentRetired(_)
                | SupervisorError::AgentNotAllowed(_)
                | SupervisorError::InvalidAgentCommand(_)
                | SupervisorError::CapacityFull { .. }
        ),
    }
}

/// [`undo_failed_switch_launch`] for a structured launch, which gave its locks up.
async fn undo_structured_switch(
    state: &Arc<AppState>,
    id: &str,
    (admission, set_aside): ((Box<Instance>, Box<Instance>), bool),
    error: anyhow::Error,
) -> anyhow::Error {
    let _namespace = state.profile_namespace.read().await;
    let _submission = state.session_service.prompt_submission(id).await;
    let lock = state.instance_lock(id).await;
    let _guard = lock.lock().await;
    let worker_state = state.clone();
    let undone = tokio::task::spawn_blocking(move || {
        use crate::session::SessionStore;
        let id = admission.1.id.clone();
        let locked = (|| {
            let native = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                &admission.1.source_profile,
                Some(id.clone()),
            )?;
            let title = crate::session::acquire_session_title_lock(&id)?;
            let lifecycle = native.storage().acquire_instance_lifecycle_lock(&id)?;
            anyhow::Ok((native, title, lifecycle))
        })();
        match locked {
            Ok((native, _title, _lifecycle)) => {
                let (error, undone) =
                    undo_failed_switch_launch(&native, &admission, set_aside, error);
                if error.is::<crate::session::conversation_carry::CarryFailed>() {
                    let back = undone.is_some().then_some(&admission);
                    restore_failed_carry(&native, &admission.1, back);
                }
                error
            }
            Err(failed) => {
                tracing::warn!(target: "session.restart", session = %id, error = %format_args!("{failed:#}"),
                    "could not put the session back on its agent after a failed switch");
                error
            }
        }
    })
    .await;
    match undone {
        Ok(error) => {
            // A failed account copy already published its own words.
            if error.is::<SwitchUndone>()
                && !error.is::<crate::session::conversation_carry::CarryFailed>()
            {
                publish_launch_error(
                    state,
                    id,
                    &crate::server::api::switch_undone_text(id, "agent", &error),
                )
                .await;
            }
            error
        }
        Err(failed) => failed.into(),
    }
}

/// Without auto-resume a terminal launch starts a fresh conversation and still reports success,
/// so a required account swap must not reach it.
pub(super) fn terminal_resume_refusal(
    body: &crate::daemon::RestartSessionBody,
    structured: bool,
    auto_resume_on_restart: bool,
) -> Option<String> {
    (body.require_account_carry && !structured && !auto_resume_on_restart).then(|| {
        "A terminal session only keeps its conversation across an account swap while \
         auto_resume_on_restart is on for the target profile. Nothing changed."
            .to_owned()
    })
}

/// After an account swap out of a rate-limit park, continue the interrupted prompt: same sequence
/// as `/acp/spawn`, with the submission authority covering the checks and the install. A restart
/// that was superseded meanwhile (a stop or a newer launch) installs nothing.
pub(super) async fn continue_interrupted_prompt(
    state: &Arc<AppState>,
    id: &str,
    generation: u64,
    resets_at: crate::time::Timestamp,
) {
    let submission = state.session_service.prompt_submission(id).await;
    let current = state.instances.read().await.iter().any(|row| {
        row.id == id
            && row.lifecycle_generation == generation
            && row.launch_is_finalized()
            && row.ensure_startable().is_ok()
    });
    if !current {
        return;
    }
    // Published while this task still owns the submission authority, so a newer limit and its
    // automatic resume cannot slip in between and be disarmed by an older breadcrumb.
    state
        .acp_supervisor
        .publish_rate_limit_auto_resumed(id, resets_at, true);
    // The manual breadcrumb above already covers every outcome.
    let _ =
        crate::server::acp_reconciler::install_rate_limit_continuation(state, id, submission).await;
}

async fn finish_structured_restart(
    state: &Arc<AppState>,
    id: &str,
    mut launch: StructuredRestartLaunch,
) -> axum::response::Response {
    let reason = launch.reason;
    let switch = launch.switch.take();
    let mut agent_ran = false;
    let result = async {
        use crate::session::SessionStore;
        let namespace = state.profile_namespace.read().await;
        let submission = state.session_service.prompt_submission(id).await;
        let lock = state.instance_lock(id).await;
        let guard = lock.lock().await;
        let supervisor = state.acp_supervisor.clone();
        let StructuredRestartLaunch {
            generation,
            mut started,
            native,
            hooks,
            account_swap,
            carry,
            admission,
            reason: _,
            defers_rate_limit,
            switch: _,
            user_requested,
        } = launch;
        // Read before the spawn: the new worker's session assignment retires the park.
        let resumes_rate_limit = if account_swap {
            crate::server::api::acp::rate_limit_resume_probe(state, id).await
        } else {
            None
        };
        let (started, native, reservation) = tokio::task::spawn_blocking(move || {
            let sandbox_info = started.sandbox_info.take();
            let ownership =
                match started.reacquire_launch_locks_after_hooks(&native, generation, hooks) {
                    Ok(ownership) => ownership,
                    Err(error) => {
                        native.adopt_runtime_fields(&started)?;
                        return Err(error);
                    }
                };
            started.sandbox_info = sandbox_info;
            let prepared = (|| {
                let reservation =
                    match tokio::runtime::Handle::current().block_on(supervisor.begin_resume(
                        &started.id,
                        crate::acp::supervisor::ResumeKind::Spawn,
                        crate::process::worker_registry::ResumeAuthority::Explicit,
                    ))? {
                        crate::acp::supervisor::ResumeReservationOutcome::Reserved(lease) => lease,
                        crate::acp::supervisor::ResumeReservationOutcome::AlreadyPresent => {
                            return Err(crate::acp::supervisor::SupervisorError::AlreadyRunning(
                                started.id.clone(),
                            )
                            .into());
                        }
                    };
                if let Some(carry) = carry {
                    carry.run_for(&mut started)?;
                }
                (&native as &dyn SessionStore).update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == started.id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    row.sandbox_info.clone_from(&started.sandbox_info);
                    row.agent_session_binding
                        .clone_from(&started.agent_session_binding);
                    row.resume_binding.clone_from(&started.resume_binding);
                    row.status = Status::Starting;
                    row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                    Ok(())
                })?;
                Ok::<_, anyhow::Error>(reservation)
            })();

            let reservation = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(ownership);
                    let carry_failed =
                        error.is::<crate::session::conversation_carry::CarryFailed>();
                    // A row archived meanwhile refuses first, which would drop the cause.
                    if carry_failed {
                        tracing::warn!(target: "session.restart", session = %started.id, error = %format_args!("{error:#}"), "account copy failed");
                    }
                    let refusal = started
                        .reacquire_launch_locks_after_hooks(&native, generation, Err(error))
                        .err()
                        .expect("a failed launch is refused");
                    // A failed copy must not return early: the account still has to go back.
                    if let Err(error) = native.adopt_runtime_fields(&started) {
                        if !carry_failed {
                            return Err(error);
                        }
                        tracing::warn!(target: "session.restart", session = %started.id, error = %format_args!("{error:#}"), "could not publish the failed launch");
                    }
                    if let Some(admission) = admission.filter(|_| carry_failed) {
                        restore_failed_carry(&native, &started, Some(&admission));
                    }
                    // Retaking the locks can fail on its own; the copy is still what failed.
                    return Err(
                        if carry_failed
                            && !refusal.is::<crate::session::conversation_carry::CarryFailed>()
                        {
                            refusal.context(crate::session::conversation_carry::CarryFailed)
                        } else {
                            refusal
                        },
                    );
                }
            };
            started.status = Status::Starting;
            started.lifecycle_reservation = None;
            native.adopt_runtime_fields(&started)?;
            Ok::<_, anyhow::Error>((started, Arc::new(native), reservation))
        })
        .await??;
        let agent = state
            .acp_supervisor
            .pick_agent_for_tool(
                &started.tool,
                started.agent_name.as_deref(),
                &started.source_profile,
                started.repo_config_path(),
            )
            .await;
        let mut request = crate::server::api::acp::spawn_request_for(
            &started,
            agent,
            started.sandbox_info.clone(),
        );
        request.launch_admission = Some(crate::acp::supervisor::LaunchAdmission {
            store: native.clone(),
            generation,
            namespace: Some(state.profile_namespace.clone()),
        });
        request.minted_host_env = Some(started.minted_host_env());
        if defers_rate_limit {
            reservation.lease().defer_rate_limit_rejection();
        }
        let profile = started.source_profile.clone();
        drop(guard);
        drop(submission);
        drop(namespace);
        if user_requested {
            crate::acp::mcp_stamp::McpStamp::release_reload(id);
        }
        let spawned = state
            .acp_supervisor
            .spawn_inner(request, reservation)
            .await
            .map_err(anyhow::Error::new);
        agent_ran = spawned.is_ok();
        crate::server::session_spawn::finish_structured_launch(
            state, native, id, generation, spawned,
        )
        .await?;
        if let Some(resets_at) = resumes_rate_limit {
            continue_interrupted_prompt(state, id, generation, resets_at).await;
        }
        Ok::<_, anyhow::Error>((generation, profile))
    }
    .await;
    let result = match (result, switch) {
        (Err(error), Some(switch)) if !agent_ran && failed_before_agent(&error) => {
            Err(undo_structured_switch(state, id, switch, error).await)
        }
        (result, _) => result,
    };
    match result {
        Ok((generation, profile)) => {
            tracing::info!(target: "session.restart", session = %id, view = "structured", reason, "session restarted");
            crate::server::runtime::session_mutation_response(
                state,
                id,
                Some(crate::daemon::RestartOutcome {
                    lifecycle_generation: generation,
                    profile,
                    target: None,
                    prior_session_id: None,
                    resume_command: None,
                }),
            )
            .await
        }
        Err(error) => {
            if let Some(response) = lifecycle_rejection(state, &error) {
                return keep_carry_failure(state, id, &error, response).await;
            }
            if error.is::<crate::session::conversation_carry::CarryFailed>() {
                tracing::warn!(target: "http.api.sessions", session = %id, error = %format_args!("{error:#}"), "structured restart failed");
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "start_failed",
                    carry_failure_message(state, id).await,
                );
            }
            if let Some(response) = sandbox_migration_response(state, id, &error).await {
                return response;
            }
            if let Some(crate::acp::supervisor::SupervisorError::Acp(failure)) =
                error.downcast_ref::<crate::acp::supervisor::SupervisorError>()
            {
                if matches!(failure, crate::acp::acp_client::AcpError::AuthRequired(_)) {
                    tracing::warn!(target: "http.api.sessions", session = %id, %error, "structured restart failed: the agent is not logged in");
                    return api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        AGENT_AUTH_FAILED,
                        "The agent could not authenticate: Authentication required",
                    );
                }
                if let crate::acp::acp_client::AcpError::RateLimited(info) = failure {
                    tracing::warn!(target: "http.api.sessions", session = %id, %error, "structured restart failed: the agent is rate limited");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": AGENT_RATE_LIMITED,
                            "message": "The agent is rate limited",
                            "status": info.status,
                            "resets_at": info.resets_at,
                            "kind": info.kind,
                        })),
                    )
                        .into_response();
                }
            }
            tracing::warn!(target: "http.api.sessions", session = %id, error = %format_args!("{error:#}"), "structured restart failed");
            if error.is::<SwitchUndone>() {
                return crate::server::api::api_error_with_code_header(
                    ApiErrorCode::StartFailed,
                    crate::server::api::switch_undone_text(id, "agent", &error),
                );
            }
            if let Some(response) = crate::server::api::container_kept_response(&error) {
                return response;
            }
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "start_failed",
                "Structured restart failed",
            )
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentPreparation {
    Start,
    Restart,
    Ensure,
}

#[derive(Clone, Copy)]
enum RestartOrigin {
    Explicit,
    StartupRecovery,
    /// An automatic account failover decided on this event-log head and lifecycle generation.
    Failover {
        park_seq: u64,
        generation: u64,
    },
}

fn restart_reason(
    origin: RestartOrigin,
    body: Option<&crate::daemon::RestartSessionBody>,
) -> &'static str {
    match (origin, body) {
        (RestartOrigin::StartupRecovery, _) => "startup_recovery",
        (RestartOrigin::Failover { .. }, _) => "failover",
        (_, Some(body)) if body.discard_sandbox_container => "recreate_container",
        _ => "user",
    }
}

pub(super) async fn prepare_agent_session(
    state: Arc<AppState>,
    id: String,
    body: Result<
        Option<Json<crate::daemon::StartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
    preparation: AgentPreparation,
    restart: Option<Arc<crate::daemon::RestartSessionBody>>,
) -> axum::response::Response {
    // Keep the launch state off the caller's stack during response projection.
    Box::pin(prepare_agent_session_inner(
        state,
        id,
        body,
        None,
        preparation,
        restart,
        None,
        RestartOrigin::Explicit,
        None,
        None,
    ))
    .await
}

pub(super) async fn prepare_agent_session_for_send(
    state: Arc<AppState>,
    id: String,
    admission: Arc<super::send::SendAdmission>,
) -> axum::response::Response {
    Box::pin(prepare_agent_session_inner(
        state,
        id,
        Ok(None),
        None,
        AgentPreparation::Ensure,
        None,
        None,
        RestartOrigin::Explicit,
        None,
        Some(admission),
    ))
    .await
}

/// Error code of a restart whose agent refused to start for want of a login.
const AGENT_AUTH_FAILED: &str = "agent_auth_failed";

/// Error code of a restart whose agent refused to start on a rate limit.
pub(in crate::server::api) const AGENT_RATE_LIMITED: &str = "agent_rate_limited";

fn rate_limit_of(body: &serde_json::Value) -> Option<crate::acp::state::RateLimitInfo> {
    Some(crate::acp::state::RateLimitInfo {
        status: body["status"].as_str()?.to_owned(),
        resets_at: body["resets_at"]
            .as_str()
            .and_then(|at| crate::time::Timestamp::parse_rfc3339(at).ok()),
        kind: body["kind"].as_str()?.to_owned(),
    })
}

/// Why a failover swap did not happen.
#[derive(Debug, Clone)]
pub(crate) struct FailoverError {
    /// A retry cannot help for this park: the swap is refused by design.
    /// Anything else (a worker that was still stopping, a failed spawn, a log head that moved
    /// without ending the park) may clear by itself.
    pub permanent: bool,
    /// The target account's agent refused to start for want of a login.
    pub target_auth_failed: bool,
    /// The target account's agent refused to start on a rate limit of its own.
    pub target_rate_limit: Option<crate::acp::state::RateLimitInfo>,
    pub message: String,
}

impl FailoverError {
    fn from_response(status: StatusCode, body: Option<&serde_json::Value>) -> Self {
        let code = body
            .and_then(|body| body["error"].as_str())
            .unwrap_or_default();
        let message = body
            .and_then(|body| body["message"].as_str())
            .unwrap_or("no detail");
        Self {
            permanent: code == "account_swap_unavailable",
            target_auth_failed: code == AGENT_AUTH_FAILED,
            target_rate_limit: (code == AGENT_RATE_LIMITED)
                .then(|| body.and_then(rate_limit_of))
                .flatten(),
            message: format!("{status}: {message}"),
        }
    }
}

/// Switch a rate-limit-parked structured session to another account of the same agent,
/// continuing the interrupted prompt. `expected_seq` is the event-log head the failover
/// decision read: under the submission authority and the instance lock, the swap proceeds only
/// if the session is still parked on that head with no worker, so a prompt, a manual resume or
/// the timed auto-resume that landed meanwhile wins and nothing is sent twice. `generation` is
/// the row's lifecycle generation at the decision: a stop that landed since is the owner's and
/// is never consumed.
pub(crate) async fn failover_account_swap(
    state: &Arc<AppState>,
    id: &str,
    tool: &str,
    expected_seq: u64,
    generation: u64,
) -> Result<(), FailoverError> {
    failover_account_swap_with(state, id, tool, expected_seq, generation, async {}).await
}

/// `after_restart` runs once the restart returned, before the failure is handled: the point
/// where another lifecycle operation can complete.
pub(super) async fn failover_account_swap_with(
    state: &Arc<AppState>,
    id: &str,
    tool: &str,
    expected_seq: u64,
    generation: u64,
    after_restart: impl std::future::Future<Output = ()>,
) -> Result<(), FailoverError> {
    let claim = Arc::new(FailoverClaim::default());
    let response = Box::pin(prepare_agent_session_inner(
        state.clone(),
        id.to_owned(),
        Ok(None),
        None,
        AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            tool: Some(tool.to_owned()),
            require_account_carry: true,
            ..Default::default()
        })),
        None,
        RestartOrigin::Failover {
            park_seq: expected_seq,
            generation,
        },
        Some(claim.clone()),
        None,
    ))
    .await;
    after_restart.await;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let found = claim.found.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(before) = found {
        let owned = claim
            .owned_generation
            .load(std::sync::atomic::Ordering::Acquire);
        restore_account(state, id, tool, before, owned).await;
    }
    Err(FailoverError::from_response(status, body.as_ref()))
}

/// What an account swap's restart records under its own locks, for the rollback to read: the row's
/// account as the restart found it, and the newest generation the restart reserved (0 when none).
#[derive(Default)]
struct FailoverClaim {
    found: std::sync::Mutex<Option<AccountIdentity>>,
    owned_generation: std::sync::atomic::AtomicU64,
}

/// What names the account a row runs as: its tool and the stores its conversation resumes from.
struct AccountIdentity {
    tool: String,
    detect_as: String,
    agent_name: Option<String>,
    account_pinned: bool,
    agent_session_binding: Option<crate::session::ConversationBinding>,
    resume_binding: Option<crate::session::ConversationBinding>,
}

impl AccountIdentity {
    fn of(row: &Instance) -> Self {
        Self {
            tool: row.tool.clone(),
            detect_as: row.detect_as.clone(),
            agent_name: row.agent_name.clone(),
            account_pinned: row.account_pinned,
            agent_session_binding: row.agent_session_binding.clone(),
            resume_binding: row.resume_binding.clone(),
        }
    }
}

/// A swap that failed leaves the row as it was found. The restart marks the row idle-dormant
/// before the swap runs, and that marker alone keeps the reaper from retrying or resuming the
/// park, so it is always cleared. A row that already took the new account gets the old one
/// back too: left behind, it would resolve to the new account's config root, and the next
/// limit it hits on the old account would be recorded against the new one. Only the swap's own
/// writes are undone: `owned_generation` is the newest generation the swap itself reserved,
/// recorded under the locks of its own operation (0 when it reserved none), and the durable
/// update applies only to a row still at it. A row that has a worker, or that another stop or
/// restart advanced meanwhile, was moved on by someone else.
async fn restore_account(
    state: &Arc<AppState>,
    id: &str,
    target: &str,
    before: AccountIdentity,
    owned_generation: u64,
) {
    if owned_generation == 0 {
        return;
    }
    let lock = state.instance_lock(id).await;
    let _guard = lock.lock().await;
    let profile = {
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| row.id == id) else {
            return;
        };
        let on_target =
            row.tool == target && (before.tool != target || row.agent_name != before.agent_name);
        // A write drops the runtime `last_error`: leave a row with nothing to undo alone.
        if !on_target && row.idle_dormant_since.is_none() {
            return;
        }
        row.source_profile.clone()
    };
    if state.acp_supervisor.is_running(id).await {
        return;
    }
    let worker_state = state.clone();
    let session = id.to_owned();
    let target = target.to_owned();
    let restored = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use crate::session::SessionStore;
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &profile,
            Some(session.clone()),
        )?;
        (&native as &dyn SessionStore).update(|rows, _| {
            let Some(row) = rows.iter_mut().find(|row| row.id == session) else {
                return Ok(());
            };
            if row.lifecycle_generation != owned_generation {
                return Ok(());
            }
            row.idle_dormant_since = None;
            if row.tool == target && (before.tool != target || row.agent_name != before.agent_name)
            {
                row.tool = before.tool;
                row.detect_as = before.detect_as;
                row.agent_name = before.agent_name;
                row.account_pinned = before.account_pinned;
                row.agent_session_binding = before.agent_session_binding;
                row.resume_binding = before.resume_binding;
            }
            Ok(())
        })
    })
    .await;
    if let Err(error) = restored
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
    {
        tracing::warn!(target: "http.api.sessions", session = %id, %error, "could not restore the account after a failed failover swap");
    }
}

pub(crate) async fn recovery_restart(
    state: Arc<AppState>,
    id: String,
    expected_generation: u64,
) -> axum::response::Response {
    Box::pin(prepare_agent_session_inner(
        state,
        id,
        Ok(None),
        None,
        AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            bound_hooks: true,
            ..Default::default()
        })),
        Some(expected_generation),
        RestartOrigin::StartupRecovery,
        None,
        None,
    ))
    .await
}

fn check_agent_preparation_row(
    row: &Instance,
    now: crate::time::Timestamp,
) -> Result<(), LifecycleTargetError> {
    row.ensure_startable()
        .map_err(LifecycleTargetError::Blocked)?;
    row.require_sandbox_cleanup_resolved()?;
    if matches!(row.status, Status::Creating | Status::Deleting)
        || row.has_fresh_lifecycle_reservation(now)
    {
        return Err(LifecycleTargetError::Busy);
    }
    Ok(())
}

fn check_preparation_observation(row: &Instance, snapshot: &Instance) -> anyhow::Result<()> {
    anyhow::ensure!(
        row.created_at == snapshot.created_at
            && row.lifecycle_generation == snapshot.lifecycle_generation
            && row.title == snapshot.title
            && row.tool == snapshot.tool
            && row.command == snapshot.command
            && row.terminal_handoff.is_some() == snapshot.terminal_handoff.is_some()
            && row.unproven_native_birth_generation == snapshot.unproven_native_birth_generation
            && row.active_execution == snapshot.active_execution
            && snapshot.conversation_state().matches(row),
        crate::session::LifecycleReservationError::Superseded
    );
    Ok(())
}

fn check_terminal_launch_target(
    row: &Instance,
    profile: &str,
    expected_profile: Option<&str>,
) -> Result<(), LifecycleTargetError> {
    if expected_profile.is_some_and(|expected| row.is_structured() || profile != expected) {
        return Err(LifecycleTargetError::TerminalTargetStale);
    }
    Ok(())
}

fn check_restart_batch_target(
    row: &Instance,
    generation: Option<u64>,
) -> Result<(), LifecycleTargetError> {
    if generation.is_some_and(|generation| {
        generation != row.lifecycle_generation || !super::restart_all::eligible(row)
    }) {
        return Err(LifecycleTargetError::TerminalTargetStale);
    }
    Ok(())
}

fn check_restart_batch_admission(row: &Instance, generation: Option<u64>) -> anyhow::Result<()> {
    check_restart_batch_target(row, generation)?;
    row.require_sandbox_cleanup_resolved()?;
    if generation.is_some() && row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) {
        return Err(super::restart_all::TargetBusy.into());
    }
    Ok(())
}

struct GuardedStart {
    profile: String,
    local_owner: bool,
    import: Option<Arc<ImportLaunchIdentity>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ImportLaunchIdentity {
    profile: super::maintenance::BoundProfile,
    generation: u64,
    fingerprint: [u8; 32],
}

impl ImportLaunchIdentity {
    pub(super) fn new(
        row: &Instance,
        profile: super::maintenance::BoundProfile,
    ) -> serde_json::Result<Self> {
        Ok(Self {
            profile,
            generation: row.lifecycle_generation,
            fingerprint: Self::fingerprint(row)?,
        })
    }

    fn fingerprint(row: &Instance) -> serde_json::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};

        // Carry the selection without repeating potentially long paths in the request.
        let encoded = serde_json::to_vec(&(
            row.created_at,
            &row.title,
            &row.project_path,
            row.conversation_state(),
        ))?;
        Ok(Sha256::digest(encoded).into())
    }

    fn check(
        &self,
        store: &dyn crate::session::SessionStore,
        row: &Instance,
        generation: u64,
    ) -> Result<(), LifecycleTargetError> {
        if self.profile.verify(store.storage()).is_err()
            || row.lifecycle_generation != generation
            || row.is_structured()
            || Self::fingerprint(row).ok() != Some(self.fingerprint)
        {
            return Err(LifecycleTargetError::TerminalTargetStale);
        }
        Ok(())
    }
}

pub(super) async fn start_imported_session(
    state: Arc<AppState>,
    id: String,
    profile: String,
    target: ImportLaunchIdentity,
    size: Option<crate::daemon::TerminalSize>,
) -> axum::response::Response {
    Box::pin(prepare_agent_session_inner(
        state,
        id,
        Ok(Some(Json(crate::daemon::StartSessionBody {
            size,
            ..Default::default()
        }))),
        Some(GuardedStart {
            profile,
            local_owner: true,
            import: Some(Arc::new(target)),
        }),
        AgentPreparation::Start,
        None,
        None,
        RestartOrigin::Explicit,
        None,
        None,
    ))
    .await
}

fn managed_resume_refusal(cause: crate::session::ManagedResumeCause) -> axum::response::Response {
    let mut response = crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::ManagedResumeRefused(cause),
        cause.message(),
    );
    response.headers_mut().insert(
        crate::daemon::MANAGED_RESUME_CAUSE_HEADER,
        axum::http::HeaderValue::from_static(cause.as_str()),
    );
    if let crate::session::ManagedResumeCause::UnsupportedManagedArguments(Some(selector)) = cause {
        response.headers_mut().insert(
            crate::daemon::MANAGED_RESUME_ARGUMENT_HEADER,
            axum::http::HeaderValue::from_static(selector),
        );
    }
    response
}

#[allow(clippy::too_many_arguments)]
async fn prepare_agent_session_inner(
    state: Arc<AppState>,
    id: String,
    body: Result<
        Option<Json<crate::daemon::StartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
    guarded_start: Option<GuardedStart>,
    preparation: AgentPreparation,
    restart: Option<Arc<crate::daemon::RestartSessionBody>>,
    expected_generation: Option<u64>,
    restart_origin: RestartOrigin,
    failover_claim: Option<Arc<FailoverClaim>>,
    send_admission: Option<Arc<super::send::SendAdmission>>,
) -> axum::response::Response {
    if preparation == AgentPreparation::Ensure && state.cityhall_mode {
        return crate::server::api::cityhall_response();
    }
    if state.read_only && preparation == AgentPreparation::Ensure {
        return super::ensure::agent_target_response(&state, &id, None, None, None, false).await;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let only_if_running = matches!(&body, Ok(Some(Json(body))) if body.only_if_running);
    if only_if_running && preparation == AgentPreparation::Ensure {
        return super::ensure::agent_target_response(&state, &id, None, None, None, true).await;
    }
    let report_start = guarded_start.is_some();
    let local_start_owner = guarded_start
        .as_ref()
        .is_some_and(|start| start.local_owner);
    let guarded_restart = restart
        .as_ref()
        .and_then(|body| body.expected_terminal_profile.as_ref());
    let report_restart = guarded_restart.is_some();
    let batch_generation = expected_generation.filter(|_| report_restart);
    let (start_profile, imported) = guarded_start
        .map(|start| (Some(start.profile), start.import))
        .unwrap_or_default();
    let expected_terminal_profile = start_profile.or_else(|| guarded_restart.cloned());
    if let Some(body) = restart
        .as_deref()
        .filter(|_| matches!(restart_origin, RestartOrigin::Explicit))
    {
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .cloned();
        if batch_generation.is_some() && row.is_none() {
            return lifecycle_rejection(&state, &LifecycleTargetError::TerminalTargetStale.into())
                .unwrap_or_else(|| StatusCode::CONFLICT.into_response());
        }
        if let Some(error) = row.as_ref().and_then(|row| {
            check_restart_batch_target(row, batch_generation)
                .err()
                .or_else(|| {
                    check_terminal_launch_target(
                        row,
                        &row.source_profile,
                        guarded_restart.map(String::as_str),
                    )
                    .err()
                })
        }) {
            return lifecycle_rejection(&state, &error.into())
                .unwrap_or_else(|| StatusCode::CONFLICT.into_response());
        }
        // Before the sandbox login admission, which can run the `before_start` hook.
        // A shelved row keeps its own refusal (#4116), decided further down.
        if let Some(message) = row
            .as_ref()
            .filter(|row| row.ensure_startable().is_ok())
            .and_then(|row| host_only_refusal(row, body))
        {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::HostOnlyAgentInSandbox,
                format!("{message} Nothing changed."),
            );
        }
        if let Some(response) =
            admit_restart_sandbox_login(&state, &id, body, batch_generation).await
        {
            return response;
        }
    }
    #[cfg(test)]
    launch_hook_gate::pause(&id, launch_hook_gate::Stage::BeforeLocks).await;
    let namespace = state.profile_namespace.clone().read_owned().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Some(submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return if state.cityhall_mode {
            crate::server::api::cityhall_response()
        } else {
            crate::server::api::session_not_found()
        };
    };
    let lock = state.instance_lock(&id).await;
    let guard = lock.clone().lock_owned().await;
    let mut instance = {
        let instances = state.instances.read().await;
        let Some(instance) = instances.iter().find(|row| row.id == id) else {
            return if state.cityhall_mode {
                crate::server::api::cityhall_response()
            } else {
                crate::server::api::session_not_found()
            };
        };
        instance.clone()
    };
    if preparation == AgentPreparation::Ensure && instance.is_structured() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let RestartOrigin::Failover {
        park_seq: expected_seq,
        generation,
    } = restart_origin
    {
        // Idle reaping and status polling stop or dormant a row without bumping its generation,
        // so the status checks are not covered by the comparison.
        if instance.lifecycle_generation != generation
            || instance.status == Status::Stopped
            || instance.is_idle_dormant()
        {
            return api_error(
                StatusCode::CONFLICT,
                "park_changed",
                "The session was stopped or restarted since the failover was decided".to_string(),
            );
        }
        let store = Arc::clone(&state.acp_event_store);
        let probe_id = id.clone();
        let still_parked = tokio::task::spawn_blocking(move || {
            store.rate_limit_park(&probe_id).is_some()
                && store.highest_seq(&probe_id) == expected_seq
        })
        .await
        .unwrap_or(false);
        if !still_parked || state.acp_supervisor.is_running(&id).await {
            return api_error(
                StatusCode::CONFLICT,
                "park_changed",
                "The session moved on since the failover was decided".to_string(),
            );
        }
    }
    // The account the rollback returns to is the one found under these locks: a restart
    // that changed it since the swap was decided is not this swap's to undo.
    if let Some(claim) = &failover_claim {
        *claim.found.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(AccountIdentity::of(&instance));
    }
    if state.cityhall_mode && !instance.is_structured() {
        return crate::server::api::cityhall_response();
    }
    // #4116: a shelved row refuses every start path with its own code, decided on
    // the row this request reloaded. It answers before the lifecycle reservation,
    // before the store write that would report it missing, and before the
    // pre-launch hooks, so a shelved row never comes back `lifecycle_busy` or
    // `not_found`. The write below still rechecks the row under the lock, for a
    // peer that shelves it while this request waits.
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if let Err(blocked) = instance.require_sandbox_cleanup_resolved() {
        return crate::server::api::api_error_with_code_header(blocked.code(), blocked.to_string());
    }
    let body = match body {
        Ok(body) => body.map(|Json(body)| body).unwrap_or_default(),
        Err(rejection) => return rejection.into_response(),
    };
    if let Err(error) = check_terminal_launch_target(
        &instance,
        &instance.source_profile,
        expected_terminal_profile.as_deref(),
    ) {
        return lifecycle_rejection(&state, &error.into())
            .unwrap_or_else(|| StatusCode::CONFLICT.into_response());
    }
    if let Some(target) = restart.as_ref().and_then(|body| body.profile.as_deref()) {
        if !state
            .canonical_metadata
            .read()
            .await
            .profiles
            .iter()
            .any(|profile| profile.name == target)
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                "profile_not_found",
                format!("Profile '{target}' does not exist"),
            );
        }
    }
    // A refused swap must not first consume a stop's resume authority below; the durable row is
    // checked again under the locks before the worker stops.
    if let Some(message) = restart
        .as_ref()
        .and_then(|body| account_swap_refusal(&instance, body))
    {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::AccountSwapUnavailable,
            message,
        );
    }
    // Failover is excluded: the reaper never picks a stopped or dormant row, so one found here
    // is an owner stop that automatic work must not consume.
    let mut pending_resume = None;
    if instance.is_structured()
        && matches!(restart_origin, RestartOrigin::Explicit)
        && (instance.status == Status::Stopped || instance.is_idle_dormant())
    {
        (instance, pending_resume) =
            match begin_structured_resume(&state, instance, restart.clone()).await {
                Ok(resumed) => resumed,
                Err(refused) => return refused.into_response(&state),
            };
    }
    let structured = instance.is_structured();
    if structured && restart.is_some() {
        let worker_state = state.clone();
        let candidate = instance.clone();
        let restart_body = restart.clone().expect("restart body");
        #[cfg(test)]
        launch_hook_gate::pause(&id, launch_hook_gate::Stage::BeforeReservation).await;
        let reserved = tokio::task::spawn_blocking(move || {
            reserve_structured_restart(
                worker_state,
                &candidate,
                expected_generation,
                &restart_body,
                restart_origin,
                pending_resume,
            )
        })
        .await;
        let (native, reserved) = match reserved {
            Ok(Ok(reserved)) => reserved,
            Ok(Err(error)) => {
                return launch_rejection(&state, &error, false)
                    .unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        if let Some(claim) = &failover_claim {
            claim.owned_generation.store(
                reserved.lifecycle_generation,
                std::sync::atomic::Ordering::Release,
            );
        }
        let deadline = std::time::Duration::from_secs(5);
        let stopped = if crate::server::api::acp::rate_limit_resume_probe(&state, &id)
            .await
            .is_some()
        {
            state
                .acp_supervisor
                .shutdown_parked_and_wait(&id, deadline)
                .await
        } else {
            state.acp_supervisor.shutdown_and_wait(&id, deadline).await
        };
        let released = tokio::task::spawn_blocking(move || {
            (&native as &dyn crate::session::SessionStore).update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == reserved.id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    row.lifecycle_reservation_is_owned(
                        LifecycleOperation::Launch,
                        reserved.lifecycle_generation
                    ),
                    crate::session::LifecycleReservationError::Superseded
                );
                row.release_lifecycle_reservation_if_owned(
                    LifecycleOperation::Launch,
                    reserved.lifecycle_generation,
                );
                row.idle_dormant_since = Some(crate::time::Timestamp::now());
                Ok(row.clone())
            })
        })
        .await;
        instance = match released {
            Ok(Ok(instance)) => instance,
            _ => return StatusCode::CONFLICT.into_response(),
        };
        if let Err(error) = stopped {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "structured restart did not prove teardown");
            return StatusCode::CONFLICT.into_response();
        }
    }
    #[cfg(test)]
    launch_hook_gate::pause(&id, launch_hook_gate::Stage::AfterTeardown).await;
    let size = restart
        .as_ref()
        .and_then(|body| body.size.as_ref())
        .or(body.size.as_ref())
        .map(|size| (size.cols.get(), size.rows.get()));
    let expected_restart_generation = (instance.is_structured() && restart.is_some())
        .then_some(instance.lifecycle_generation)
        .or(expected_generation);
    let worker_restart = restart.clone();
    let explicit_restart = matches!(restart_origin, RestartOrigin::Explicit);
    let worker_state = state.clone();
    let worker_claim = failover_claim.clone();
    let worker_send = send_admission.clone();
    let worker_import = imported.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        use crate::session::SessionStore;
        // A dropped request must not release ownership during a shell move.
        let _namespace = namespace;
        let _submission = submission;
        let _guard = guard;
        let profile = instance.source_profile.clone();
        let mut native = crate::server::session_store::NativeSessionStore::open(
            worker_state.clone(),
            &profile,
            Some(instance.id.clone()),
        )?;
        native.configuration(Some(&profile))?;
        let identity = worker_restart
            .as_ref()
            .map(|_| crate::session::acquire_session_identity_lock())
            .transpose()?;
        let title_lock = crate::session::acquire_session_title_lock(&instance.id)?;
        let mut lifecycle_lock = native
            .storage()
            .acquire_instance_lifecycle_lock(&instance.id)?;
        let target = worker_restart
            .as_ref()
            .and_then(|body| body.profile.as_deref())
            .filter(|target| *target != profile);
        let target_native = target
            .map(|target| {
                let store = crate::server::session_store::NativeSessionStore::open(
                    worker_state.clone(),
                    target,
                    Some(instance.id.clone()),
                )?;
                store.configuration(Some(target))?;
                Ok::<_, anyhow::Error>(store)
            })
            .transpose()?;
        let mut outgoing = instance.clone();
        if worker_restart.is_some() {
            // A row missing from the store and a reservation this row no longer
            // owns are one error here; only the first is a session that is gone,
            // so a peer that purged it while this request waited must not be
            // told the lifecycle is busy. The extra read runs on that path
            // alone. Mirrors `acquire_auxiliary_locks_in`.
            if let Err(error) = outgoing.reconcile_from_store(&native) {
                if matches!(
                    error.downcast_ref::<crate::session::LifecycleReservationError>(),
                    Some(crate::session::LifecycleReservationError::Superseded)
                ) && native.load()?.iter().all(|row| row.id != instance.id)
                {
                    return Err(crate::session::SessionGone.into());
                }
                return Err(error);
            }
            check_restart_batch_admission(&outgoing, batch_generation)?;
            if let Some(expected) = expected_restart_generation {
                anyhow::ensure!(
                    outgoing.lifecycle_generation == expected,
                    crate::session::LifecycleReservationError::Superseded
                );
            }
        }
        let mut revival = if worker_restart.is_some() && !outgoing.is_structured() {
            outgoing.capture_exclusive_revival_target()?
        } else {
            None
        };
        if let Some(body) = &worker_restart {
            account_swap_precondition(&outgoing, body)
                .map_err(LifecycleTargetError::AccountSwapRefused)?;
            // The launch runs under the target profile.
            let auto_resume = target_native
                .as_ref()
                .unwrap_or(&native)
                .configuration(Some(target.unwrap_or(&profile)))?
                .session
                .auto_resume_on_restart;
            if let Some(message) =
                terminal_resume_refusal(body, outgoing.is_structured(), auto_resume)
            {
                return Err(LifecycleTargetError::AccountSwapRefused(message).into());
            }
        }
        let launched = crate::session::conversation_carry::launched_account(&outgoing).is_some();
        let mut park_reason = "the tool doesn't change";
        let (account_swap, mut conversation_carry) = match worker_restart
            .as_ref()
            .and_then(|body| body.tool.as_deref())
        {
            Some(tool) if changes_account(&outgoing, tool) => {
                match crate::session::conversation_carry::classify_restart(
                    &outgoing,
                    target.unwrap_or(&profile),
                    tool,
                    worker_restart
                        .as_ref()
                        .and_then(|body| body.command_override.as_deref()),
                ) {
                    crate::session::conversation_carry::ToolSwap::KeepConversation(carry) => {
                        (true, carry)
                    }
                    crate::session::conversation_carry::ToolSwap::Park(reason) => {
                        park_reason = reason;
                        (false, None)
                    }
                }
            }
            _ => (false, None),
        };
        // One classification decides both the refusal and the carry.
        if let Some(body) = worker_restart
            .as_ref()
            .filter(|body| body.require_account_carry)
        {
            if !account_swap {
                let tool = body.tool.as_deref().unwrap_or_default();
                return Err(LifecycleTargetError::AccountSwapRefused(park_refusal(
                    &outgoing.id,
                    tool,
                    park_reason,
                ))
                .into());
            }
            if let Some(carry) = conversation_carry.as_mut() {
                carry.require();
            }
        }
        let mut replaced = ReplacedLaunch::default();
        if let Some(body) = &worker_restart {
            let mut probe = outgoing.clone();
            if let Some(target) = target {
                probe.source_profile = target.into();
            }
            // The early check ran on an unlocked row and a profile that may have changed since.
            if explicit_restart {
                // A row a peer shelved since the early check keeps its own refusal.
                probe
                    .ensure_startable()
                    .map_err(LifecycleTargetError::Blocked)?;
                if let Some(message) = host_only_refusal(&probe, body) {
                    // A structured worker was stopped before this check.
                    return Err(if instance.is_structured() {
                        LifecycleTargetError::HostOnlyRefusedAfterStop(message)
                    } else {
                        LifecycleTargetError::HostOnlyRefused(format!("{message} Nothing changed."))
                    }
                    .into());
                }
            }
            admit_restart(
                &mut probe,
                body,
                account_swap,
                launched,
                batch_generation.is_some(),
            )?;
            // A restart that substitutes a startup turn supplies one the conversation has not
            // received, so this launch must still deliver it. An edit that keeps the same turn
            // and changes only flags (`--model haiku 'fix it'` to `--model sonnet 'fix it'`)
            // supplies nothing new: the relaunch still drops the turn it already delivered. The
            // launches are compared whole, so moving that turn between the two fields is not a
            // replacement either. Only a launch whose agent declares startup turns reads a
            // positional word as one: another agent's option values are not startup turns.
            if let Some(declared) = probe.startup_turns() {
                let outgoing_command = outgoing.get_tool_command();
                let default_command = outgoing.get_default_tool_command();
                let outgoing_declared = outgoing.startup_turns().unwrap_or_default();
                let outgoing_launch = match &outgoing.launched_startup_turns {
                    Some(turns) => crate::session::capture::PreviousLaunch::Recorded(turns),
                    None => crate::session::capture::PreviousLaunch::Declared(&outgoing_declared),
                };
                replaced = replaced_launch_fields(
                    (outgoing_command.as_ref(), outgoing.extra_args.as_str()),
                    &outgoing.command,
                    default_command.as_ref(),
                    body,
                    outgoing_launch,
                    &declared,
                );
                // A tool swap parks this conversation and restores another, which a shared prefix
                // with the outgoing launch does not show received those turns.
                let repair = launched && body.tool.as_ref() == Some(&outgoing.tool);
                if (probe.tool != outgoing.tool || repair) && !account_swap {
                    for turns in [
                        &mut replaced.delivered_extra_args,
                        &mut replaced.delivered_command,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        turns.clear();
                    }
                }
            }
            if probe.is_sandboxed() && !instance.is_structured() {
                // Strictly, on what the session holds under these locks (the hook was resolved
                // before them), and before anything below stops the agent or discards its
                // container. A structured session was checked before its worker was stopped.
                probe.ensure_sandbox_launchable_strict(
                    target_native
                        .as_ref()
                        .map_or(&native as &dyn crate::session::SessionStore, |target| {
                            target
                        }),
                )?;
                if switches_agent(&instance, body) {
                    probe.ensure_agent_can_change()?;
                }
            }
            if let Some(target_native) = &target_native {
                let rows = target_native.storage().load()?;
                if rows.iter().any(|row| row.id == outgoing.id)
                    || is_duplicate_session(rows.iter(), &probe.title, &probe.project_path, None)
                {
                    return Err(duplicate_session_error(&probe.title));
                }
            }
            // Capture using the outgoing tool/profile, before the atomic edit parks its SID.
            if !outgoing.is_structured() {
                outgoing.capture_before_restart_in(&native)?;
            }
        }
        let mut restart_before = None;
        let mut started = if let (Some(body), Some(target_native)) =
            (&worker_restart, target_native)
        {
            let mut moved = None;
            native.move_instances_to(
                &target_native,
                &[(outgoing.clone(), outgoing.clone())],
                &crate::session::GroupMovePlan::single(&outgoing.group_path, &outgoing.group_path),
                |existing, candidates| {
                    let candidate = &mut candidates[0];
                    if is_duplicate_session(
                        existing.iter(),
                        &candidate.title,
                        &candidate.project_path,
                        None,
                    ) {
                        return Err(duplicate_session_error(&candidate.title));
                    }
                    restart_before = Some(Box::new(candidate.clone()));
                    admit_restart(candidate, body, account_swap, launched, false)?;
                    moved = Some(candidate.clone());
                    Ok(())
                },
            )?;
            let destination_lock = target_native
                .storage()
                .acquire_instance_lifecycle_lock(&instance.id);
            let destination_lock = match destination_lock {
                Ok(lock) => lock,
                Err(error) => {
                    // The move recorded the replacement above and nothing launched yet, so
                    // put the previous values back: this restart delivered no turn.
                    if let Some(mut admitted) = moved.take() {
                        record_replaced_arguments(&mut admitted, &replaced);
                        let generation = admitted.lifecycle_generation;
                        let store: &dyn crate::session::SessionStore = &target_native;
                        restore_replaced_arguments(&mut admitted, generation, store);
                    }
                    return Err(error);
                }
            };
            lifecycle_lock = destination_lock;
            native = target_native;
            moved
        } else {
            let store: &dyn crate::session::SessionStore = &native;
            let terminal_start =
                preparation == AgentPreparation::Start && !instance.is_structured();
            let observation = if worker_restart.is_none() {
                let snapshot = store
                    .load()?
                    .into_iter()
                    .find(|row| row.id == instance.id)
                    .ok_or(LifecycleTargetError::Missing)?;
                if let Some(admission) = &worker_send {
                    admission.check(&native, &snapshot)?;
                }
                if expected_terminal_profile.is_some() {
                    snapshot.ensure_startable()?;
                    check_terminal_launch_target(
                        &snapshot,
                        &profile,
                        expected_terminal_profile.as_deref(),
                    )?;
                }
                if let Some(target) = &worker_import {
                    target.check(store, &snapshot, target.generation)?;
                }
                let observed = if !snapshot.is_structured()
                    && !worker_state.cityhall_mode
                    && snapshot.ensure_startable().is_ok()
                    && !matches!(snapshot.status, Status::Creating | Status::Deleting)
                    && !snapshot.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
                    && (terminal_start
                        || preparation == AgentPreparation::Ensure
                        || snapshot.status == Status::Stopped)
                {
                    let captured = if terminal_start {
                        snapshot.capture_terminal_start_target()
                    } else {
                        snapshot
                            .capture_revival_target()
                            .map(|target| (target, false))
                    };
                    let outcome = captured.and_then(|(target, ready)| {
                        if let Some(admission) = &worker_send {
                            anyhow::ensure!(
                                target.as_ref().map(|target| target.observation())
                                    == admission.pane.as_ref(),
                                crate::session::LifecycleReservationError::Superseded
                            );
                        }
                        let Some(live) = target
                            .as_ref()
                            .filter(|target| target.state != crate::tmux::utils::PaneProbe::Dead)
                        else {
                            return Ok((target, ready));
                        };
                        let pane = live.observation();
                        if !terminal_start
                            && super::ensure::captured_agent_ready(&snapshot, pane, false)?
                        {
                            return Ok((None, true));
                        }
                        if super::ensure::move_restored_shell_aside(&snapshot, &worker_state, pane)?
                        {
                            // The preserved shell is never a revival or input target.
                            return Ok((None, false));
                        }
                        if super::ensure::captured_agent_ready(&snapshot, pane, true)? {
                            return Ok((None, true));
                        }
                        Err(super::ensure::RestoredShellCollision.into())
                    });
                    if terminal_start && !matches!(&outcome, Ok((_, false))) {
                        // Validate a no-op or an inconclusive probe without writing the row.
                        let current = store
                            .load()?
                            .into_iter()
                            .find(|row| row.id == instance.id)
                            .ok_or(LifecycleTargetError::Missing)?;
                        check_agent_preparation_row(&current, crate::time::Timestamp::now())?;
                        check_terminal_launch_target(
                            &current,
                            &profile,
                            expected_terminal_profile.as_deref(),
                        )?;
                        check_preparation_observation(&current, &snapshot)?;
                        if let Some(target) = &worker_import {
                            target.check(store, &current, target.generation)?;
                        }
                        anyhow::ensure!(
                            !current.is_structured(),
                            crate::session::LifecycleReservationError::Superseded
                        );
                        return outcome.map(|_| None);
                    }
                    Some(outcome)
                } else {
                    None
                };
                Some((snapshot, observed))
            } else {
                None
            };
            store.update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == instance.id)
                    .ok_or(LifecycleTargetError::Missing)?;
                if worker_state.cityhall_mode && !row.is_structured() {
                    return Err(LifecycleTargetError::CityHall.into());
                }
                if let Some(admission) = &worker_send {
                    admission.check(&native, row)?;
                }
                if let Some(body) = &worker_restart {
                    check_restart_batch_admission(row, batch_generation)?;
                    check_terminal_launch_target(
                        row,
                        &profile,
                        expected_terminal_profile.as_deref(),
                    )?;
                    restart_before = Some(Box::new(row.clone()));
                    row.source_profile.clone_from(&profile);
                    admit_restart(
                        row,
                        body,
                        account_swap,
                        launched,
                        batch_generation.is_some(),
                    )?;
                    return Ok(Some(row.clone()));
                }
                let now = crate::time::Timestamp::now();
                if row.is_structured() {
                    anyhow::ensure!(
                        row.lifecycle_generation == instance.lifecycle_generation,
                        crate::session::LifecycleReservationError::Superseded
                    );
                }
                check_agent_preparation_row(row, now)?;
                check_terminal_launch_target(row, &profile, expected_terminal_profile.as_deref())?;
                if let Some(target) = &worker_import {
                    target.check(store, row, target.generation)?;
                }
                if preparation == AgentPreparation::Start {
                    anyhow::ensure!(
                        row.is_structured() == instance.is_structured(),
                        crate::session::LifecycleReservationError::Superseded
                    );
                }
                if preparation == AgentPreparation::Ensure {
                    anyhow::ensure!(
                        !row.is_structured(),
                        "Structured sessions have no agent pane"
                    );
                } else if !terminal_start && row.status != Status::Stopped {
                    return Ok(None);
                }
                if !row.is_structured() {
                    let (snapshot, observed) =
                        observation.ok_or(crate::session::LifecycleReservationError::Superseded)?;
                    check_preparation_observation(row, &snapshot)?;
                    let (target, ready) =
                        observed.ok_or(crate::session::LifecycleReservationError::Superseded)??;
                    if ready {
                        return Ok(None);
                    }
                    revival = target;
                }
                crate::session::config::enforce_sandbox(row.is_sandboxed())?;
                let generation = row.try_acquire_lifecycle_reservation(
                    LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    now,
                )?;
                row.idle_dormant_since = None;
                row.set_idle_entry(None);
                row.last_error.clear();
                row.last_error_evidence = None;
                if row.is_structured() {
                    row.status = Status::Idle;
                    row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                    return Ok(None);
                }
                row.status = Status::Starting;
                Ok(Some(row.clone()))
            })?
        };
        let Some(mut started) = started.take() else {
            return Ok(None);
        };
        let restart_admission = restart_before.map(|before| (before, Box::new(started.clone())));
        if let Some(claim) = &worker_claim {
            claim.owned_generation.store(
                started.lifecycle_generation,
                std::sync::atomic::Ordering::Release,
            );
        }
        // The final capture can move an unbound id, so the copy follows the admitted row's ids.
        if let Some(carry) = conversation_carry.as_mut() {
            carry.retarget(crate::session::conversation_carry::conversation_ids(
                &started,
            ));
        }
        started.source_profile = native.storage().profile().to_owned();
        started.file_watch = Some(worker_state.file_watch.clone());
        // Only a launch that creates its pane settles that it delivered the replacement: one
        // that fails before that puts the superseded fields back.
        crate::server::reload::merge_runtime_fields(outgoing, &mut started);
        record_replaced_arguments(&mut started, &replaced);
        let store: &dyn crate::session::SessionStore = &native;
        let reservation_generation = started.lifecycle_generation;
        // Everything from here to the pane runs after the row recorded the replaced arguments,
        // so a failure must put them back: nothing delivered that prompt and a retry of the
        // same restart still owes it.
        use crate::session::OldContainer;
        let old_container = match worker_restart.as_ref() {
            Some(body) if body.discard_sandbox_container => OldContainer::Discard,
            Some(body) if switches_agent(&instance, body) => OldContainer::Replace {
                built_for: instance.container_agent_identity().ok(),
            },
            _ => OldContainer::Keep,
        };
        let switching =
            matches!(old_container, OldContainer::Replace { .. }) && started.is_sandboxed();
        let mut set_aside = false;
        if old_container != OldContainer::Keep && started.is_structured() {
            match started.clear_reserved_restart_container(
                store,
                reservation_generation,
                old_container.clone(),
            ) {
                Ok(aside) => set_aside = aside,
                Err(mut error) => {
                    if let (true, Some(admission)) = (switching, &restart_admission) {
                        error = undo_failed_switch(store, admission, Status::Error, error).0;
                    }
                    restore_replaced_arguments(&mut started, reservation_generation, store);
                    return Err(error);
                }
            }
        }
        #[cfg(test)]
        if old_container != OldContainer::Keep && started.is_sandboxed() && !started.is_structured()
        {
            tokio::runtime::Handle::current().block_on(launch_hook_gate::pause(
                &started.id,
                launch_hook_gate::Stage::BeforeSandboxRetirement,
            ));
        }
        let mut reservation = match started.prepare_reserved_launch_hooks(
            store,
            worker_restart.is_none(),
            old_container.clone(),
            crate::session::LaunchReservation {
                generation: reservation_generation,
                revival,
                title_lock,
                lifecycle_lock,
            },
        ) {
            Ok(reservation) => reservation,
            Err(mut error) => {
                if error.is::<crate::session::LaunchIndeterminateCause>() || switching {
                    let undo = restart_admission
                        .as_ref()
                        .filter(|(before, _)| switching || !before.is_structured());
                    if let Some(admission) = undo {
                        let _title = crate::session::acquire_session_title_lock(&started.id)?;
                        let _lifecycle = native
                            .storage()
                            .acquire_instance_lifecycle_lock(&started.id)?;
                        error = undo_failed_switch(store, admission, Status::Error, error).0;
                    }
                }
                restore_replaced_arguments(&mut started, reservation_generation, store);
                return Err(error);
            }
        };
        reservation.set_aside |= set_aside;
        drop(identity);
        Ok(Some((
            reservation,
            started,
            native,
            (
                account_swap,
                conversation_carry,
                old_container,
                restart_admission,
            ),
        )))
    })
    .await;
    #[cfg(test)]
    launch_hook_gate::pause(&id, launch_hook_gate::Stage::BeforeHooks).await;
    let reason = restart_reason(restart_origin, restart.as_deref());
    let hooked = match result {
        Ok(Ok(Some((reservation, mut started, native, conversation_carry)))) => {
            tokio::task::spawn_blocking(move || {
                let generation = reservation.generation;
                let _timeout = restart.as_ref().filter(|body| body.bound_hooks).map(|_| {
                    crate::session::recovery::HookTimeoutScope::new(
                        crate::session::recovery::recovery_hook_timeout(),
                    )
                });
                let hooks = started.run_agent_launch_hooks(
                    restart.as_ref().is_some_and(|body| body.skip_on_launch),
                    &native,
                    None,
                    Some(generation),
                );
                Ok(Some((
                    reservation,
                    started,
                    native,
                    hooks,
                    conversation_carry,
                )))
            })
            .await
        }
        Ok(Ok(None)) => Ok(Ok(None)),
        Ok(Err(error)) => Ok(Err(error)),
        Err(error) => Err(error),
    };
    let hooked = match hooked {
        Ok(Ok(Some((reservation, started, native, hooks, carry)))) if started.is_structured() => {
            let switching = matches!(carry.2, crate::session::OldContainer::Replace { .. })
                && started.is_sandboxed();
            // A switch takes its container back before the row, so its undo owns the admission.
            let (switch, admission) = if switching {
                let set_aside = reservation.set_aside;
                (carry.3.map(|admission| (admission, set_aside)), None)
            } else {
                (None, carry.3)
            };
            return finish_structured_restart(
                &state,
                &id,
                StructuredRestartLaunch {
                    generation: reservation.generation,
                    started,
                    native,
                    hooks,
                    account_swap: carry.0,
                    carry: carry.1,
                    admission,
                    reason,
                    defers_rate_limit: failover_claim.is_some(),
                    switch,
                    user_requested: matches!(restart_origin, RestartOrigin::Explicit),
                },
            )
            .await;
        }
        hooked => hooked,
    };
    let namespace = state.profile_namespace.read().await;
    let submission = state
        .session_service
        .prompt_submission_for_session(&id)
        .await;
    let guard = lock.lock().await;
    let mut restart_identity = None;
    let mut send_launch_pane = None;
    let final_send_admission = send_admission.clone();
    let result = match hooked {
        Ok(Ok(Some((reservation, mut started, native, hooks, conversation_carry)))) => {
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                use crate::session::SessionStore;
                let generation = reservation.generation;
                let set_aside = reservation.set_aside;
                let switching = started.is_sandboxed()
                    && matches!(
                        conversation_carry.2,
                        crate::session::OldContainer::Replace { .. }
                    );
                let admitted_extra_args = started.extra_args.clone();
                let admitted_command = started.command.clone();
                use crate::session::ResumeAttemptPolicy;
                let options = crate::session::ResumeLaunchOptions {
                    resume_policy: if report_start {
                        ResumeAttemptPolicy::ExplicitTerminalStart
                    } else if preparation == AgentPreparation::Ensure {
                        ResumeAttemptPolicy::Allow
                    } else {
                        ResumeAttemptPolicy::HonorAutoResumeSetting
                    },
                    restart: true,
                    old_container: conversation_carry.2,
                    conversation_carry: conversation_carry.1,
                };
                let mut prior_session_id = None;
                let finalized = if let Some(admission) = &final_send_admission {
                    started.finish_reserved_launch_with_receipt(
                        &native,
                        size,
                        options,
                        reservation,
                        hooks,
                        |row| admission.check_after_hooks(&native, row, generation),
                    )
                } else if report_start {
                    started.finish_reserved_terminal_start(
                        &native, size, options, reservation, hooks, &mut prior_session_id,
                        |row| {
                            if let Some(target) = &imported {
                                target.check(&native, row, generation)?;
                            }
                            Ok(())
                        },
                    ).map(|outcome| (outcome, None))
                } else {
                    started.finish_reserved_launch(&native, size, options, reservation, hooks)
                        .map(|outcome| (outcome, None))
                };
                let (mut outcome, send_pane) = match finalized {
                    Ok((outcome, pane)) => (Ok(outcome), pane),
                    Err(error) => (Err(error), None),
                };
                let pending = outcome.as_ref().err().and_then(
                    |error| error.downcast_ref::<crate::session::LaunchFinalizationPending>(),
                ).cloned();
                let refused_before_removal = outcome.as_ref().is_err_and(|error| {
                    error.is::<crate::session::RevivalStateChangedBeforeRemoval>()
                }) || pending.as_ref().is_some_and(|pending| {
                    pending.cause == crate::session::LaunchIndeterminateCause::NonExclusivePane
                }) || matches!(&outcome, Ok(crate::session::StartOutcome::Indeterminate {
                    cause: crate::session::LaunchIndeterminateCause::NonExclusivePane
                }));
                let mut restart_admission = conversation_carry.3;
                if outcome.is_err() && !refused_before_removal && !started.launch_created_pane {
                    let replaced_extra_args = started
                        .replaced_extra_args
                        .take()
                        .map(|previous| ReplacedArgument {
                            admitted: admitted_extra_args,
                            previous,
                        });
                    let replaced_command =
                        started.replaced_command.take().map(|previous| ReplacedArgument {
                            admitted: admitted_command,
                            previous,
                        });
                    restore_undelivered_arguments(
                        &mut started,
                        replaced_extra_args,
                        replaced_command,
                        generation,
                        &native,
                    );
                } else {
                    started.extra_args_delivered_turns = None;
                    started.command_delivered_turns = None;
                    started.replaced_extra_args = None;
                    started.replaced_command = None;
                }
                let carry_failed = outcome.as_ref().is_err_and(|error| {
                    error.is::<crate::session::conversation_carry::CarryFailed>()
                });
                let locks = crate::session::acquire_session_title_lock(&started.id).and_then(
                    |title| {
                        let storage = native.storage();
                        Ok((title, storage.acquire_instance_lifecycle_lock(&started.id)?))
                    },
                );
                let (title, lifecycle) = match locks {
                    Ok(locks) => locks,
                    Err(error) => {
                        // A failed copy still gives the account back, and stays the answer.
                        let Err(copy) = outcome else {
                            return Err(error);
                        };
                        if !carry_failed {
                            return Err(error);
                        }
                        tracing::warn!(target: "session.restart", session = %started.id, error = %format_args!("{error:#}"), "could not lock the session after a failed copy");
                        let back = restart_admission.as_ref().filter(|_| !switching);
                        restore_failed_carry(&native, &started, back);
                        return Err(copy);
                    }
                };
                let mut container_back = !switching;
                if refused_before_removal && pending.is_none() {
                    if let Some((before, admitted)) = restart_admission.take() {
                        if let Some(mut restored) = restore_refused_restart(&native, &before, &admitted, Status::Starting)? {
                            crate::server::reload::merge_runtime_fields(started, &mut restored);
                            started = restored;
                        }
                    }
                } else if switching && pending.is_none() && !started.launch_created_pane {
                    outcome = match (outcome, restart_admission.as_ref()) {
                        (Err(error), Some(admission)) => {
                            let (error, restored) =
                                undo_failed_switch_launch(&native, admission, set_aside, error);
                            if let Some(mut restored) = restored {
                                crate::server::reload::merge_runtime_fields(started, &mut restored);
                                started = restored;
                                container_back = true;
                            }
                            Err(error)
                        }
                        (outcome, _) => outcome,
                    };
                }
                if carry_failed {
                    let back = restart_admission.as_ref().filter(|_| container_back);
                    if let Some(mut restored) = restore_failed_carry(&native, &started, back) {
                        crate::server::reload::merge_runtime_fields(started, &mut restored);
                        started = restored;
                    }
                }
                let panes = match crate::tmux::batch_pane_metadata() {
                    Ok(panes) => Some(panes),
                    Err(error) => {
                        tracing::warn!(target: "http.api.sessions", session = %started.id, "post-launch pane observation failed: {error}");
                        None
                    }
                };
                if let Some(mut pending) = pending {
                    if refused_before_removal {
                        if let Some((before, admitted)) = restart_admission {
                            pending = pending.with_restart_rollback(*before, *admitted);
                        }
                    }
                    native.defer_lifecycle_release(
                        started.id.clone(),
                        crate::session::LifecycleRelease::IndeterminateLaunch(pending),
                        generation,
                        None,
                    );
                } else if let Some(refused) = outcome.as_ref().err().and_then(|error| {
                    error.downcast_ref::<crate::session::RefusedLaunchRelease>()
                }) {
                    native.defer_lifecycle_release(
                        started.id.clone(),
                        crate::session::LifecycleRelease::RefusedLaunch(refused.status),
                        refused.generation,
                        None,
                    );
                }
                Ok(Some((generation, started, outcome, (title, lifecycle), panes, prior_session_id, send_pane)))
            })
            .await
        }
        Ok(Ok(None)) => Ok(Ok(None)),
        Ok(Err(error)) => Ok(Err(error)),
        Err(error) => Err(error),
    };
    #[cfg(all(test, unix))]
    durable_stop_tests::pause_before_adoption(&id).await;
    let mut launch_failed_before_pane = false;
    let mut abandoned_session_id = None;
    let mut launch_resume_command = None;
    let outcome = match result {
        Ok(Ok(Some((
            generation,
            started,
            outcome,
            ownership,
            panes,
            prior_session_id,
            send_pane,
        )))) => {
            let no_pane_created = !started.launch_created_pane;
            // The launched row's agent owns the hint, not whatever row exists after the locks drop.
            let hint_sid = match &outcome {
                Ok(crate::session::StartOutcome::FreshAfterFailedResume { sid }) => Some(sid),
                _ => prior_session_id.as_ref(),
            };
            let resume_command = hint_sid.and_then(|sid| started.resume_command(sid));
            let adopted = {
                let _publication = state.publication.write().await;
                let metadata = state.canonical_metadata.read().await;
                let mut instances = state.instances.write().await;
                let legacy_scope = crate::server::pane::legacy_tool_scope_for_panes(
                    &instances,
                    &metadata.raw_tool_names,
                    panes.as_ref(),
                );
                match instances.iter_mut().find(|row| row.id == id) {
                    Some(row)
                        if row.lifecycle_generation == generation
                            && started.lifecycle_generation == generation
                            && row.source_profile == started.source_profile
                            && row.title == started.title =>
                    {
                        row.inherit_process_runtime(started);
                        restart_identity =
                            Some((row.lifecycle_generation, row.source_profile.clone()));
                        let tools = metadata
                            .auxiliary_tools
                            .get(&row.source_profile)
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        crate::server::pane::sample_panes(
                            row,
                            tools,
                            panes.as_ref(),
                            legacy_scope.as_ref(),
                            None,
                        );
                        state
                            .mutation_epoch
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        state.runtime.request_publish();
                        true
                    }
                    _ => false,
                }
            };
            drop(ownership);
            if adopted {
                send_launch_pane = send_pane;
                launch_failed_before_pane = no_pane_created && outcome.is_err();
                abandoned_session_id = prior_session_id;
                launch_resume_command = resume_command;
                outcome.map(Some)
            } else {
                // Adoption fences runtime replacement, not the migration failure result.
                match outcome {
                    Err(error)
                        if error.is::<crate::migrations::SandboxMigrationError>()
                            || error.is::<crate::session::LaunchFinalizationPending>() =>
                    {
                        Err(error)
                    }
                    Err(error) if error.is::<crate::session::conversation_carry::CarryFailed>() => {
                        Err(anyhow::Error::new(
                            crate::session::LifecycleReservationError::Superseded,
                        )
                        .context(crate::session::conversation_carry::CarryFailed))
                    }
                    _ => Err(crate::session::LifecycleReservationError::Superseded.into()),
                }
            }
        }
        Ok(Ok(None)) => Ok(None),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(error.into()),
    };
    let migration_failure = outcome
        .as_ref()
        .err()
        .is_some_and(|error| error.is::<crate::migrations::SandboxMigrationError>());
    let outcome = match outcome {
        Err(error) => {
            let response = if let Some(&cause) =
                error.downcast_ref::<crate::session::LaunchIndeterminateCause>()
            {
                super::ensure::indeterminate_launch_response(cause)
            } else if error.is::<super::ensure::RestoredShellCollision>() {
                crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::RestoredShellCollision,
                    super::ensure::RestoredShellCollision.to_string(),
                )
            } else if let Some(response) =
                launch_rejection(&state, &error, report_start || report_restart)
            {
                response
            } else if error.is::<crate::session::conversation_carry::CarryFailed>() {
                crate::server::api::api_error_with_code_header(
                    ApiErrorCode::StartFailed,
                    carry_failure_message(&state, &id).await,
                )
            } else if let Some(refusal) =
                error.downcast_ref::<crate::session::conversation_carry::ForkCopyRefusal>()
            {
                tracing::warn!(target: "http.api.sessions", session = %id, error = %format_args!("{error:#}"), "could not copy the forked conversation");
                crate::server::api::api_error_with_code_header(
                    ApiErrorCode::StartFailed,
                    refusal.to_string(),
                )
            } else if error.is::<crate::session::NativeStoreUnavailable>()
                || error.is::<crate::session::LaunchFinalizationPending>()
            {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else if error.is::<crate::session::HostHookApprovalRequired>() {
                crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::AgentHooksNotApproved,
                    // Start, restart and send reach this too, where no Allow and launch is offered.
                    "Agent hooks are not approved; run `aoe hooks approve` on the Daemon host",
                )
            } else if let Some(refusal) =
                error.downcast_ref::<crate::session::ManagedResumeRefused>()
            {
                managed_resume_refusal(refusal.0)
            } else if let Some(failure) =
                error.downcast_ref::<crate::migrations::SandboxMigrationError>()
            {
                let code = failure.api_code();
                crate::server::api::api_error_with_code_header(
                    code,
                    code.sandbox_migration_message().unwrap(),
                )
            } else if error.is::<SwitchUndone>() {
                tracing::warn!(target: "http.api.sessions", session = %id, error = %format_args!("{error:#}"), "agent switch failed");
                let text = crate::server::api::switch_undone_text(&id, "agent", &error);
                publish_launch_error(&state, &id, &text).await;
                crate::server::api::api_error_with_code_header(ApiErrorCode::StartFailed, text)
            } else {
                tracing::warn!(target: "http.api.sessions", session = %id, %error, "session start failed");
                let message = "Session start failed; check the Daemon logs for the cause";
                if (report_start || report_restart)
                    && (launch_failed_before_pane
                        || error.is::<crate::session::PinnedLaunchExited>())
                {
                    let message = if local_start_owner {
                        format!("Session start failed: {error:#}")
                    } else {
                        message.to_owned()
                    };
                    crate::server::api::api_error_with_code_header(
                        ApiErrorCode::StartFailed,
                        message,
                    )
                } else {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "start_failed",
                        "Session start failed",
                    )
                }
            };
            let response = keep_carry_failure(&state, &id, &error, response).await;
            if restart_identity.is_some() || migration_failure {
                drop(guard);
                drop(submission);
                drop(namespace);
                return match state.runtime.publish(&state).await {
                    Ok(snapshot) => {
                        crate::server::runtime::mutation_response(&snapshot.value.cursor, response)
                    }
                    Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                };
            }
            return response;
        }
        Ok(Some(crate::session::StartOutcome::Indeterminate { cause })) => {
            let response = super::ensure::indeterminate_launch_response(cause);
            drop(guard);
            drop(submission);
            drop(namespace);
            return match state.runtime.publish(&state).await {
                Ok(snapshot) => {
                    crate::server::runtime::mutation_response(&snapshot.value.cursor, response)
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
        }
        Ok(Some(crate::session::StartOutcome::ResumeFailed { sid })) => {
            let response = (StatusCode::CONFLICT, crate::daemon::ApiErrorCode::ResumeFailed.header(), Json(serde_json::json!({
                "error": "resume_failed", "message": "Resume failed; preserved for explicit retry", "resume_session_id": sid,
            }))).into_response();
            drop(guard);
            drop(submission);
            drop(namespace);
            return match state.runtime.publish(&state).await {
                Ok(snapshot) => {
                    crate::server::runtime::mutation_response(&snapshot.value.cursor, response)
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
        }
        Ok(outcome) => outcome,
    };
    drop(guard);
    drop(submission);
    drop(namespace);
    if preparation == AgentPreparation::Restart {
        let Some((generation, profile)) = restart_identity else {
            return StatusCode::CONFLICT.into_response();
        };
        let target = |name: &str, profile: &str| crate::daemon::TerminalTarget {
            tmux_session: name.to_owned(),
            status: crate::daemon::TerminalTargetStatus::Restarted,
            lifecycle_generation: generation,
            profile: profile.to_owned(),
            agent_process_confirmed: false,
            agent_pane_id: None,
            agent_pane_identity: None,
            input_pane: None,
        };
        if report_restart {
            let receipt_unavailable = || {
                crate::server::api::api_error_with_code_header(
                    ApiErrorCode::OutcomeUnconfirmed,
                    "The restart may have taken effect, but no receipt could be published",
                )
            };
            let prior_session_id = match &outcome {
                Some(crate::session::StartOutcome::FreshAfterFailedResume { sid }) => {
                    Some(sid.clone())
                }
                _ => None,
            };
            let response =
                crate::server::runtime::session_mutation_response_with(&state, &id, |row| {
                    let name = row
                        .agent_pane
                        .tmux_session
                        .as_deref()
                        .filter(|_| {
                            row.lifecycle_generation == generation
                                && row.profile == profile
                                && row.view == crate::daemon::View::Terminal
                                && row.agent_pane.state == crate::session::PanePresence::Alive
                        })
                        .ok_or_else(receipt_unavailable)?;
                    Ok(Some(crate::daemon::RestartOutcome {
                        lifecycle_generation: generation,
                        target: Some(target(name, &profile)),
                        profile,
                        resume_command: launch_resume_command,
                        prior_session_id,
                    }))
                })
                .await;
            if matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ) {
                return receipt_unavailable();
            }
            if response.status().is_success() {
                tracing::info!(target: "session.restart", session = %id, view = "terminal", reason, "session restarted");
            }
            return response;
        }
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| {
            row.id == id && row.lifecycle_generation == generation && row.source_profile == profile
        }) else {
            return StatusCode::CONFLICT.into_response();
        };
        let target = if row.is_structured() {
            None
        } else {
            let Some(name) = row
                .agent_pane
                .tmux_session
                .as_deref()
                .filter(|_| row.agent_pane.state == crate::session::PanePresence::Alive)
            else {
                return StatusCode::CONFLICT.into_response();
            };
            Some(target(name, &profile))
        };
        drop(rows);
        tracing::info!(target: "session.restart", session = %id, view = "terminal", reason, "session restarted");
        return crate::server::runtime::session_mutation_response(
            &state,
            &id,
            Some(crate::daemon::RestartOutcome {
                lifecycle_generation: generation,
                profile,
                target,
                prior_session_id: None,
                resume_command: None,
            }),
        )
        .await;
    }
    if preparation == AgentPreparation::Ensure {
        let launch_generation = restart_identity.as_ref().map(|(generation, _)| *generation);
        let mut response = super::ensure::agent_target_response(
            &state,
            &id,
            outcome,
            launch_resume_command,
            launch_generation,
            false,
        )
        .await;
        if response.status().is_success() {
            if let Some(admission) = send_admission {
                let (generation, pane) = match &restart_identity {
                    Some((generation, _)) => {
                        (*generation, send_launch_pane.map(|pane| (*pane).clone()))
                    }
                    None => (admission.generation(), admission.live_pane.clone()),
                };
                if let Some(pane) = pane {
                    response
                        .extensions_mut()
                        .insert(super::send::PreparedSend { generation, pane });
                } else {
                    response = super::ensure::indeterminate_launch_response(
                        crate::session::LaunchIndeterminateCause::OwnershipUnproven,
                    );
                }
            }
        }
        if !response.status().is_success() && restart_identity.is_some() {
            match state.runtime.publish(&state).await {
                Ok(snapshot) => {
                    crate::server::runtime::mutation_response(&snapshot.value.cursor, response)
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        } else {
            response
        }
    } else {
        if structured {
            state.acp_supervisor.request_respawn(&id);
        }
        if outcome.is_some() || structured {
            tracing::info!(target: "session.start", session = %id, ?outcome, "session started");
        }
        let outcome = if report_start {
            use crate::daemon::TerminalStartOutcome;
            use crate::session::StartOutcome;
            Some(match outcome {
                None => TerminalStartOutcome::AlreadyReady,
                Some(StartOutcome::Resumed) => TerminalStartOutcome::Resumed,
                Some(StartOutcome::Fresh) => match abandoned_session_id {
                    Some(prior_session_id) => TerminalStartOutcome::AssociationReplaced {
                        resume_command: launch_resume_command,
                        prior_session_id,
                        after_failed_resume: false,
                    },
                    None => TerminalStartOutcome::Started,
                },
                Some(StartOutcome::FreshAfterFailedResume { sid }) => {
                    TerminalStartOutcome::AssociationReplaced {
                        resume_command: launch_resume_command,
                        prior_session_id: sid,
                        after_failed_resume: true,
                    }
                }
                Some(StartOutcome::Indeterminate { .. } | StartOutcome::ResumeFailed { .. }) => {
                    unreachable!("failed launch already returned a refusal")
                }
            })
        } else {
            None
        };
        crate::server::runtime::session_mutation_response(&state, &id, outcome).await
    }
}

pub(super) async fn sandbox_migration_response(
    state: &Arc<AppState>,
    id: &str,
    error: &anyhow::Error,
) -> Option<axum::response::Response> {
    let failure = error.downcast_ref::<crate::migrations::SandboxMigrationError>()?;
    tracing::warn!(target: "http.api.sessions", session = %id, error = %format_args!("{error:#}"), "sandbox migration did not complete");
    let code = failure.api_code();
    let response = crate::server::api::api_error_with_code_header(
        code,
        code.sandbox_migration_message().unwrap(),
    );
    Some(match state.runtime.publish(state).await {
        Ok(snapshot) => crate::server::runtime::mutation_response(&snapshot.value.cursor, response),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    })
}

#[cfg(test)]
mod restart_reason_tests {
    use super::*;

    #[test]
    fn a_refused_selector_reaches_clients_in_the_response_headers() {
        let cause =
            crate::session::ManagedResumeCause::UnsupportedManagedArguments(Some("--resume"));
        let response = managed_resume_refusal(cause);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(crate::daemon::ApiErrorCode::ManagedResumeRefused(cause))
        );
    }

    #[tokio::test]
    async fn a_refusal_after_a_failed_copy_keeps_its_code_and_says_the_copy_failed() {
        use crate::session::{conversation_carry::CarryFailed, StartBlocked};
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let error = anyhow::Error::new(StartBlocked::Archived).context(CarryFailed);
        let response = lifecycle_rejection(&state, &error).unwrap();
        let response = keep_carry_failure(&state, "gone", &error, response).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(crate::daemon::ApiErrorCode::SessionArchived)
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "session_archived");
        assert_eq!(
            body["message"],
            format!("{CarryFailed} Also: {}", StartBlocked::Archived)
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_profile_move_keeps_the_repair_decided_before_it() {
        let _app = crate::session::test_support::isolate_app_dir();
        // A kept repair leaves the id live; a parked one files it under the launched account.
        for (account_swap, live, parked) in [(true, Some("sid"), None), (false, None, Some("sid"))]
        {
            let mut row = Instance::new("repair", "/tmp/x");
            row.tool = "b".into();
            row.agent_name = Some("a".into());
            row.agent_session_id = Some("sid".into());
            let body = crate::daemon::RestartSessionBody {
                tool: Some("b".into()),
                ..Default::default()
            };
            admit_restart(&mut row, &body, account_swap, true, false).unwrap();
            assert_eq!(row.agent_name, None, "account_swap={account_swap}");
            assert_eq!(row.agent_session_id.as_deref(), live);
            assert_eq!(row.prior_tool_session_ids.contains_key("a"), !account_swap);
            row.swap_tool("a");
            assert_eq!(row.agent_session_id.as_deref(), parked);
        }
    }
}

/// Holds one session's restart at a named point, so a test can run another operation there.
#[cfg(test)]
pub(super) mod launch_hook_gate {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(in crate::server::api::sessions) enum Stage {
        /// Before the restart takes its submission and instance locks.
        BeforeLocks,
        /// After the locks are released, before the pre-launch hooks run.
        BeforeHooks,
        BeforeSandboxRetirement,
        /// After a structured restart stopped its worker, before the worker thread rechecks.
        AfterTeardown,
        /// After a resume retired the original worker, before the second transaction.
        AfterResumeRetirement,
        /// Before a structured restart takes its reservation.
        BeforeReservation,
    }

    type Gate = (
        String,
        Stage,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );
    static GATE: std::sync::Mutex<Option<Gate>> = std::sync::Mutex::new(None);

    /// Arms the gate for `id` at `stage`: the receiver fires once a restart waits there, and
    /// sending on the returned sender lets it go on.
    pub(in crate::server::api::sessions) fn arm(
        id: &str,
        stage: Stage,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *GATE.lock().unwrap() = Some((id.to_owned(), stage, entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    pub(super) async fn pause(id: &str, stage: Stage) {
        let gate = {
            let mut gate = GATE.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|(session, at, _, _)| session == id && *at == stage)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some((_, _, entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
    }
}

#[cfg(all(test, unix))]
mod durable_stop_tests {
    use super::*;
    use crate::process::worker_registry::{self, WorkerRecord};
    type AdoptionGate = (
        String,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );
    static ADOPTION_GATE: std::sync::Mutex<Option<AdoptionGate>> = std::sync::Mutex::new(None);

    struct AdoptionGateGuard {
        id: String,
        release: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Drop for AdoptionGateGuard {
        fn drop(&mut self) {
            let mut gate = ADOPTION_GATE.lock().unwrap();
            if gate.as_ref().is_some_and(|(id, _, _)| id == &self.id) {
                gate.take();
            }
        }
    }

    struct MigrationFixture {
        row: Instance,
        private: std::path::PathBuf,
        cause: Option<String>,
        _path: crate::session::test_support::EnvGuard,
        _env: crate::session::test_support::EnvGuard,
        _home: crate::session::test_support::AppDirGuard,
        root: tempfile::TempDir,
    }

    impl MigrationFixture {
        fn new(case: &str) -> anyhow::Result<Self> {
            use std::os::unix::fs::PermissionsExt;

            let root = tempfile::tempdir()?;
            let home = crate::session::test_support::isolate_app_dir_at(root.path());
            crate::migrations::run_migrations()?;
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })?;
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.smart_rename = false;
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })?;
            let env = crate::session::test_support::EnvGuard::unset(&["DOCKER_CONTEXT"])
                .and_set("DOCKER_HOST", "unix:///var/run/docker.sock")
                .and_set(
                    "AOE_DEFER_SANDBOX_MIGRATION",
                    if case == "deferred" { "1" } else { "" },
                )
                .and_set("AOE_TMUX_SOCKET", root.path().join("tmux.sock"));
            let bin = root.path().join("bin");
            std::fs::create_dir(&bin)?;
            let message = if case == "other" {
                "permission denied"
            } else {
                "Error: No such container (container not found)"
            };
            for runtime in ["docker", "podman", "container"] {
                let path = bin.join(runtime);
                std::fs::write(&path, format!(
                    "#!/bin/sh\ncase \"$*\" in *inspect*) echo '{message}' >&2; exit 1;; esac\nexit 0\n"
                ))?;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
            }
            let path = crate::session::test_support::path_prepended(&bin);
            let project = root.path().join("project");
            std::fs::create_dir(&project)?;
            let mut raw =
                serde_json::to_value(Instance::new("original", project.to_str().unwrap()))?;
            raw["tool"] = "codex".into();
            raw["command"] = "codex".into();
            raw["status"] = "stopped".into();
            raw["sandbox_store_generation"] = 0.into();
            raw["sandbox_info"] = serde_json::json!({
                "enabled": true, "image": "test-image", "container_name": "migration",
            });
            let mut row: Instance = serde_json::from_value(raw)?;
            row.source_profile = "default".into();
            let source = root.path().join(".codex/sandbox").join(&row.id);
            std::fs::create_dir_all(&source)?;
            let private = source.join("config.toml");
            std::fs::write(&private, b"private-content")?;
            let cause = if case == "failed" {
                let blocker = root.path().join(".codex/sandbox-v2");
                std::fs::write(&blocker, b"not-a-directory")?;
                let error = std::fs::create_dir(blocker.join("child")).unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
                Some(nix::errno::Errno::from_raw(error.raw_os_error().unwrap()).to_string())
            } else {
                None
            };
            Ok(Self {
                row,
                private,
                cause,
                _path: path,
                _env: env,
                _home: home,
                root,
            })
        }
    }

    pub(super) async fn pause_before_adoption(id: &str) {
        let gate = {
            let mut gate = ADOPTION_GATE.lock().unwrap();
            if gate.as_ref().is_some_and(|(session, _, _)| session == id) {
                gate.take()
            } else {
                None
            }
        };
        if let Some((_, entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn superseded_sandbox_launch_preserves_migration_failure() -> anyhow::Result<()> {
        for case in ["deferred", "failed", "other"] {
            let fixture = MigrationFixture::new(case)?;
            let row = fixture.row.clone();
            let root = &fixture.root;
            let private = &fixture.private;
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let before = state.runtime.publish(&state).await?;
            let request_state = state.clone();
            let id = row.id.clone();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let mut gate = AdoptionGateGuard {
                id: id.clone(),
                release: Some(release_tx),
            };
            *ADOPTION_GATE.lock().unwrap() = Some((id.clone(), entered_tx, release_rx));
            let request = start_session(
                State(request_state),
                Path(id),
                HeaderMap::new(),
                None,
                Ok(None),
            );
            tokio::pin!(request);
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                tokio::select! {
                    entered = entered_rx => entered?,
                    _ = &mut request => anyhow::bail!("request completed before adoption gate"),
                }
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            let newer = {
                let mut instances = state.instances.write().await;
                let current = instances
                    .iter_mut()
                    .find(|current| current.id == row.id)
                    .unwrap();
                current.title = "newer title".into();
                current.clone()
            };
            gate.release.take().unwrap().send(()).unwrap();
            let response = tokio::time::timeout(std::time::Duration::from_secs(30), &mut request)
                .await?
                .into_response();
            let expected = match case {
                "deferred" => crate::daemon::ApiErrorCode::SandboxMigrationDeferred,
                "failed" => crate::daemon::ApiErrorCode::SandboxMigrationFailed,
                _ => crate::daemon::ApiErrorCode::LifecycleSuperseded,
            };
            assert_eq!(response.status(), expected.status(), "{case}");
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                expected.as_str(),
                "{case}"
            );
            if case != "other" {
                assert_eq!(
                    response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
                    before.value.cursor.epoch
                );
                let revision: u64 = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
                    .to_str()?
                    .parse()?;
                assert!(revision > before.value.cursor.revision);
            } else {
                assert!(!response
                    .headers()
                    .contains_key(crate::daemon::RUNTIME_EPOCH_HEADER));
            }
            let body = axum::body::to_bytes(response.into_body(), 8192).await?;
            let public = String::from_utf8_lossy(&body);
            if let Some(message) = expected.sandbox_migration_message() {
                assert!(public.contains(message), "{case}: {public}");
            }
            assert!(!public.contains(root.path().to_str().unwrap()));
            assert!(!public.contains("private-content"));
            assert_eq!(std::fs::read(private)?, b"private-content");
            let instances = state.instances.read().await;
            let current = instances
                .iter()
                .find(|current| current.id == row.id)
                .unwrap();
            assert_eq!(current.title, "newer title");
            assert_eq!(current.status, newer.status);
            assert_eq!(current.lifecycle_generation, newer.lifecycle_generation);
            assert_eq!(current.last_error, newer.last_error);
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_migration_refusals_publish_known_sanitized_failures() -> anyhow::Result<()> {
        for (deferred, target) in [
            (true, "start"),
            (false, "start"),
            (true, "restart"),
            (false, "restart"),
            (true, "container-terminal"),
            (false, "container-terminal"),
        ] {
            let fixture = MigrationFixture::new(if deferred { "deferred" } else { "failed" })?;
            let root = &fixture.root;
            let private = &fixture.private;
            let source = private.parent().unwrap();
            let cause = &fixture.cause;
            let mut row = fixture.row.clone();
            if target == "restart" {
                row.view = crate::session::View::Structured;
                row.status = Status::Running;
            }
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let logs = crate::session::test_support::LogCapture::start();
            let before = state.runtime.publish(&state).await?;
            let response = match target {
                "restart" => {
                    restart_session(
                        State(state.clone()),
                        Path(row.id.clone()),
                        HeaderMap::new(),
                        Ok(None),
                    )
                    .await
                }
                "container-terminal" => super::super::ensure::ensure_container_terminal(
                    State(state.clone()),
                    Path(row.id.clone()),
                    axum::extract::Query(crate::server::live_ws::TerminalIndexQuery::default()),
                    Ok(None),
                )
                .await
                .into_response(),
                _ => start_session(
                    State(state.clone()),
                    Path(row.id.clone()),
                    HeaderMap::new(),
                    None,
                    Ok(None),
                )
                .await
                .into_response(),
            };
            let code = if deferred {
                crate::daemon::ApiErrorCode::SandboxMigrationDeferred
            } else {
                crate::daemon::ApiErrorCode::SandboxMigrationFailed
            };
            assert_eq!(response.status(), code.status());
            assert_eq!(
                response
                    .headers()
                    .get(crate::daemon::ERROR_CODE_HEADER)
                    .and_then(|value| value.to_str().ok()),
                Some(code.as_str()),
                "{}",
                logs.contents()
            );
            assert_eq!(
                response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
                before.value.cursor.epoch
            );
            let revision: u64 = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
                .to_str()?
                .parse()?;
            assert!(revision > before.value.cursor.revision);
            let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
            let public = String::from_utf8_lossy(&bytes);
            assert!(!public.contains(root.path().to_str().unwrap()));
            assert!(!public.contains("private-content"));
            if let Some(cause) = cause.as_ref() {
                assert!(!public.contains(cause));
            }
            if target == "container-terminal" {
                if let Some(cause) = cause.as_ref() {
                    let captured = logs.contents();
                    assert!(
                        captured.lines().any(|line| {
                            line.contains(&row.id)
                                && line.contains("sandbox-v2")
                                && line.contains(cause)
                        }),
                        "missing correlated migration cause: {captured}"
                    );
                }
            }
            let rows = state.instances.read().await;
            let current = rows.iter().find(|current| current.id == row.id).unwrap();
            assert_eq!(
                current.status,
                if target == "container-terminal" {
                    Status::Stopped
                } else {
                    Status::Error
                }
            );
            assert!(current.last_error.as_deref().is_none_or(|message| {
                !message.contains(source.to_str().unwrap())
                    && !message.contains("private-content")
                    && cause.as_ref().is_none_or(|cause| !message.contains(cause))
            }));
            assert!(current.lifecycle_reservation.is_none());
            assert_eq!(current.sandbox_store_generation, 0);
            assert!(private.exists());
        }
        Ok(())
    }

    async fn live_runner(row: &Instance) -> (tokio::process::Child, WorkerRecord) {
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let record = WorkerRecord::new(
            row.id.clone(),
            child.id().unwrap(),
            worker_registry::socket_path_for(&row.id).unwrap(),
            "sleep".into(),
            "claude".into(),
            std::path::PathBuf::from(&row.project_path),
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(row.source_profile.clone()),
        )
        .with_generation(81);
        assert!(record.runner_identity.is_some());
        worker_registry::save(&record).unwrap();
        (child, record)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn generic_restart_reservation_cannot_consume_a_newer_native_stop() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stale restart", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.status = Status::Running;
        row.tool = "claude".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        stop_structured_with_commit(
            &state,
            "default".into(),
            &row.id,
            StructuredStopTarget::SESSION,
            None,
        )
        .await
        .unwrap_or_else(|response| panic!("stop failed: {}", response.status()));
        let stop = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        let worker_state = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            reserve_structured_restart(
                worker_state,
                &row,
                None,
                &crate::daemon::RestartSessionBody::default(),
                RestartOrigin::Explicit,
                None,
            )
        })
        .await
        .unwrap();
        let error = match result {
            Ok(_) => panic!("stale restart must be refused"),
            Err(error) => error,
        };
        assert!(error.is::<crate::session::LifecycleReservationError>());
        let retained = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(retained.lifecycle_generation, stop.lifecycle_generation);
        assert_eq!(retained.status, Status::Stopped);
        assert!(retained.is_idle_dormant());
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FirstGuestCut {
        BeforeStartHook,
        MissingImagePull,
        ForcePull,
        GuestCreated,
        OnCreateMissingImagePull,
        OnCreateGuestCreated,
        OnCreateHookRunning,
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_before_first_guest_allows_public_start_but_legacy_debt_blocks() {
        stop_at_first_guest_cut(FirstGuestCut::BeforeStartHook).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_cancels_the_first_missing_image_pull_and_allows_start() {
        stop_at_first_guest_cut(FirstGuestCut::MissingImagePull).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_cancels_the_first_force_pull_and_allows_start() {
        stop_at_first_guest_cut(FirstGuestCut::ForcePull).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_waits_for_the_first_guests_durable_pin() {
        stop_at_first_guest_cut(FirstGuestCut::GuestCreated).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_cancels_the_on_create_image_pull_and_allows_start() {
        stop_at_first_guest_cut(FirstGuestCut::OnCreateMissingImagePull).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_waits_for_the_on_create_guests_durable_pin() {
        stop_at_first_guest_cut(FirstGuestCut::OnCreateGuestCreated).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_prevents_the_next_on_create_hook_from_spawning() {
        stop_at_first_guest_cut(FirstGuestCut::OnCreateHookRunning).await;
    }

    async fn stop_at_first_guest_cut(cut: FirstGuestCut) {
        use crate::server::test_support as support;
        use crate::session::test_support as session_support;
        use tokio::io::AsyncReadExt as _;
        use tower::ServiceExt as _;

        async fn post(
            app: axum::Router,
            uri: &str,
            body: serde_json::Value,
        ) -> axum::response::Response {
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                app.oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("host", "127.0.0.1")
                        .header("content-type", "application/json")
                        .extension(axum::extract::ConnectInfo(
                            crate::server::peer::ConnectionPeer::UnixOwner {
                                uid: nix::unistd::geteuid().as_raw(),
                            },
                        ))
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                ),
            )
            .await
            .expect("public lifecycle request timed out")
            .unwrap()
        }

        let _home = session_support::isolate_app_dir();
        let (runtime, _path) = crate::server::acp_sandbox::test_support::construction_runtime();
        let _context = session_support::EnvGuard::unset(&["DOCKER_CONTEXT"]);
        let _host = session_support::EnvGuard::set(&[("DOCKER_HOST", "fake://first-guest")]);
        let _adapter = session_support::stub_claude_adapter_on_agent_path();
        let project = tempfile::tempdir().unwrap();
        let gate_dir = tempfile::tempdir_in("/tmp").unwrap();
        let gate_path = gate_dir.path().join("gate");
        let gate = tokio::net::UnixListener::bind(&gate_path).unwrap();
        let python = "import socket, sys; s = socket.socket(socket.AF_UNIX); \
                      s.settimeout(60); s.connect(sys.argv[1]); s.sendall(b'R'); s.recv(1)";
        use crate::session::environment::shell_escape;
        let hold = format!(
            "python3 -c {} {}",
            shell_escape(python),
            shell_escape(&gate_path.to_string_lossy()),
        );
        const FIRST_HOOK: &str = "echo first-create-hook";
        const STALE_HOOK: &str = "echo stale-create-hook";
        let with_on_create = matches!(
            cut,
            FirstGuestCut::OnCreateMissingImagePull
                | FirstGuestCut::OnCreateGuestCreated
                | FirstGuestCut::OnCreateHookRunning
        );
        let missing = matches!(
            cut,
            FirstGuestCut::MissingImagePull | FirstGuestCut::OnCreateMissingImagePull
        );
        let pull = missing || cut == FirstGuestCut::ForcePull;
        let guest_creation = matches!(
            cut,
            FirstGuestCut::GuestCreated | FirstGuestCut::OnCreateGuestCreated
        );
        let running_hook = cut == FirstGuestCut::OnCreateHookRunning;
        let expect_no_hooks = |log: &str| {
            assert!(
                !log.contains(FIRST_HOOK) && !log.contains(STALE_HOOK),
                "{log}"
            );
        };
        if cut != FirstGuestCut::BeforeStartHook {
            let docker = runtime.path().join("bin/docker");
            let real = runtime.path().join("inner/docker");
            std::fs::create_dir(real.parent().unwrap()).unwrap();
            std::fs::rename(&docker, &real).unwrap();
            let real = shell_escape(&real.to_string_lossy());
            let runtime_gate = if pull {
                format!("if [ \"$action\" = pull ]; then exec {hold}; fi")
            } else if guest_creation {
                format!("if [ \"$action\" = run ]; then {real} \"$@\" || exit $?; exec {hold}; fi")
            } else {
                String::new()
            };
            let first_hook = if running_hook {
                format!("exec {hold}")
            } else {
                "exit 0".into()
            };
            session_support::write_script(
                &docker,
                &format!(
                    "action=$1\ncase \"$1\" in --host=*) action=$2;; esac\n\
                     case \"$action:$*\" in\n\
                       exec:*'{FIRST_HOOK}'*) printf '%s\\n' \"$*\" >> {calls}; {first_hook};;\n\
                       exec:*'{STALE_HOOK}'*) printf '%s\\n' \"$*\" >> {calls}; exit 0;;\n\
                     esac\n\
                     {runtime_gate}\nexec {real} \"$@\"",
                    calls = shell_escape(&runtime.path().join("calls").to_string_lossy()),
                ),
            );
        }
        let missing_image = runtime.path().join("no-image");
        if missing {
            std::fs::write(&missing_image, "").unwrap();
        }
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            config.sandbox.default_image = Some("alpine:latest".into());
            config.sandbox.allow_image_pull = true;
            if with_on_create {
                config.hooks.on_create = vec![FIRST_HOOK.into(), STALE_HOOK.into()];
            }
            if cut == FirstGuestCut::BeforeStartHook {
                config.host_hooks.before_start = vec![hold];
            }
        })
        .unwrap();
        crate::session::config::update_app_state(|settings| {
            settings.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        let guest = "a".repeat(64);
        std::fs::write(runtime.path().join("next-id"), &guest).unwrap();

        // The negative control has the same prepublication fields as a fresh launch,
        // but was loaded from disk with no live proof. Missing pin/ID is not evidence.
        let mut legacy = Instance::new("legacy creating sandbox", project.path().to_str().unwrap());
        legacy.source_profile = "default".into();
        legacy.view = crate::session::View::Structured;
        legacy.status = Status::Creating;
        let legacy_name = crate::containers::DockerContainer::generate_name(&legacy.id);
        legacy.sandbox_info = Some(
            serde_json::from_value(serde_json::json!({
                "enabled": true, "image": "alpine:latest", "container_name": legacy_name,
            }))
            .unwrap(),
        );
        legacy
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap();
        let (launcher, workers) = support::succeeding_launcher_with_senders();
        let state = support::build_test_app_state_with_launcher(vec![legacy.clone()], launcher);
        support::seed_native_rows_for_test(&state).await;
        let app = support::build_router_for_test(state.clone());
        let mut commit = guest_creation.then(|| state.session_service.arm_creation_commit());
        let mut create = tokio::spawn(post(
            app.clone(),
            "/api/sessions",
            serde_json::json!({
                "title": "first guest", "profile": "default", "path": project.path(),
                "tool": "claude", "view": "structured", "sandbox": true, "sandbox_image": "alpine:latest",
                "pull_latest_image": cut == FirstGuestCut::ForcePull,
            }),
        ));
        let mut socket = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::select! {
                result = &mut create => {
                    let response = result.unwrap();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 8192).await.unwrap();
                    panic!("Create exited before {cut:?}: {status}: {}", String::from_utf8_lossy(&body));
                }
                socket = async {
                    let (mut socket, _) = gate.accept().await.unwrap();
                    assert_eq!(socket.read_u8().await.unwrap(), b'R');
                    socket
                } => socket,
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Create never parked at {cut:?}"));
        let load = |id: &str| {
            support::load_instances_from_disk_for_test("default")
                .into_iter()
                .find(|row| row.id == id)
                .unwrap()
        };
        let initial = support::load_instances_from_disk_for_test("default")
            .into_iter()
            .find(|row| row.title == "first guest")
            .unwrap();
        let id = initial.id.as_str();
        assert_eq!(initial.status, Status::Creating);
        assert!(initial.lifecycle_reservation_is_owned(
            LifecycleOperation::Launch,
            initial.lifecycle_generation,
        ));
        let calls = runtime.path().join("calls");
        let resources = runtime.path().join("resources");
        let before_stop = std::fs::read_to_string(&calls).unwrap();
        let recorded_id = initial
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_id
            .as_deref();
        if running_hook {
            assert_eq!(recorded_id, Some(guest.as_str()));
            assert_eq!(initial.sandbox_pin.as_ref().unwrap().container_id, guest);
            assert!(before_stop.contains(FIRST_HOOK), "{before_stop}");
            assert!(!before_stop.contains(STALE_HOOK), "{before_stop}");
            let stop = post(
                app.clone(),
                &format!("/api/sessions/{id}/stop"),
                serde_json::json!({}),
            )
            .await;
            assert!(
                stop.status().is_success(),
                "Stop while the admitted hook is held: {}",
                stop.status()
            );
            drop(socket);
            let cancelled = create.await.unwrap();
            let log = std::fs::read_to_string(&calls).unwrap();
            assert!(!log.contains(STALE_HOOK), "{log}");
            assert!(
                log.contains(&format!(" {guest} bash -c {FIRST_HOOK}")),
                "{log}"
            );
            assert_eq!(
                cancelled.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::CreationCancelled.as_str(),
            );
            let stopped = load(id);
            assert_eq!(stopped.status, Status::Stopped);
            assert_eq!(
                stopped.lifecycle_generation,
                initial.lifecycle_generation + 1
            );
            assert!(stopped.lifecycle_reservation.is_none() && stopped.sandbox_cleanup.is_none());
            assert_eq!(stopped.sandbox_pin.unwrap().container_id, guest);
            assert_eq!(
                std::fs::read_to_string(resources.join(&guest).join("running")).unwrap(),
                "false"
            );
            assert!(workers.lock().unwrap().is_empty());
            return;
        }
        assert!(initial.sandbox_pin.is_none());
        assert!(recorded_id.is_none());
        expect_no_hooks(&before_stop);
        if let Some(commit) = commit.as_mut() {
            let running = resources.join(&guest).join("running");
            assert_eq!(std::fs::read_to_string(&running).unwrap(), "true");
            let mut claims = state.session_service.watch_submission_claims();
            let stop_app = app.clone();
            let stop_uri = format!("/api/sessions/{id}/stop");
            let stop =
                tokio::spawn(async move { post(stop_app, &stop_uri, serde_json::json!({})).await });
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while claims.recv().await.expect("submission watcher closed") != id {}
            })
            .await
            .expect("Stop never entered submission admission");
            let store = Storage::open_unwatched("default").unwrap();
            assert!(store
                .try_acquire_instance_lifecycle_lock(id)
                .unwrap()
                .is_none());
            drop(socket);
            let stop = stop.await.unwrap();
            assert!(
                stop.status().is_success(),
                "late Stop returned {}",
                stop.status()
            );
            let stopped = load(id);
            assert_eq!(stopped.status, Status::Stopped);
            assert!(stopped.lifecycle_reservation.is_none() && stopped.sandbox_cleanup.is_none());
            assert_eq!(stopped.sandbox_pin.unwrap().container_id, guest);
            assert_eq!(std::fs::read_to_string(&running).unwrap(), "false");
            let log = std::fs::read_to_string(&calls).unwrap();
            let expected_stop = format!("--host=fake://first-guest stop -t 5 {guest}");
            assert_eq!(
                log.lines().filter(|line| *line == expected_stop).count(),
                1,
                "{log}"
            );
            let outcome = tokio::select! {
                committing = commit.recv() => {
                    let (committing_id, release) = committing.unwrap();
                    assert_eq!(committing_id, id);
                    release.send(()).unwrap();
                    create.await
                }
                outcome = &mut create => outcome,
            };
            assert!(!outcome.unwrap().status().is_success());
            assert_eq!(load(id).sandbox_pin.unwrap().container_id, guest);
            assert!(workers.lock().unwrap().is_empty());
            return;
        }
        assert!(
            !before_stop.lines().any(|line| line.starts_with("run ")),
            "{before_stop}"
        );
        let stop = post(
            app.clone(),
            &format!("/api/sessions/{id}/stop"),
            serde_json::json!({}),
        )
        .await;
        let status = stop.status();
        let error = stop.headers().get(crate::daemon::ERROR_CODE_HEADER);
        assert!(
            status.is_success(),
            "pre-guest Stop at {cut:?} returned {status}: {error:?}"
        );
        assert!(before_stop.contains("container inspect"), "{before_stop}");
        let stopped = load(id);
        assert_eq!(stopped.status, Status::Stopped);
        assert!(stopped.is_idle_dormant() && stopped.lifecycle_reservation.is_none());
        assert!(stopped.sandbox_cleanup.is_none());
        assert_eq!(
            stopped.lifecycle_generation,
            initial.lifecycle_generation + 1
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), before_stop);
        assert_eq!(std::fs::read_dir(&resources).unwrap().count(), 0);

        if pull {
            // Stop must end the blocked CLI without the test releasing its gate.
            let mut byte = [0];
            let read =
                tokio::time::timeout(std::time::Duration::from_secs(10), socket.read(&mut byte))
                    .await
                    .expect("Stop did not cancel the held image pull")
                    .unwrap();
            assert_eq!(read, 0);
        }
        drop(socket);
        let cancelled = create.await.unwrap();
        assert_eq!(
            cancelled.headers()[crate::daemon::ERROR_CODE_HEADER],
            crate::daemon::ApiErrorCode::CreationCancelled.as_str(),
        );
        let after_create = load(id);
        assert_eq!(
            after_create.lifecycle_generation,
            stopped.lifecycle_generation
        );
        assert!(after_create.sandbox_pin.is_none() && after_create.sandbox_cleanup.is_none());
        assert_eq!(std::fs::read_dir(&resources).unwrap().count(), 0);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), before_stop);
        if missing {
            std::fs::remove_file(missing_image).unwrap();
        }
        crate::session::config::update_config(|config| config.host_hooks.before_start.clear())
            .unwrap();
        let start = post(
            app.clone(),
            &format!("/api/sessions/{id}/start"),
            serde_json::json!({}),
        )
        .await;
        assert!(
            start.status().is_success(),
            "public Start returned {}",
            start.status()
        );
        let now = Some(std::time::Instant::now());
        let mut cadence = crate::server::acp_reconciler::ReapCadence {
            idle: now,
            rate_limit: now,
            terminal_repair: now,
            ..Default::default()
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::server::acp_reconciler::reconcile_acp_workers(
                &state,
                &mut Default::default(),
                &mut cadence,
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
            ),
        )
        .await
        .expect("public Start's reconciliation timed out");
        let started = load(id);
        let log = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            log.lines().filter(|line| line.starts_with("run ")).count(),
            1,
            "{log}"
        );
        assert_eq!(started.sandbox_pin.unwrap().container_id, guest);
        assert_eq!(
            std::fs::read_to_string(resources.join(&guest).join("running")).unwrap(),
            "true"
        );
        assert_eq!(workers.lock().unwrap().len(), 1);
        expect_no_hooks(&log);
        if cut != FirstGuestCut::BeforeStartHook {
            return;
        }

        let old_guest = resources.join("legacy-guest");
        std::fs::create_dir(&old_guest).unwrap();
        std::fs::write(old_guest.join("name"), &legacy_name).unwrap();
        std::fs::write(old_guest.join("running"), "true").unwrap();
        let stop = post(
            app.clone(),
            &format!("/api/sessions/{}/stop", legacy.id),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(stop.status(), StatusCode::CONFLICT);
        assert_eq!(
            stop.headers()[crate::daemon::ERROR_CODE_HEADER],
            "sandbox_cleanup_recovery_required"
        );
        let unknown = load(&legacy.id);
        assert_eq!(unknown.status, Status::Stopped);
        assert!(unknown.sandbox_cleanup.is_some());
        let start = post(
            app,
            &format!("/api/sessions/{}/start", legacy.id),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(start.status(), StatusCode::CONFLICT);
        assert_eq!(
            start.headers()[crate::daemon::ERROR_CODE_HEADER],
            "sandbox_cleanup_recovery_required"
        );
        assert_eq!(
            std::fs::read_to_string(old_guest.join("running")).unwrap(),
            "true"
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), log);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_stops_the_pinned_container_only_for_the_committed_generation() {
        use crate::acp::protocol::StopAcpWorkerBody;
        for (kill, superseded) in [
            (None, false),
            (None, true),
            (Some(false), false),
            (Some(true), false),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let runtime = tempfile::tempdir().unwrap();
            let (pin, calls) =
                crate::session::test_support::fake_retryable_docker_pin(runtime.path());
            std::fs::write(runtime.path().join("allow"), "").unwrap();
            let container_id = pin.container_id.clone();
            let mut row = Instance::new("sandboxed stop", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.status = Status::Running;
            row.tool = "claude".into();
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: Some(container_id.clone()),
                image: "img".into(),
                container_name: "aoe-sandboxed-stop".into(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            row.sandbox_pin = Some(pin);
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            if let Some(kill) = kill {
                let body = if kill {
                    StopAcpWorkerBody::kill()
                } else {
                    StopAcpWorkerBody::stop(0)
                };
                let (mut child, _) = live_runner(&row).await;
                let response = crate::server::api::stop_acp_worker(
                    State(state),
                    Path(row.id.clone()),
                    Ok(Json(body)),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                assert!(child.try_wait().unwrap().is_some());
                assert!(worker_registry::load_strict(&row.id).unwrap().is_none());
            } else {
                let worker_state = state.clone();
                let id = row.id.clone();
                let mut committed = tokio::task::spawn_blocking(move || {
                    commit_structured_user_stop(
                        worker_state,
                        "default",
                        &id,
                        StructuredStopTarget::SESSION,
                    )
                })
                .await
                .unwrap()
                .unwrap();
                if superseded {
                    committed.generation += 1;
                }
                let _ = finish_structured_user_stop(&state, &row.id, committed, None).await;
            }
            let log = std::fs::read_to_string(&calls).unwrap_or_default();
            if superseded || kill == Some(true) {
                assert!(log.is_empty(), "{log}");
            } else {
                let stops = log
                    .lines()
                    .filter(|line| line.contains(" stop "))
                    .collect::<Vec<_>>();
                assert_eq!(stops.len(), 1, "{log}");
                assert!(
                    stops[0].ends_with(&format!("stop -t 5 {container_id}")),
                    "{log}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_checks_the_legacy_podman_id_before_manual_recovery() {
        use crate::session::test_support::{fake_sandbox_pin, isolate_app_dir, write_script};

        let _home = isolate_app_dir();
        let runtime = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        let (mut pin, calls) = fake_sandbox_pin(runtime.path(), &id, 0, "");
        pin.runtime.kind = crate::session::ContainerRuntimeName::Podman;
        pin.runtime.endpoint = "local://podman".into();
        let observed = runtime.path().join("observed");
        let denied = runtime.path().join("denied");
        let stopped = runtime.path().join("stopped");
        write_script(
            &pin.runtime.program,
            &format!(
                r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  '--remote=false container inspect -f {{{{.ID}}}}|{{{{json .State.Running}}}} {id}')
    target=$(cat '{}') || {{ echo 'container not found' >&2; exit 1; }}
    if [ -f '{}' ]; then printf '%s|false\n' "$target"; else printf '%s|true\n' "$target"; fi ;;
  '--remote=false stop -t 5 {id}') test ! -f '{}' && : > '{}' ;;
  *) exit 64 ;;
esac"#,
                calls.display(),
                observed.display(),
                stopped.display(),
                denied.display(),
                stopped.display()
            ),
        );
        for (observed_id, stop_fails, via_delete) in [
            (None, false, true),
            (Some("other-id"), false, false),
            (Some(id.as_str()), true, true),
            (Some(id.as_str()), false, false),
        ] {
            let mut row = Instance::new("legacy sandbox", runtime.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.status = Status::Running;
            row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "fake", "container_name": "legacy", "container_id": id,
        })).unwrap());
            row.sandbox_pin = Some(pin.clone());
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            std::fs::write(&calls, "").unwrap();
            if let Some(id) = observed_id {
                std::fs::write(&observed, id).unwrap();
            }
            if stop_fails {
                std::fs::write(&denied, "").unwrap();
            } else if denied.exists() {
                std::fs::remove_file(&denied).unwrap();
            }
            let (at, session) = (State(state.clone()), Path(row.id.clone()));
            let response = if via_delete {
                crate::server::api::shutdown_acp(
                    at,
                    session,
                    axum::extract::Query(Default::default()),
                )
                .await
                .into_response()
            } else {
                stop_session(at, session, axum::body::Bytes::new())
                    .await
                    .into_response()
            };
            let target_verified = observed_id == Some(id.as_str());
            if target_verified && !stop_fails {
                assert!(response.status().is_success());
            } else {
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let body = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "sandbox_cleanup_recovery_required");
            }
            let log = std::fs::read_to_string(&calls).unwrap();
            assert_eq!(
                log.lines().next(),
                Some(format!("--remote=false container inspect -f {{{{.ID}}}}|{{{{json .State.Running}}}} {id}").as_str())
            );
            assert_eq!(
                log.lines().filter(|line| line.contains(" stop ")).count(),
                usize::from(target_verified)
            );
            assert_eq!(stopped.exists(), target_verified && !stop_fails);
            let retained =
                crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(retained.sandbox_pin, row.sandbox_pin);
            assert_eq!(retained.status, Status::Stopped);
            assert!(retained.is_idle_dormant() && retained.lifecycle_reservation.is_none());
            assert_eq!(
                retained.sandbox_cleanup.is_some(),
                !target_verified || stop_fails
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn structured_stop_leaves_the_pinned_container_when_retirement_is_unproven() {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let (pin, calls) =
            crate::session::test_support::fake_sandbox_pin(runtime.path(), "c1", 0, "");
        let mut row = Instance::new("unproven retirement", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.status = Status::Running;
        row.tool = "claude".into();
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("c1".into()),
            image: "img".into(),
            container_name: "aoe-unproven".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        row.sandbox_pin = Some(pin);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        // An unattested live runner cannot be proven retired.
        let (_runner, mut record) = live_runner(&row).await;
        record.runner_identity = None;
        worker_registry::save(&record).unwrap();
        let response = stop_structured_with_commit(
            &state,
            "default".into(),
            &row.id,
            StructuredStopTarget::SESSION,
            None,
        )
        .await
        .expect_err("unproven retirement must not report success");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .is_empty(),
            "the container must not be stopped before retirement is proven"
        );
    }

    async fn conditional_stop_fixture(
        pending_initial_turn: Option<crate::session::PendingInitialTurn>,
    ) -> (impl Sized, Arc<AppState>, Instance) {
        let home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("stale stop", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.status = Status::Running;
        row.tool = "claude".into();
        row.pending_initial_turn = pending_initial_turn;
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        ((home, project), state, row)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_refuses_a_recreated_profile_without_effect() -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::RunnerIdentity;

        let (_guards, state, row) = conditional_stop_fixture(None).await;
        let (mut child, record) = live_runner(&row).await;
        let bound = state.bind_profile_for_retirement("default".into()).await?;
        let source = crate::session::get_profile_dir_path("default")?;
        let original = source.with_file_name("original");
        let target = StructuredStopTarget::Worker {
            runner: RunnerIdentity::from_record(&record),
            term_grace: std::time::Duration::ZERO,
            worker_only: false,
            profile_retention: bound.retain_for_worker(&state).unwrap(),
            storage: bound.storage,
        };
        std::fs::rename(&source, &original)?;
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let replacement_path = source.join("sessions.json");
        let original_path = original.join("sessions.json");
        let replacement = std::fs::read(&replacement_path)?;
        let original = std::fs::read(&original_path)?;
        let record_path = worker_registry::record_path(&row.id)?;
        let record_bytes = std::fs::read(&record_path)?;

        let response = stop_structured_with_commit(&state, "default".into(), &row.id, target, None)
            .await
            .expect_err("the replacement store must not receive the stop");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()["aoe-error-code"], "stale_target");
        assert_eq!(std::fs::read(&replacement_path)?, replacement);
        assert_eq!(std::fs::read(&original_path)?, original);
        assert_eq!(std::fs::read(&record_path)?, record_bytes);
        assert!(!worker_registry::stop_requested(&row.id));
        assert!(child.try_wait()?.is_none());
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_reports_pending_after_durable_commit() -> anyhow::Result<()> {
        use crate::acp::protocol::StopAcpWorkerBody;
        use crate::process::worker_registry::ScopeOwnership;

        let continuation = crate::session::PendingInitialTurn::acp_restart_continuation(
            "Resume the interrupted turn".into(),
            vec![crate::daemon::PromptAttachmentRef {
                id: "image".into(),
                kind: crate::daemon::PromptAttachmentKind::Image,
                mime_type: "image/png".into(),
                name: None,
                size: 12,
            }],
            Some(123),
        );
        for (request, retained) in [
            (StopAcpWorkerBody::stop(0), None),
            (StopAcpWorkerBody::kill(), Some(&continuation)),
        ] {
            let (_guards, state, row) = conditional_stop_fixture(Some(continuation.clone())).await;
            let restart = state
                .acp_supervisor
                .try_begin_restart_with_reason(&row.id)
                .await
                .unwrap();
            restart.carried().extend(vec![Default::default()]);
            let (_child, mut record) = live_runner(&row).await;
            record.scope = ScopeOwnership::Unresolved;
            worker_registry::save(&record)?;
            let response = crate::server::api::stop_acp_worker(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Json(request)),
            )
            .await;

            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                ApiErrorCode::AcpWorkerRetirementPending.as_str()
            );
            let stopped = Storage::open_unwatched("default")?.load()?.remove(0);
            assert_eq!(stopped.id, row.id);
            assert_eq!(stopped.status, Status::Stopped);
            assert!(stopped.lifecycle_generation > row.lifecycle_generation);
            assert!(stopped.lifecycle_reservation_is_owned(
                LifecycleOperation::Stop,
                stopped.lifecycle_generation
            ));
            assert_eq!(stopped.pending_initial_turn.as_ref(), retained);
            assert_eq!(restart.is_cancelled(), retained.is_none());
            assert_eq!(restart.carried().take().is_empty(), retained.is_none());
            state.shutdown.cancel();
            state.runtime.work.drain().await;
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn exact_stop_reports_pending_even_when_commit_adoption_fails() -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::RunnerIdentity;
        use crate::process::worker_registry::ScopeOwnership;

        let (_guards, state, row) = conditional_stop_fixture(None).await;
        let (_child, mut record) = live_runner(&row).await;
        record.scope = ScopeOwnership::Unresolved;
        worker_registry::save(&record)?;
        let bound = state.bind_profile_for_retirement("default".into()).await?;
        let target = StructuredStopTarget::Worker {
            runner: RunnerIdentity::from_record(&record),
            term_grace: std::time::Duration::ZERO,
            worker_only: false,
            profile_retention: bound.retain_for_worker(&state).unwrap(),
            storage: bound.storage,
        };
        let commit_state = state.clone();
        let id = row.id.clone();
        let committed = tokio::task::spawn_blocking(move || {
            let failing_state = commit_state.clone();
            crate::server::session_store::before_next_adoption_for_test(move || {
                failing_state
                    .canonical_metadata
                    .blocking_write()
                    .profiles
                    .clear();
            });
            commit_structured_user_stop(commit_state, "default", &id, target)
        })
        .await??;
        assert!(committed
            .publication
            .as_ref()
            .is_err_and(|e| e.is::<crate::session::SessionCommitApplied>()));

        let response = finish_structured_user_stop(&state, &row.id, committed, None)
            .await
            .expect_err("retirement is still unproven");
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "acp_worker_retirement_pending"
        );
        assert_eq!(
            Storage::open_unwatched("default")?.load()?[0].status,
            Status::Stopped
        );
        state.shutdown.cancel();
        state.runtime.work.drain().await;
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn conditional_stop_rechecks_its_turn_where_the_worker_is_captured() {
        use crate::acp::acp_client::TurnTracker;
        let (_guards, state, row) = conditional_stop_fixture(None).await;

        let tracker = Arc::new(TurnTracker::default());
        let claimed = tracker.begin_for_test();
        let (_, claim) = tracker.claim_stop(claimed);
        let probe = claim.probe();
        // The claimed turn is replaced between the claim and the capture.
        tracker.begin_for_test();
        let response = stop_structured_with_commit(
            &state,
            "default".into(),
            &row.id,
            StructuredStopTarget::Session {
                turn: probe,
                highest_seq: None,
            },
            None,
        )
        .await
        .expect_err("a stale turn must refuse the stop");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers().get("aoe-error-code").unwrap(),
            "stale_target"
        );
        let stored = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stored.lifecycle_generation, row.lifecycle_generation);

        // A live turn is not ownable without a worker lease.
        let live = tracker.begin_for_test();
        let (_, claim) = tracker.claim_stop(live);
        assert_stale(&state, &row.id, claim.probe()).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn highest_sequence_stop_is_ordered_with_publication() {
        let (_guards, state, row) = conditional_stop_fixture(None).await;
        // A publication before capture invalidates an earlier boundary.
        state.acp_supervisor.test_publish_worker_attached(&row.id);
        let worker_state = state.clone();
        let id = row.id.clone();
        let err = tokio::task::spawn_blocking(move || {
            commit_structured_user_stop(
                worker_state,
                "default",
                &id,
                StructuredStopTarget::Session {
                    turn: None,
                    highest_seq: Some(0),
                },
            )
        })
        .await
        .unwrap()
        .err()
        .expect("advanced history must refuse the stop");
        assert!(err.is::<crate::server::session_store::StopHistoryAdvanced>());
        let stored = Storage::open_unwatched("default").unwrap().load().unwrap();
        assert_eq!(stored[0].status, Status::Running);
        assert!(stored[0].lifecycle_reservation.is_none());

        state.acp_supervisor.hydrate_seqs([(row.id.clone(), 2)]);
        let worker_state = state.clone();
        let id = row.id.clone();
        let err = tokio::task::spawn_blocking(move || {
            commit_structured_user_stop(
                worker_state,
                "default",
                &id,
                StructuredStopTarget::Session {
                    turn: None,
                    highest_seq: Some(1),
                },
            )
        })
        .await
        .unwrap()
        .err()
        .expect("allocated but unpersisted activity must refuse the stop");
        assert!(err.is::<crate::server::session_store::StopHistoryAdvanced>());
        state.acp_supervisor.hydrate_seqs([(row.id.clone(), 1)]);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let id = row.id.clone();
        let commit = tokio::task::spawn_blocking(move || {
            BEFORE_CONDITIONAL_STOP_WRITE.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }));
            });
            commit_structured_user_stop(
                worker_state,
                "default",
                &id,
                StructuredStopTarget::Session {
                    turn: None,
                    highest_seq: Some(1),
                },
            )
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), entered_rx)
            .await
            .expect("stop reached its mutation")
            .unwrap();
        assert!(state.acp_supervisor.test_seq_counter_held(&row.id));

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let publisher_state = state.clone();
        let id = row.id.clone();
        let publisher = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            publisher_state
                .acp_supervisor
                .test_publish_worker_attached(&id);
            Storage::open_unwatched("default").unwrap().load().unwrap()[0].status
        });
        started_rx.await.unwrap();
        assert_eq!(state.acp_supervisor.latest_seq(&row.id), 1);
        release_tx.send(()).unwrap();
        commit.await.unwrap().expect("conditional stop commits");
        assert_eq!(publisher.await.unwrap(), Status::Stopped);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn acp_stop_worker_reserves_retirement_across_the_commit_to_adoption_gap() {
        use crate::acp::runner_lifecycle::RunnerIdentity;
        use crate::server::acp_reconciler::WorkerRetirementClaim;
        let (_guards, state, row) = conditional_stop_fixture(None).await;
        let (_child, record) = live_runner(&row).await;
        let runner = RunnerIdentity::from_record(&record);
        let bound = state
            .bind_profile_for_retirement("default".into())
            .await
            .unwrap();
        let profile_retention = bound.retain_for_worker(&state).unwrap();
        let committed = tokio::task::spawn_blocking({
            let state = state.clone();
            let id = row.id.clone();
            move || {
                commit_structured_user_stop(
                    state,
                    "default",
                    &id,
                    StructuredStopTarget::Worker {
                        runner,
                        term_grace: std::time::Duration::ZERO,
                        worker_only: false,
                        storage: bound.storage,
                        profile_retention,
                    },
                )
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            Storage::open_unwatched("default").unwrap().load().unwrap()[0].status,
            Status::Stopped
        );
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        assert!(WorkerRetirementClaim::try_acquire(&state, &row.id, runner).is_none());
        finish_structured_user_stop(&state, &row.id, committed, None)
            .await
            .unwrap();
        assert!(WorkerRetirementClaim::try_acquire(&state, &row.id, runner).is_some());
    }

    /// A worker respawned since the claim (another epoch) does not own the turn.
    #[tokio::test]
    #[serial_test::serial]
    async fn conditional_stop_refuses_a_respawned_worker() {
        use crate::acp::acp_client::TurnTracker;
        let (_guards, state, row) = conditional_stop_fixture(None).await;
        let lease = state.acp_supervisor.admit_running_for_test(&row.id);
        let earlier = Arc::new(TurnTracker::default());
        earlier.set_generation(lease.epoch() + 1);
        let live = earlier.begin_for_test();
        let (_, claim) = earlier.claim_stop(live);
        assert_stale(&state, &row.id, claim.probe()).await;
    }

    async fn assert_stale(
        state: &Arc<AppState>,
        id: &str,
        probe: Option<crate::acp::acp_client::TurnProbe>,
    ) {
        let response = stop_structured_with_commit(
            state,
            "default".into(),
            id,
            StructuredStopTarget::Session {
                turn: probe,
                highest_seq: None,
            },
            None,
        )
        .await
        .expect_err("a turn this worker does not own must refuse the stop");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let stored = Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stored.status, Status::Running);
        assert!(stored.lifecycle_reservation.is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_stop_keeps_commit_failure_and_adoption_failure_distinct() {
        for adoption_failure in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new("stop commit boundary", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.status = Status::Running;
            if !adoption_failure {
                row.lifecycle_generation = u64::MAX;
            }
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let (mut runner, record) = live_runner(&row).await;
            let worker_state = state.clone();
            let id = row.id.clone();
            let committed = tokio::task::spawn_blocking(move || {
                if adoption_failure {
                    let failing_state = worker_state.clone();
                    crate::server::session_store::before_next_adoption_for_test(move || {
                        failing_state
                            .canonical_metadata
                            .blocking_write()
                            .profiles
                            .clear();
                    });
                }
                commit_structured_user_stop(
                    worker_state,
                    "default",
                    &id,
                    StructuredStopTarget::SESSION,
                )
            })
            .await
            .unwrap();
            assert!(
                runner.try_wait().unwrap().is_none(),
                "admission commit cannot retire before its outcome"
            );
            if adoption_failure {
                let committed =
                    committed.expect("committed stop must retain physical retirement authority");
                assert!(committed
                    .publication
                    .as_ref()
                    .unwrap_err()
                    .is::<crate::session::SessionCommitApplied>());
                let response = finish_structured_user_stop(&state, &row.id, committed, None)
                    .await
                    .expect_err("unconfirmed adoption cannot report success");
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                let body = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["error"], "outcome_unconfirmed");
                tokio::time::timeout(std::time::Duration::from_secs(5), runner.wait())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(worker_registry::load(&row.id).unwrap().is_none());
                let stored = Storage::open_unwatched("default")
                    .unwrap()
                    .load()
                    .unwrap()
                    .remove(0);
                assert_eq!(stored.status, Status::Stopped);
                assert!(stored.is_idle_dormant());
                assert!(stored.lifecycle_reservation.is_none());
            } else {
                let error = match committed {
                    Ok(_) => panic!("overflowed stop generation must not commit"),
                    Err(error) => error,
                };
                assert!(error.is::<crate::session::LifecycleReservationError>());
                assert_eq!(
                    worker_registry::load(&row.id).unwrap().unwrap().pid,
                    record.pid
                );
                let stored = Storage::open_unwatched("default")
                    .unwrap()
                    .load()
                    .unwrap()
                    .remove(0);
                assert_eq!(stored.status, Status::Running);
                assert_eq!(stored.lifecycle_generation, u64::MAX);
                assert!(!stored.is_idle_dormant());
                runner.kill().await.unwrap();
                worker_registry::retire_selected(&record).unwrap();
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn internal_shutdown_idle_and_detach_do_not_commit_user_stop_admission() {
        for reason in ["provider_switch", "idle", "detach"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new(reason, project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            row.status = Status::Running;
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let (mut runner, record) = live_runner(&row).await;
            state
                .acp_supervisor
                .test_install_attached(
                    &row.id,
                    crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record),
                )
                .await;
            match reason {
                "provider_switch" => state.acp_supervisor.shutdown(&row.id).await.unwrap(),
                "idle" => state
                    .acp_supervisor
                    .shutdown_idle(&row.id, None)
                    .await
                    .unwrap(),
                "detach" => state.acp_supervisor.detach_all().await,
                _ => unreachable!(),
            }
            let stored = Storage::open_unwatched("default")
                .unwrap()
                .load()
                .unwrap()
                .remove(0);
            assert_eq!(stored.status, Status::Running, "{reason}");
            assert_eq!(
                stored.lifecycle_generation, row.lifecycle_generation,
                "{reason}"
            );
            assert!(!stored.is_idle_dormant(), "{reason}");
            assert!(
                worker_registry::stop_intent(&row.id).unwrap().is_none(),
                "{reason}"
            );
            let admission = crate::acp::supervisor::LaunchAdmission {
                store: Arc::new(Storage::open_unwatched("default").unwrap()),
                generation: stored.lifecycle_generation,
                namespace: None,
            };
            let mut child = crate::acp::supervisor::with_durable_launch(
                Some(admission),
                row.id.clone(),
                || {
                    std::process::Command::new("true")
                        .spawn()
                        .map_err(|error| crate::acp::acp_client::AcpError::Spawn(error.to_string()))
                },
            )
            .await
            .unwrap();
            assert!(child.wait().unwrap().success());
            if runner.try_wait().unwrap().is_none() {
                runner.kill().await.unwrap();
            }
            worker_registry::retire_selected(&record).unwrap();
        }
    }
}

fn snooze_reservation_refusal(
    state: &AppState,
    inst: &Instance,
) -> Option<axum::response::Response> {
    if !inst.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()) {
        return None;
    }
    let error: anyhow::Error = inst
        .lifecycle_reservation
        .as_ref()
        .map_or(LifecycleTargetError::Busy.into(), |reservation| {
            crate::session::LifecycleReservationError::Busy(reservation.op).into()
        });
    lifecycle_rejection(state, &error)
}

pub async fn update_session_snooze(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateSnoozeBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };

    if body.use_default && body.minutes.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "use_default and minutes are mutually exclusive".to_string(),
        );
    }
    // Share the CLI and TUI duration bounds.
    if let Some(minutes) = body.minutes {
        if let Err(msg) = crate::session::validate_snooze_duration(minutes as u64) {
            return api_error(StatusCode::BAD_REQUEST, "validation_failed", msg);
        }
    }

    let namespace = state.profile_namespace.read().await;
    // Submission precedes the instance lock for worker teardown.
    let Some(_submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return crate::server::api::session_not_found();
    };
    let lock = state.instance_lock(&id).await;
    let _guard = lock.lock().await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }

    let (was_structured_view, profile) = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return crate::server::api::session_not_found();
        };
        if let Some(response) = snooze_reservation_refusal(&state, inst) {
            return response;
        }

        let structured_view = inst.is_structured();
        (structured_view, inst.source_profile.clone())
    };

    let minutes = if body.use_default {
        let minutes = match crate::session::config::profile_config::resolve_config(&profile) {
            Ok(config) => config.session.snooze_duration_minutes,
            Err(e) => {
                return crate::server::api::api_error_with_code_header(
                    crate::daemon::ApiErrorCode::InvalidSnoozeDuration,
                    format!("could not read the config for profile '{profile}': {e:#}"),
                );
            }
        };
        if let Err(msg) = crate::session::validate_snooze_duration(minutes as u64) {
            return crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::InvalidSnoozeDuration,
                msg,
            );
        }
        Some(minutes)
    } else {
        body.minutes
    };

    let persist_id = id.clone();
    let refusal_state = state.clone();
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "snooze update",
        move |instances| {
            let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) else {
                return Err(crate::server::api::session_not_found());
            };
            // A reservation written by another process is absent from the in-memory row.
            if let Some(response) = snooze_reservation_refusal(&refusal_state, inst) {
                return Err(response);
            }
            match minutes {
                Some(m) => inst.snooze(m),
                None => inst.unsnooze(),
            }
            Ok(())
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    if minutes.is_some() {
        tracing::info!(target: "session.lifecycle", session = %id, ?minutes, structured = was_structured_view, "session snoozed");
    } else {
        tracing::info!(target: "session.lifecycle", session = %id, structured = was_structured_view, "session woken");
    }

    // Preserve the transcript; reconciliation resumes it after snooze expires.
    if was_structured_view && minutes.is_some() {
        match state.acp_supervisor.shutdown(&id).await {
            Ok(()) | Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) => {}
            Err(e) => tracing::warn!(
                target: "acp.supervisor",
                session = %id,
                "shutdown during snooze failed: {e}"
            ),
        }
    }

    drop(_guard);
    drop(_submission);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Set an explicit unread target; a disabled indicator leaves the row unchanged.
pub async fn update_session_unread(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateUnreadBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let mark_unread = body.unread;

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let _guard = lock.lock().await;
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }

    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return crate::server::api::session_not_found();
        };
        inst.source_profile.clone()
    };

    // A disabled indicator leaves the durable row untouched.
    if crate::session::unread_enabled() {
        let persist_id = id.clone();
        let committed = commit_profile_update(
            &state,
            profile,
            "unread update",
            move |instances| {
                if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                    if mark_unread {
                        inst.mark_unread();
                    } else {
                        inst.mark_read();
                    }
                }
            },
            None,
        )
        .await;
        if let Err(response) = committed {
            return response;
        }
    }

    drop(_guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Hooks run without the lifecycle lock, so a launch whose reservation a newer restart took
/// over reaches the restore after that restart wrote its own arguments. The stale launch must
/// leave the newer owner's row alone; the owner still puts back what its own failed launch
/// never delivered.
#[cfg(test)]
mod restore_replaced_tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn a_superseded_launch_leaves_a_newer_restarts_arguments() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        let mut row = Instance::new("superseded", "/tmp/restore-superseded");
        row.id = "restore-superseded".into();
        row.source_profile = profile.clone();
        row.tool = "omp".into();
        row.command = "omp --model haiku".into();
        row.extra_args = "--model haiku 'first'".into();
        row.status = Status::Stopped;
        crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
        let store = crate::session::Storage::new_unwatched(&profile)?;
        let stale_generation = row.lifecycle_generation;

        // The newer restart admitted a turn of its own and owns the row now.
        store.update(|rows, _| {
            rows[0].lifecycle_generation = stale_generation + 1;
            rows[0].extra_args = "--model haiku 'first' 'newer turn'".into();
            Ok(())
        })?;

        let mut stale = row.clone();
        stale.extra_args = "--model haiku 'stale turn'".into();
        stale.replaced_extra_args = Some("--model haiku 'first'".into());
        stale.extra_args_delivered_turns = Some(vec!["first".into()]);
        restore_replaced_arguments(&mut stale, stale_generation, &store);
        let stored = store.load()?;
        assert_eq!(
            stored[0].extra_args, "--model haiku 'first' 'newer turn'",
            "a superseded launch wrote over the newer restart's arguments"
        );

        // The launch that still owns the row puts its own undelivered turn back.
        let mut owner = row.clone();
        owner.lifecycle_generation = stale_generation + 1;
        owner.extra_args = "--model haiku 'first' 'newer turn'".into();
        owner.replaced_extra_args = Some("--model haiku 'first'".into());
        owner.extra_args_delivered_turns = Some(vec!["first".into()]);
        owner.command_delivered_turns = Some(Vec::new());
        restore_replaced_arguments(&mut owner, stale_generation + 1, &store);
        let stored = store.load()?;
        assert_eq!(stored[0].extra_args, "--model haiku 'first'");
        assert_eq!(owner.extra_args_delivered_turns, None);
        assert_eq!(owner.command_delivered_turns, None);

        let retry = replaced_launch_fields(
            (&owner.command, &stored[0].extra_args),
            &owner.command,
            "omp",
            &crate::daemon::RestartSessionBody {
                extra_args: Some("--model haiku 'first' 'newer turn'".into()),
                ..Default::default()
            },
            crate::session::capture::PreviousLaunch::Declared(&Default::default()),
            &Default::default(),
        );
        assert_eq!(retry.delivered_extra_args, Some(vec!["first".to_string()]));
        Ok(())
    }
}

/// Only a turn the conversation has not received makes a restart a replacement, whatever field
/// the restart carries it in.
#[cfg(test)]
mod replaced_launch_tests {
    use super::*;

    fn restart(
        command_override: Option<&str>,
        extra_args: Option<&str>,
    ) -> crate::daemon::RestartSessionBody {
        crate::daemon::RestartSessionBody {
            command_override: command_override.map(Into::into),
            extra_args: extra_args.map(Into::into),
            ..Default::default()
        }
    }

    fn delivered(
        outgoing: (&str, &str),
        default_command: &str,
        body: &crate::daemon::RestartSessionBody,
    ) -> (Option<Vec<String>>, Option<Vec<String>>) {
        // The delivered words do not depend on what a rollback would restore, so the stored
        // command here is the effective one.
        let replaced = replaced_launch_fields(
            outgoing,
            outgoing.0,
            default_command,
            body,
            crate::session::capture::PreviousLaunch::Declared(&Default::default()),
            &Default::default(),
        );
        (replaced.delivered_extra_args, replaced.delivered_command)
    }

    #[test]
    fn only_a_changed_startup_turn_is_a_replacement() {
        let outgoing = ("omp --model haiku", "'fix the parser'");
        for (body, expected, label) in [
            (
                restart(Some("omp --model haiku 'fix the parser'"), Some("")),
                (None, None),
                "the same turn moved into the command",
            ),
            (
                restart(None, Some("--model sonnet 'fix the parser'")),
                (None, None),
                "a flag-only edit",
            ),
            (
                restart(Some("omp --model haiku 'fix the lexer'"), None),
                (None, Some(Vec::new())),
                "a new turn in the command",
            ),
            (
                restart(None, Some("--model haiku 'fix the lexer'")),
                (Some(Vec::new()), None),
                "a new turn in the arguments",
            ),
        ] {
            assert_eq!(delivered(outgoing, "omp", &body), expected, "{label}");
        }
        // A row that stores no command launches the agent's default one, so its turn still
        // reads as a turn rather than as unreadable text.
        assert_eq!(
            delivered(
                ("omp", "--model haiku 'fix it'"),
                "omp",
                &restart(None, Some("--model haiku 'fix it'")),
            ),
            (None, None),
            "a flag-only edit on the default command"
        );
        assert_eq!(
            delivered(
                ("omp", "--model haiku 'fix it'"),
                "omp",
                &restart(Some("omp 'fix it'"), Some("")),
            ),
            (None, None),
            "the default command's turn moved into the command"
        );
    }

    /// A command edit can turn an unchanged argument into a turn. The arguments must keep
    /// their text, and only the edited command is restored so a retry still owes that turn.
    #[test]
    fn a_command_edit_that_makes_an_unchanged_argument_positional_sends_it() {
        let replaced = replaced_launch_fields(
            ("omp --model", "haiku"),
            "omp --model",
            "omp",
            &restart(Some("omp --model sonnet"), None),
            crate::session::capture::PreviousLaunch::Declared(&Default::default()),
            &Default::default(),
        );
        assert_eq!(replaced.delivered_extra_args, Some(Vec::new()));
        assert_eq!(replaced.delivered_command, None);
        assert!(replaced.previous_extra_args.is_none());
        assert_eq!(replaced.previous_command.as_deref(), Some("omp --model"));
    }
}
