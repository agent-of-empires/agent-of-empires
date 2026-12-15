//! Group/notification/diff-base updates and the shared persist helper.

use super::*;
use crate::daemon::SetBaseRefusal;
use crate::server::api::api_error_with_code_header;
use crate::session::diff_base::{apply_diff_base_update, DiffBaseUpdateError};

/// Assign an implicit group, or move a Session and persist its destination.
pub async fn update_session_group(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Result<Json<UpdateGroupBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    use crate::daemon::{ApiErrorCode, MoveSessionGroupOutcome, RUNTIME_EPOCH_HEADER};

    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let (group, selection) = match body {
        UpdateGroupBody::Assign { group } => {
            if let Err(message) = validate_display_label(&group, "group") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "message": message })),
                )
                    .into_response();
            }
            (group, None)
        }
        UpdateGroupBody::Move {
            destination,
            identifier,
        } => {
            if !headers.contains_key(RUNTIME_EPOCH_HEADER) {
                return api_error_with_code_header(
                    ApiErrorCode::RuntimeEpochMismatch,
                    "An epoch is required to persist a Session's group.",
                );
            }
            if !destination.path.is_empty() {
                if let Err(response) = crate::server::api::groups::validate_location(&destination) {
                    return response;
                }
            }
            (destination.path, Some((destination.profile, identifier)))
        }
    };

    let namespace = state.profile_namespace.clone().read_owned().await;
    let guard = state.instance_lock(&id).await.lock_owned().await;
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
    let stale_target =
        || api_error_with_code_header(ApiErrorCode::StaleTarget, "Session selection changed");
    if selection
        .as_ref()
        .is_some_and(|(selected, _)| *selected != profile)
    {
        return stale_target();
    }
    let identifier = selection.map(|(_, identifier)| identifier);
    let cityhall = state.cityhall_mode;

    let persist_id = id.clone();
    let value = group.clone();
    let committed = commit_profile_update_with_store(
        &state,
        profile,
        "group update",
        move |rows, groups| {
            let Some(identifier) = identifier else {
                if let Some(row) = rows.iter_mut().find(|row| row.id == persist_id) {
                    row.group_path = group;
                }
                return Ok(None);
            };
            let (index, _) = aoe_daemon_client::lookup_session(
                &identifier,
                rows.iter()
                    .enumerate()
                    .filter(|(_, row)| !cityhall || row.is_structured()),
            )
            .ok()
            .filter(|(_, row)| row.id == persist_id)
            .ok_or_else(stale_target)?;
            let persist_group = !group.is_empty();
            let previous_group = std::mem::replace(&mut rows[index].group_path, group);
            if persist_group {
                *groups = crate::session::GroupTree::new_with_groups(rows, groups).get_all_groups();
            }
            Ok(Some(MoveSessionGroupOutcome { previous_group }))
        },
        None,
        None,
        (guard, namespace),
    )
    .await;
    let outcome = match committed {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    tracing::info!(target: "session.sync", session = %id, field = "group", %value, "session updated");
    match outcome {
        Some(outcome) => match state.runtime.publish(&state).await {
            Ok(snapshot) => {
                crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
            }
            Err(_) => outcome_unconfirmed_response(),
        },
        None => crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await,
    }
}

/// Holds the profile namespace and each session's lock in id order, so a caller can re-check its authority
/// against the committed state and then write with no other write in between.
pub(crate) async fn lock_sessions_for_write<'a>(
    state: &'a Arc<AppState>,
    ids: &[&str],
) -> impl Sized + use<'a> {
    let namespace = state.profile_namespace.read().await;
    let mut ordered: Vec<&str> = ids.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    let mut guards = Vec::with_capacity(ordered.len());
    for id in ordered {
        guards.push(state.instance_lock(id).await.lock_owned().await);
    }
    (namespace, guards)
}

/// Stores the session's own `mcp.access` layer. The caller has already decided it may.
pub(crate) async fn commit_session_mcp_access(
    state: &Arc<AppState>,
    id: &str,
    level: aoe_daemon_client::McpAccess,
) -> Result<(), axum::response::Response> {
    let _held = lock_sessions_for_write(state, &[id]).await;
    commit_session_mcp_access_locked(state, id, level).await
}

/// [`commit_session_mcp_access`] for a caller that already holds [`lock_sessions_for_write`].
/// A level written this way settles a pending request for a level it covers as granted; any
/// other pending request stays.
pub(crate) async fn commit_session_mcp_access_locked(
    state: &Arc<AppState>,
    id: &str,
    level: aoe_daemon_client::McpAccess,
) -> Result<(), axum::response::Response> {
    write_session_mcp_access_locked(state, id, level).await?;
    state.access_requests.settle_covered_escalation(id, level);
    Ok(())
}

/// Writes the level and leaves the pending request for the caller to settle.
async fn write_session_mcp_access_locked(
    state: &Arc<AppState>,
    id: &str,
    level: aoe_daemon_client::McpAccess,
) -> Result<(), axum::response::Response> {
    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return Err(crate::server::api::session_not_found());
        };
        inst.source_profile.clone()
    };
    let persist_id = id.to_string();
    commit_profile_update(
        state,
        profile,
        "mcp access update",
        move |instances| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                inst.mcp_access = level;
            }
        },
        None,
    )
    .await?;
    tracing::info!(target: "session.sync", session = %id, field = "mcp_access", value = level.as_str(), "session updated");
    Ok(())
}

/// Makes `parent` manage the session, or with `None` releases it as reclaiming ownership does.
/// The caller holds [`lock_sessions_for_write`] and has already decided it may.
pub(crate) async fn commit_session_parent_locked(
    state: &Arc<AppState>,
    id: &str,
    parent: Option<String>,
) -> Result<(), axum::response::Response> {
    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return Err(crate::server::api::session_not_found());
        };
        inst.source_profile.clone()
    };
    let persist_id = id.to_string();
    let value = parent.clone().unwrap_or_default();
    commit_profile_update(
        state,
        profile,
        "parent update",
        move |instances| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                match parent {
                    Some(parent) => inst.parent_session_id = Some(parent),
                    None => inst.reclaim_ownership(),
                }
            }
        },
        None,
    )
    .await?;
    tracing::info!(target: "session.sync", session = %id, field = "parent", %value, "session updated");
    Ok(())
}

/// `PATCH /api/sessions/:id/mcp-access`. Sets the session's own `mcp.access` layer; the
/// route needs a recent passphrase like every other write of that setting.
pub async fn update_session_mcp_access(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateMcpAccessBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let (task_state, task_id, level) = (state.clone(), id.clone(), body.mcp_access);
    let committed =
        tokio::spawn(async move { commit_session_mcp_access(&task_state, &task_id, level).await })
            .await;
    match committed {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "The level write did not finish.",
            )
        }
    }
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Links or unlinks two sessions of one profile on both sides. The caller holds
/// [`lock_sessions_for_write`] for both.
pub(crate) async fn commit_session_link_locked(
    state: &Arc<AppState>,
    a: &str,
    b: &str,
    linked: bool,
) -> Result<(), axum::response::Response> {
    let profile = {
        let instances = state.instances.read().await;
        let Some(first) = instances.iter().find(|i| i.id == a) else {
            return Err(crate::server::api::session_not_found());
        };
        if linked && !instances.iter().any(|i| i.id == b) {
            return Err(crate::server::api::session_not_found());
        }
        first.source_profile.clone()
    };
    let (a_id, b_id) = (a.to_string(), b.to_string());
    commit_profile_update(
        state,
        profile,
        "mcp link update",
        move |instances| {
            for (own, other) in [(&a_id, &b_id), (&b_id, &a_id)] {
                if let Some(inst) = instances.iter_mut().find(|i| &i.id == own) {
                    inst.mcp_links.retain(|l| l != other);
                    if linked {
                        inst.mcp_links.push(other.clone());
                    }
                }
            }
        },
        None,
    )
    .await?;
    tracing::info!(target: "session.sync", session = %a, peer = %b, linked, "session updated");
    Ok(())
}

fn request_gone() -> axum::response::Response {
    api_error(
        StatusCode::NOT_FOUND,
        "not_found",
        "That session has no pending request.",
    )
}

/// A grant that committed before its publication failed still stands, so the request is
/// settled as accepted; left open, a later deny would report a refusal over a live grant.
fn settle_if_applied(
    state: &AppState,
    id: &str,
    request: &aoe_daemon_client::AccessRequestInfo,
    level: Option<aoe_daemon_client::McpAccess>,
    response: axum::response::Response,
) -> axum::response::Response {
    let (name, value) = crate::daemon::ApiErrorCode::OutcomeUnconfirmed.header()[0];
    if response.headers().get(name).is_some_and(|v| v == value) {
        state.access_requests.resolve_if(
            id,
            request,
            crate::server::access_requests::AccessAnswer::Accepted { level, found: None },
        );
    }
    response
}

/// Applies the user's answer to `id`'s pending request. Accepting needs the caller to be
/// elevated, checked before this runs.
pub(crate) async fn answer_access_request(
    state: &Arc<AppState>,
    id: &str,
    body: ResolveAccessRequestBody,
) -> Result<(), axum::response::Response> {
    use crate::server::access_requests::AccessAnswer;
    use aoe_daemon_client::{AccessRequestKind, McpAccess};

    let Some(seen) = state.access_requests.get(id) else {
        return Err(request_gone());
    };
    let peer = match &seen.request {
        AccessRequestKind::Link { peer } => Some(peer.clone()),
        AccessRequestKind::Adopt { child } => Some(child.clone()),
        AccessRequestKind::Escalate { .. } | AccessRequestKind::Find { .. } => None,
    };
    let _parents = match seen.request {
        AccessRequestKind::Adopt { .. } => {
            Some(crate::server::mcp::relink::PARENT_CHANGES.lock().await)
        }
        _ => None,
    };
    let mut locked = vec![id];
    locked.extend(peer.as_deref());
    let _held = lock_sessions_for_write(state, &locked).await;
    let Some(request) = state.access_requests.get(id) else {
        return Err(request_gone());
    };
    if request != seen {
        return Err(request_gone());
    }
    if request.id != body.request_id {
        return Err(api_error(
            StatusCode::CONFLICT,
            "request_changed",
            "The session replaced its request. Review the new one before answering.",
        ));
    }
    let session_live = state
        .instances
        .read()
        .await
        .iter()
        .any(|i| i.id == id && !i.is_trashed() && !i.is_archived());
    if !session_live {
        state
            .access_requests
            .resolve_if(id, &request, AccessAnswer::Unavailable);
        return Err(request_gone());
    }
    let mut granted = None;
    let mut found = None;
    if body.accept {
        match &request.request {
            AccessRequestKind::Escalate { level: asked } => {
                let level = body.level.unwrap_or(*asked);
                if level == McpAccess::Inherit || !asked.covers(level) {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "validation_failed",
                        "The level must be tree, profile or full, and not above what was asked.",
                    ));
                }
                write_session_mcp_access_locked(state, id, level)
                    .await
                    .map_err(|r| settle_if_applied(state, id, &request, Some(level), r))?;
                granted = Some(level);
            }
            AccessRequestKind::Link { peer } => {
                let linkable = {
                    let instances = state.instances.read().await;
                    let find = |sid: &str| instances.iter().find(|i| i.id == sid);
                    match (find(id), find(peer)) {
                        (Some(me), Some(other)) => {
                            !me.is_trashed()
                                && !me.is_archived()
                                && !other.is_trashed()
                                && !other.is_archived()
                                && me.source_profile == other.source_profile
                                && !me.is_sandboxed()
                                && !other.is_sandboxed()
                        }
                        _ => false,
                    }
                };
                if !linkable {
                    state
                        .access_requests
                        .resolve_if(id, &request, AccessAnswer::Unavailable);
                    return Err(api_error(
                        StatusCode::CONFLICT,
                        "link_unavailable",
                        "Both sessions must be live, unsandboxed and in one profile.",
                    ));
                }
                commit_session_link_locked(state, id, peer, true)
                    .await
                    .map_err(|r| settle_if_applied(state, id, &request, None, r))?;
            }
            AccessRequestKind::Find { keywords } => {
                let instances = state.instances.read().await;
                found = Some(crate::server::mcp::requests::find_sessions(
                    &instances, id, keywords,
                ));
            }
            AccessRequestKind::Adopt { child } => {
                let adoptable = {
                    let instances = state.instances.read().await;
                    crate::server::mcp::relink::check_adopt(&instances, id, child)
                };
                match adoptable {
                    Ok(true) => commit_session_parent_locked(state, child, Some(id.to_string()))
                        .await
                        .map_err(|r| settle_if_applied(state, id, &request, None, r))?,
                    Ok(false) => {}
                    Err(_) => {
                        state
                            .access_requests
                            .resolve_if(id, &request, AccessAnswer::Unavailable);
                        return Err(api_error(
                            StatusCode::CONFLICT,
                            "adopt_unavailable",
                            "The session can no longer be adopted: it must be live, in the same profile and without another manager.",
                        ));
                    }
                }
            }
        }
    }
    let answer = if body.accept {
        AccessAnswer::Accepted {
            level: granted,
            found,
        }
    } else {
        AccessAnswer::Denied
    };
    state.access_requests.resolve_if(id, &request, answer);
    Ok(())
}

/// `POST /api/sessions/:id/access-request`. The user accepts or denies what the session asked
/// for; accepting raises its authority, so it needs a recent passphrase.
pub async fn resolve_access_request(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    session: Option<axum::Extension<crate::server::auth::AuthenticatedBrowserSession>>,
    local: Option<axum::Extension<crate::server::principal::Principal>>,
    body: Result<Json<ResolveAccessRequestBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    if body.accept
        && !crate::server::auth::handler_elevated(
            &state,
            session.as_deref(),
            crate::server::principal::authorize(
                local.as_deref(),
                crate::server::principal::Capability::SkipElevation,
            ),
        )
        .await
    {
        return api_error_with_code_header(
            crate::daemon::ApiErrorCode::ElevationRequired,
            "Re-enter the passphrase to continue",
        );
    }
    let (task_state, task_id) = (state.clone(), id.clone());
    match tokio::spawn(async move { answer_access_request(&task_state, &task_id, body).await })
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "The answer did not finish.",
            )
        }
    }
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// `DELETE /api/sessions/:id/mcp-links/:peer`. Ends a link from either side; it only narrows
/// reach, so it needs no passphrase.
pub async fn remove_session_link(
    State(state): State<Arc<AppState>>,
    Path((id, peer)): Path<(String, String)>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let (task_state, task_id, task_peer) = (state.clone(), id.clone(), peer);
    match tokio::spawn(async move {
        let _held = lock_sessions_for_write(&task_state, &[&task_id, &task_peer]).await;
        commit_session_link_locked(&task_state, &task_id, &task_peer, false).await
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "The link removal did not finish.",
            )
        }
    }
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

/// Return the mutation result and its complete committed profile bundle.
/// Callers must leave the mirror and side effects untouched on failure.
pub(crate) async fn persist_session_update<F, R>(
    profile: String,
    label: &'static str,
    file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    mutate: F,
) -> Result<(R, Vec<Instance>, Vec<crate::session::Group>), ()>
where
    F: FnOnce(&mut Vec<Instance>) -> R + Send + 'static,
    R: Send + 'static,
{
    let storage = match Storage::open(&profile, file_watch) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(
                target: "http.api.sessions",
                "Failed to open storage for {label}: {e}"
            );
            return Err(());
        }
    };
    match tokio::task::spawn_blocking(move || {
        storage.update_with_snapshot(|instances, _groups| Ok(mutate(instances)))
    })
    .await
    {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(e)) => {
            tracing::error!(
                target: "http.api.sessions",
                "Failed to persist {label}: {e}"
            );
            Err(())
        }
        Err(e) => {
            tracing::error!(
                target: "http.api.sessions",
                "Persist join failed for {label}: {e}"
            );
            Err(())
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("profile update refused")]
struct ProfileUpdateRefused;

pub(super) async fn commit_profile_update<F, R>(
    state: &Arc<AppState>,
    profile: String,
    label: &'static str,
    mutate: F,
    status_id: Option<String>,
) -> Result<R, axum::response::Response>
where
    F: FnOnce(&mut Vec<Instance>) -> R + Send + 'static,
    R: Send + 'static,
{
    commit_profile_update_with_refusal(
        state,
        profile,
        label,
        move |rows| Ok(mutate(rows)),
        status_id,
    )
    .await
}

/// Like [`commit_profile_update`], but the mutation may refuse with the response
/// to return. A refusal aborts the write, so eligibility checks run against the
/// rows the commit would actually persist.
pub(super) async fn commit_profile_update_with_refusal<F, R>(
    state: &Arc<AppState>,
    profile: String,
    label: &'static str,
    mutate: F,
    status_id: Option<String>,
) -> Result<R, axum::response::Response>
where
    F: FnOnce(&mut Vec<Instance>) -> Result<R, axum::response::Response> + Send + 'static,
    R: Send + 'static,
{
    commit_profile_update_with_store(
        state,
        profile,
        label,
        move |rows, _| mutate(rows),
        status_id,
        None,
        (),
    )
    .await
}

async fn commit_profile_update_with_store<F, R>(
    state: &Arc<AppState>,
    profile: String,
    label: &'static str,
    mutate: F,
    status_id: Option<String>,
    store: Option<crate::server::session_store::NativeSessionStore>,
    exclusion: impl Send + 'static,
) -> Result<R, axum::response::Response>
where
    F: FnOnce(
            &mut Vec<Instance>,
            &mut Vec<crate::session::Group>,
        ) -> Result<R, axum::response::Response>
        + Send
        + 'static,
    R: Send + 'static,
{
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let commit_state = state.clone();
    let commit_profile = profile.clone();
    let persisted = tokio::task::spawn_blocking(move || {
        let _exclusion = exclusion;
        let store = match store {
            Some(store) => store,
            None => match crate::server::session_store::NativeSessionStore::open(
                commit_state,
                &commit_profile,
                status_id,
            ) {
                Ok(store) => store,
                Err(error) => return (Err(error), None),
            },
        };
        let mut mutate = Some(mutate);
        let mut refusal = None;
        let result = (&store as &dyn crate::session::SessionStore).update(|rows, groups| {
            let mutate = mutate.take().expect("profile mutation invoked twice");
            match mutate(rows, groups) {
                Ok(value) => Ok(value),
                Err(response) => {
                    refusal = Some(response);
                    Err(ProfileUpdateRefused.into())
                }
            }
        });
        (result, refusal)
    })
    .await;
    match persisted {
        Ok((Ok(result), _)) => Ok(result),
        Ok((Err(_), Some(response))) => Err(response),
        Ok((Err(error), None)) if error.is::<crate::session::SessionCommitApplied>() => {
            Err(outcome_unconfirmed_response())
        }
        Ok((Err(error), None)) if error.is::<crate::session::NativeStoreUnavailable>() => {
            Err(StatusCode::SERVICE_UNAVAILABLE.into_response())
        }
        Ok((Err(error), None)) => {
            tracing::error!(target: "http.api.sessions", %error, %label, "session commit failed");
            Err(persist_failed_response())
        }
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, %label, "session commit task failed");
            state
                .mark_reload_failure(crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec![profile],
                })
                .await;
            Err(persist_failed_response())
        }
    }
}

pub(super) fn outcome_unconfirmed_response() -> axum::response::Response {
    super::super::api_error_with_code_header(
        crate::daemon::ApiErrorCode::OutcomeUnconfirmed,
        "The change committed, but runtime publication is unconfirmed. Check canonical state before retrying.",
    )
}

pub(super) async fn adopt_profile_update<R>(
    state: &Arc<AppState>,
    profile: String,
    result: Result<(R, Vec<Instance>, Vec<crate::session::Group>), ()>,
    committed_status: impl Fn(&str) -> bool,
    reload: &tokio::sync::OwnedRwLockWriteGuard<()>,
    publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
) -> Result<R, axum::response::Response> {
    let committed = match result {
        Ok((result, rows, groups)) => crate::server::reload::adopt_committed_profiles(
            state,
            [(&profile, rows, groups)],
            |id| committed_status(id).then_some(crate::server::reload::StatusCommit::Lifecycle),
            reload,
            publication,
        )
        .await
        .map(|()| result),
        Err(()) => Err(crate::server::reload::ReloadFailure {
            health: crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::ProfileData,
                profiles: vec![profile],
            },
            source: anyhow::anyhow!("session commit failed"),
        }),
    };
    match committed {
        Ok(result) => Ok(result),
        Err(error) => {
            *state.canonical_health.write().await = error.health;
            state.runtime.request_publish();
            Err(persist_failed_response())
        }
    }
}

/// Report a storage failure without exposing host diagnostics.
pub(super) fn persist_failed_response() -> axum::response::Response {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persist_failed",
        "Failed to persist session update",
    )
}

pub async fn update_session_notifications(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateNotificationsBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    // `Unset` leaves the stored value alone, `Clear` sets it to None (inherit
    // default), `Set(v)` writes an explicit override.
    fn apply(target: &mut Option<bool>, tri: Tristate) {
        match tri {
            Tristate::Unset => {}
            Tristate::Clear => *target = None,
            Tristate::Set(v) => *target = Some(v),
        }
    }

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

    let waiting = body.notify_on_waiting;
    let idle = body.notify_on_idle;
    let error = body.notify_on_error;

    let persist_id = id.clone();
    let committed = commit_profile_update(
        &state,
        profile,
        "notification update",
        move |instances| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                apply(&mut inst.notify_on_waiting, waiting);
                apply(&mut inst.notify_on_idle, idle);
                apply(&mut inst.notify_on_error, error);
            }
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    drop(_guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

pub(crate) async fn set_session_mcp_toggle(
    state: &Arc<AppState>,
    id: String,
    key: String,
    enabled: Option<bool>,
) -> axum::response::Response {
    let unknown = || {
        api_error_with_code_header(
            crate::daemon::ApiErrorCode::SessionNotFound,
            "Session not found",
        )
    };
    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let _guard = lock.lock().await;
    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return unknown();
        };
        inst.source_profile.clone()
    };
    let persist_id = id.clone();
    let committed = commit_profile_update_with_refusal(
        state,
        profile,
        "mcp toggle update",
        move |instances| {
            let inst = instances
                .iter_mut()
                .find(|i| i.id == persist_id)
                .ok_or_else(unknown)?;
            match enabled {
                Some(enabled) => {
                    inst.mcp_toggles.insert(key, enabled);
                }
                None => {
                    inst.mcp_toggles.remove(&key);
                }
            }
            Ok(())
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    drop(_guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(state, &id, None::<()>).await
}

fn diff_base_refusal(error: DiffBaseUpdateError) -> axum::response::Response {
    use crate::daemon::ApiErrorCode;
    match error {
        DiffBaseUpdateError::SessionNotFound => crate::server::api::session_not_found(),
        DiffBaseUpdateError::Trashed => {
            api_error_with_code_header(ApiErrorCode::SessionTrashed, error.to_string())
        }
        DiffBaseUpdateError::UnknownRepo | DiffBaseUpdateError::RepoRequired { .. } => {
            api_error(StatusCode::BAD_REQUEST, "bad_request", error.to_string())
        }
        DiffBaseUpdateError::GenerationMismatch { .. } => {
            api_error_with_code_header(ApiErrorCode::DiffBaseSuperseded, error.to_string())
        }
        DiffBaseUpdateError::GenerationExhausted => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        ),
    }
}

pub async fn update_session_diff_base(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateDiffBaseBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };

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

    let new_override = body
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    let persist_id = id.clone();
    let persist_repo = body.repo;
    let expected_generation = body.expected_generation;
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "diff-base update",
        move |instances| {
            apply_diff_base_update(
                instances,
                &persist_id,
                persist_repo.as_deref(),
                new_override,
                expected_generation,
            )
            .map(drop)
            .map_err(diff_base_refusal)
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    drop(_guard);
    drop(namespace);
    crate::server::runtime::session_mutation_response(&state, &id, None::<()>).await
}

pub async fn select_session_diff_base(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<crate::daemon::SetBaseSelectionQuery>,
) -> axum::response::Response {
    use crate::daemon::{ApiErrorCode, SessionLookupError, SetBaseSelection, RUNTIME_EPOCH_HEADER};
    if !headers.contains_key(RUNTIME_EPOCH_HEADER) {
        return api_error_with_code_header(
            ApiErrorCode::RuntimeEpochMismatch,
            "Runtime epoch required",
        );
    }
    let Ok(snapshot) = state.runtime.snapshot(&state).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let contents = &snapshot.value.contents;
    if contents.health != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let refusal = |error| {
        super::lifecycle::session_selection_refused(error, ApiErrorCode::SetBaseSelectionRefused)
    };
    let profile = if query.profile.is_empty() {
        contents.default_profile.as_str()
    } else if contents
        .profiles
        .iter()
        .any(|profile| profile.name == query.profile)
    {
        query.profile.as_str()
    } else {
        return refusal(SessionLookupError::ProfileNotFound(query.profile));
    };
    let rows = contents
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, row)| row.profile == profile);
    let row = match aoe_daemon_client::lookup_session(&query.identifier, rows) {
        Ok((_, row)) => row,
        Err(error) => return refusal(error),
    };
    let repo = match select_base_repo(
        &row.workspace_repos,
        row.workspace_dir.is_some(),
        query.repo.as_deref(),
        |repo| &repo.name,
    ) {
        Ok(repo) => repo,
        Err(refusal) => return strict_diff_base_refusal(refusal),
    };
    let selection = SetBaseSelection {
        profile: row.profile.clone(),
        session_id: row.id.clone(),
        repo: repo.map(|repo| repo.name.clone()),
        generation: repo.map_or(row.diff_base_generation, |repo| repo.diff_base_generation),
    };
    crate::server::runtime::mutation_response(
        &snapshot.value.cursor,
        (
            [(axum::http::header::CACHE_CONTROL, "private, no-store")],
            Json(selection),
        ),
    )
}

#[cfg(test)]
#[derive(Clone)]
pub struct AfterSetBaseValidation(Arc<dyn Fn() + Send + Sync>);

pub async fn set_session_diff_base(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    #[cfg(test)] after_validation: Option<axum::Extension<AfterSetBaseValidation>>,
    body: Result<Json<crate::daemon::SetBaseBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    use crate::daemon::{ApiErrorCode, SetBaseOutcome, RUNTIME_EPOCH_HEADER};
    use crate::session::SessionStore;

    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if !headers.contains_key(RUNTIME_EPOCH_HEADER) {
        return api_error_with_code_header(
            ApiErrorCode::RuntimeEpochMismatch,
            "Runtime epoch required",
        );
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let profile = body.profile;
    let value = body.base_branch;
    if value
        .as_deref()
        .is_some_and(|value| value.trim().is_empty() || value.trim() != value)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Provide a trimmed ref or null to clear",
        );
    }
    let identifier = body.identifier;
    let repo = body.repo;
    let expected = body.expected_generation;
    let cityhall = state.cityhall_mode;
    let select = move |rows: &[Instance], id: &str, repo: Option<&str>, selected: Option<&str>| {
        let changed = || strict_diff_base_refusal(SetBaseRefusal::TargetChanged);
        if cityhall && rows.iter().any(|row| row.id == id && !row.is_structured()) {
            return Err(crate::server::api::cityhall_response());
        }
        let visible = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !cityhall || row.is_structured());
        let row = aoe_daemon_client::lookup_session(&identifier, visible)
            .ok()
            .map(|(_, row)| row)
            .filter(|row| row.id == id)
            .ok_or_else(changed)?;
        if row.is_trashed() {
            return Err(diff_base_refusal(DiffBaseUpdateError::Trashed));
        }
        let target = resolve_base_target(row, repo).map_err(|refusal| {
            if repo.is_none() || (repo == selected && selected.is_some()) {
                changed()
            } else {
                strict_diff_base_refusal(refusal)
            }
        })?;
        if target.repo_name.as_deref() != selected {
            return Err(strict_diff_base_refusal(SetBaseRefusal::TargetChanged));
        }
        Ok(target)
    };

    let selected_repo = body.selected_repo;
    let lock = state.instance_lock(&id).await;
    let prepared = if let Some(reference) = value.clone() {
        let namespace = state.profile_namespace.clone().read_owned().await;
        if let Err(response) = check_set_base_profile(&state, &id, &profile).await {
            return response;
        }
        let read_state = state.clone();
        let (profile, id, repo) = (profile.clone(), id.clone(), repo.clone());
        let selected = selected_repo.clone();
        let select = select.clone();
        let checked = tokio::task::spawn_blocking(move || {
            let store =
                crate::server::session_store::NativeSessionStore::open(read_state, &profile, None)
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
            let lifecycle = try_set_base_lifecycle_lock(store.storage(), &id)?;
            let target = select(
                &store
                    .load()
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?,
                &id,
                repo.as_deref(),
                selected.as_deref(),
            )?;
            drop(lifecycle);
            drop(namespace);
            Ok::<_, axum::response::Response>((target, store))
        })
        .await;
        match checked {
            Ok(Ok((target, store))) => {
                let main_repo_path = target.main_repo_path.clone();
                let managed = target.managed;
                let probe_ref = reference.clone();
                let proof = run_set_base_probe(target.validate_path.clone(), 5, move |path| {
                    crate::git::diff::validate_ref(
                        path,
                        &probe_ref,
                        main_repo_path.as_deref().map(std::path::Path::new),
                        managed,
                    )
                })
                .await;
                match proof {
                    Ok(Ok(proof)) => Some((target, proof, reference, store)),
                    Ok(Err(_)) => return set_base_branch_not_found(),
                    Err(response) => return response,
                }
            }
            Ok(Err(response)) => return response,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    } else {
        None
    };
    #[cfg(test)]
    if let Some(axum::Extension(hook)) = after_validation.filter(|_| prepared.is_some()) {
        (hook.0)();
    }

    let (namespace, guard) = if prepared.is_some() {
        let Ok(namespace) = state.profile_namespace.clone().try_read_owned() else {
            return set_base_lifecycle_busy();
        };
        let Ok(guard) = lock.try_lock_owned() else {
            return set_base_lifecycle_busy();
        };
        (namespace, guard)
    } else {
        (
            state.profile_namespace.clone().read_owned().await,
            lock.lock_owned().await,
        )
    };
    if let Err(response) = check_set_base_profile(&state, &id, &profile).await {
        return response;
    }
    let (validated, store, checkout_guards) =
        if let Some((target, proof, reference, store)) = prepared {
            let id = id.clone();
            match tokio::task::spawn_blocking(move || {
                let guards = lock_set_base_checkout(store.storage(), &id)?;
                Ok((target, store, guards))
            })
            .await
            {
                Ok(Ok((target, store, guards))) => {
                    let result = run_set_base_probe(target.validate_path.clone(), 1, move |path| {
                        proof.recheck_ref(path, &reference)
                    })
                    .await;
                    match result {
                        Ok(Some(true)) => (Some(target), Some(store), Some(guards)),
                        Ok(Some(false)) => return set_base_branch_not_found(),
                        Ok(None) => return strict_diff_base_refusal(SetBaseRefusal::TargetChanged),
                        Err(response) => return response,
                    }
                }
                Ok(Err(response)) => return response,
                Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        } else {
            (None, None, None)
        };
    let committed = commit_profile_update_with_store(
        &state,
        profile,
        "strict diff-base update",
        move |rows, _| {
            let target = select(rows, &id, repo.as_deref(), selected_repo.as_deref())?;
            check_validated_target(validated.as_ref(), &target)?;
            let generation = apply_diff_base_update(
                rows,
                &id,
                target.repo_name.as_deref(),
                value.clone(),
                expected,
            )
            .map_err(|error| match error {
                DiffBaseUpdateError::GenerationMismatch { expected, actual } => {
                    strict_diff_base_refusal(SetBaseRefusal::GenerationMismatch {
                        expected,
                        actual,
                    })
                }
                error => diff_base_refusal(error),
            })?;
            let title = rows
                .iter()
                .find(|row| row.id == id)
                .expect("updated row exists")
                .title
                .clone();
            Ok(SetBaseOutcome {
                session_id: id,
                title,
                repo: target.repo_name,
                base_branch: value,
                generation,
            })
        },
        None,
        store,
        (checkout_guards, guard, namespace),
    )
    .await;
    let outcome = match committed {
        Ok(outcome) => outcome,
        Err(response) => return response,
    };
    match state.runtime.publish(&state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(_) => outcome_unconfirmed_response(),
    }
}

async fn check_set_base_profile(
    state: &AppState,
    id: &str,
    profile: &str,
) -> Result<(), axum::response::Response> {
    let rows = state.instances.read().await;
    let row = rows.iter().find(|row| row.id == id);
    if state.cityhall_mode && !row.is_some_and(Instance::is_structured) {
        return Err(crate::server::api::cityhall_response());
    }
    match row {
        Some(row) if row.source_profile == profile => Ok(()),
        Some(_) => Err(strict_diff_base_refusal(SetBaseRefusal::TargetChanged)),
        None => Err(crate::server::api::session_not_found()),
    }
}

fn lock_set_base_checkout(
    storage: &Storage,
    id: &str,
) -> Result<(crate::session::StorageFlock, crate::session::StorageFlock), axum::response::Response>
{
    use crate::session::try_acquire_session_identity_lock;

    // A shared checkout can move under another session's lifecycle lock.
    let identity = try_acquire_session_identity_lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?
        .ok_or_else(set_base_lifecycle_busy)?;
    let lifecycle = try_set_base_lifecycle_lock(storage, id)?;
    Ok((lifecycle, identity))
}

fn set_base_branch_not_found() -> axum::response::Response {
    api_error_with_code_header(
        crate::daemon::ApiErrorCode::BranchNotFound,
        "Branch does not resolve in the selected checkout",
    )
}

struct SetBaseProbe(String);

static SET_BASE_PROBES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

impl SetBaseProbe {
    fn admit(path: String) -> Result<Self, axum::response::Response> {
        const MAX_PROBES: usize = 8;
        let mut active = SET_BASE_PROBES.lock().unwrap();
        if active.contains(&path) {
            return Err(set_base_lifecycle_busy());
        }
        if active.len() == MAX_PROBES {
            return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        active.push(path.clone());
        Ok(Self(path))
    }
}

impl Drop for SetBaseProbe {
    fn drop(&mut self) {
        let mut active = SET_BASE_PROBES.lock().unwrap();
        let index = active.iter().position(|path| path == &self.0).unwrap();
        active.swap_remove(index);
    }
}

async fn run_set_base_probe<R: Send + 'static>(
    path: String,
    seconds: u64,
    probe: impl FnOnce(&std::path::Path) -> R + Send + 'static,
) -> Result<R, axum::response::Response> {
    // Charge a timed-out probe to its checkout until the worker actually exits.
    let admission = SetBaseProbe::admit(path)?;
    let mut worker = tokio::task::spawn_blocking(move || probe(std::path::Path::new(&admission.0)));
    match tokio::time::timeout(std::time::Duration::from_secs(seconds), &mut worker).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(_) => {
            worker.abort();
            Err(StatusCode::SERVICE_UNAVAILABLE.into_response())
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn set_base_stalled_probe_does_not_block_another_checkout() {
    let (entered, running) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let probe = tokio::spawn(run_set_base_probe(
        "/stalled-checkout".into(),
        1,
        move |_| {
            entered.send(()).unwrap();
            let _ = wait.recv();
        },
    ));
    running.await.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    assert_eq!(
        probe.await.unwrap().unwrap_err().status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    let busy = run_set_base_probe("/stalled-checkout".into(), 1, |_| ())
        .await
        .unwrap_err();
    assert_eq!(
        busy.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::LifecycleLocked.as_str(),
    );
    let (ran, observed) = tokio::sync::oneshot::channel();
    run_set_base_probe("/healthy-checkout".into(), 1, move |_| {
        ran.send(()).unwrap()
    })
    .await
    .unwrap();
    observed.await.unwrap();
    resume.send(()).unwrap();
}

fn try_set_base_lifecycle_lock(
    storage: &Storage,
    id: &str,
) -> Result<crate::session::StorageFlock, axum::response::Response> {
    storage
        .try_acquire_instance_lifecycle_lock(id)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?
        .ok_or_else(set_base_lifecycle_busy)
}

fn set_base_lifecycle_busy() -> axum::response::Response {
    api_error_with_code_header(
        crate::daemon::ApiErrorCode::LifecycleLocked,
        "Session is busy with another operation",
    )
}

fn strict_diff_base_refusal(refusal: SetBaseRefusal) -> axum::response::Response {
    let code = refusal.code();
    (code.status(), code.header(), Json(refusal)).into_response()
}

fn check_validated_target(
    validated: Option<&BaseTarget>,
    current: &BaseTarget,
) -> Result<(), axum::response::Response> {
    if validated.is_some_and(|target| target != current) {
        return Err(strict_diff_base_refusal(SetBaseRefusal::TargetChanged));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct BaseTarget {
    repo_name: Option<String>,
    validate_path: String,
    branch: Option<String>,
    main_repo_path: Option<String>,
    managed: bool,
}

fn select_base_repo<'a, Repo>(
    repos: &'a [Repo],
    has_workspace: bool,
    repo: Option<&str>,
    name_of: impl Fn(&Repo) -> &str,
) -> Result<Option<&'a Repo>, SetBaseRefusal> {
    let names = || {
        // Bound worst-case JSON escaping within the client error body limit.
        let mut remaining = 1000;
        repos
            .iter()
            .take(16)
            .map_while(|repo| {
                let name = name_of(repo);
                let end = name.floor_char_boundary(remaining);
                if end == 0 {
                    return None;
                }
                remaining -= end;
                Some(if end == name.len() {
                    name.to_owned()
                } else {
                    format!("{}…", &name[..end])
                })
            })
            .collect()
    };
    Ok(match repo {
        Some(_) if repos.is_empty() => return Err(SetBaseRefusal::RepoNotApplicable),
        Some(name) => Some(
            repos
                .iter()
                .find(|repo| name_of(repo) == name)
                .ok_or_else(|| SetBaseRefusal::UnknownRepo { available: names() })?,
        ),
        None => match repos {
            [only] => Some(only),
            [] if !has_workspace => None,
            _ => return Err(SetBaseRefusal::RepoRequired { available: names() }),
        },
    })
}

fn resolve_base_target(inst: &Instance, repo: Option<&str>) -> Result<BaseTarget, SetBaseRefusal> {
    let member = select_base_repo(
        inst.all_repos(),
        inst.workspace_info.is_some(),
        repo,
        |repo| &repo.name,
    )?;
    Ok(match member {
        Some(repo) => BaseTarget {
            repo_name: Some(repo.name.clone()),
            validate_path: repo.worktree_path.clone(),
            branch: Some(repo.branch.clone()),
            main_repo_path: Some(repo.main_repo_path.clone()),
            managed: repo.managed_by_aoe,
        },
        None => BaseTarget {
            repo_name: None,
            validate_path: inst.project_path.clone(),
            branch: inst
                .worktree_info
                .as_ref()
                .map(|worktree| worktree.branch.clone()),
            main_repo_path: inst
                .worktree_info
                .as_ref()
                .map(|worktree| worktree.main_repo_path.clone()),
            managed: inst
                .worktree_info
                .as_ref()
                .is_some_and(|worktree| worktree.managed_by_aoe),
        },
    })
}
#[cfg(test)]
mod set_base_target_tests {
    use super::resolve_base_target;
    use crate::daemon::SetBaseRefusal;
    use crate::session::{Instance, WorkspaceInfo, WorkspaceRepo};

    fn workspace_instance() -> Instance {
        let mut inst = Instance::new("ws", "/ws");
        inst.workspace_info = Some(WorkspaceInfo {
            branch: "feature/x".to_string(),
            workspace_dir: "/ws".to_string(),
            repos: ["api", "web"]
                .iter()
                .map(|n| WorkspaceRepo {
                    name: n.to_string(),
                    source_path: format!("/src/{n}"),
                    branch: "feature/x".to_string(),
                    worktree_path: format!("/ws/{n}"),
                    main_repo_path: format!("/src/{n}"),
                    managed_by_aoe: true,
                    branch_preexisting: false,
                    base_branch: None,
                    base_branch_override: None,
                    diff_base_generation: 0,
                })
                .collect(),
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        inst
    }

    #[test]
    fn workspace_requires_a_known_repo_and_targets_its_own_worktree() {
        let inst = workspace_instance();
        let target = resolve_base_target(&inst, Some("web")).expect("named repo resolves");
        assert_eq!(target.repo_name.as_deref(), Some("web"));
        assert_eq!(target.validate_path, "/ws/web");

        let available = vec!["api".into(), "web".into()];
        assert_eq!(
            resolve_base_target(&inst, Some("nope")).unwrap_err(),
            SetBaseRefusal::UnknownRepo {
                available: available.clone()
            },
        );
        assert_eq!(
            resolve_base_target(&inst, None).unwrap_err(),
            SetBaseRefusal::RepoRequired { available },
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn strict_set_base_validates_target_and_clears_without_git() -> anyhow::Result<()> {
        use crate::daemon::{ApiErrorCode, RUNTIME_EPOCH_HEADER};
        use tower::ServiceExt;

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let dir = tempfile::tempdir()?;
        let git = git2::Repository::init(dir.path())?;
        let tree = git.find_tree(git.index()?.write_tree()?)?;
        let sig = git2::Signature::now("Test", "test@example.com")?;
        git.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])?;
        let checkouts = tempfile::tempdir()?;
        let checkout = checkouts.path().join("api");
        git.worktree("api", &checkout, None)?;
        let unrelated = checkouts.path().join("web");
        let other_git = git2::Repository::init(&unrelated)?;
        let other_tree = other_git.find_tree(other_git.index()?.write_tree()?)?;
        other_git.commit(Some("HEAD"), &sig, &sig, "unrelated", &other_tree, &[])?;
        let mut row = workspace_instance();
        row.source_profile = "default".into();
        for (repo, path) in row
            .workspace_info
            .as_mut()
            .unwrap()
            .repos
            .iter_mut()
            .zip([&checkout, &unrelated])
        {
            repo.worktree_path = path.to_str().unwrap().into();
            repo.main_repo_path = dir.path().to_str().unwrap().into();
            repo.managed_by_aoe = path == &checkout;
        }
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            vec![row.clone()],
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        let storage = super::Storage::new("default", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let epoch = state
            .runtime
            .publish(&state)
            .await?
            .value
            .cursor
            .epoch
            .clone();
        let instance_lock = state.instance_lock(&id).await;
        let app = crate::server::test_support::build_router_for_test(state.clone());
        let selection = |query: &str, epoch: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .uri(format!(
                    "/api/runtime/set-base-selection?identifier={id}&{query}"
                ))
                .header("host", "localhost")
                .extension(axum::extract::ConnectInfo(
                    crate::server::peer::ConnectionPeer::UnixOwner {
                        uid: nix::unistd::geteuid().as_raw(),
                    },
                ));
            if let Some(epoch) = epoch {
                request = request.header(RUNTIME_EPOCH_HEADER, epoch);
            }
            app.clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
        };
        let request_with_hook = |epoch: Option<&str>, body: serde_json::Value, hook| {
            let mut builder = axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{id}/diff-base"))
                .header("host", "localhost")
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(
                    crate::server::peer::ConnectionPeer::UnixOwner {
                        uid: nix::unistd::geteuid().as_raw(),
                    },
                ));
            if let Some(epoch) = epoch {
                builder = builder.header(RUNTIME_EPOCH_HEADER, epoch);
            }
            if let Some(hook) = hook {
                builder = builder.extension(hook);
            }
            app.clone().oneshot(
                builder
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        let request = |epoch, body| request_with_hook(epoch, body, None);
        let body = |repo: &str, reference: Option<&str>, generation| {
            serde_json::json!({
                "profile": "default", "identifier": id, "selected_repo": repo, "repo": repo,
                "base_branch": reference, "expected_generation": generation,
            })
        };
        let saved = std::fs::read(storage.sessions_path())?;
        for field in ["base_branch", "selected_repo", "identifier"] {
            let mut malformed = body("api", None, 0);
            malformed.as_object_mut().unwrap().remove(field);
            assert_eq!(request(Some(&epoch), malformed).await?.status(), 422);
        }
        let mut unchecked = body("api", None, 0);
        let unchecked_fields = unchecked.as_object_mut().unwrap();
        let generation = unchecked_fields.remove("expected_generation").unwrap();
        unchecked_fields.insert("expected_generaton".into(), generation);
        assert_eq!(request(Some(&epoch), unchecked).await?.status(), 422);
        let missing_epoch = selection("profile=default&repo=api", None).await?;
        assert_eq!(
            missing_epoch.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::RuntimeEpochMismatch.as_str()
        );
        let wrong_profile = selection("profile=missing&repo=api", Some(&epoch)).await?;
        assert_eq!(
            wrong_profile.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::SetBaseSelectionRefused.as_str()
        );
        let wrong_repo = selection("profile=default&repo=missing", Some(&epoch)).await?;
        assert_eq!(
            route_refusal(wrong_repo).await?,
            SetBaseRefusal::UnknownRepo {
                available: vec!["api".into(), "web".into()]
            }
        );
        for invalid in [None, Some("replaced")] {
            let refused = request(invalid, body("api", None, 0)).await?;
            assert_eq!(
                refused.headers()[crate::daemon::ERROR_CODE_HEADER],
                ApiErrorCode::RuntimeEpochMismatch.as_str()
            );
        }
        let mut ambiguous = body("api", None, 0);
        ambiguous.as_object_mut().unwrap().remove("repo");
        let mut renamed = body("api", None, 0);
        renamed["identifier"] = "previous title".into();
        for changed in [ambiguous, renamed] {
            let response = request(Some(&epoch), changed).await?;
            assert_eq!(response.status(), 409);
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                ApiErrorCode::DiffBaseSuperseded.as_str()
            );
            assert_eq!(
                route_refusal(response).await?,
                SetBaseRefusal::TargetChanged
            );
        }
        let wrong = request(Some(&epoch), body("web", Some("HEAD"), 0)).await?;
        assert_eq!(
            wrong.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::BranchNotFound.as_str()
        );
        let misplaced = checkouts.path().join("misplaced");
        std::fs::rename(
            unrelated.join(".git"),
            checkouts.path().join("unrelated.git"),
        )?;
        git.worktree("sibling", &misplaced, None)?;
        std::fs::copy(misplaced.join(".git"), unrelated.join(".git"))?;
        let wrong = request(Some(&epoch), body("web", Some("HEAD"), 0)).await?;
        assert_eq!(
            wrong.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::BranchNotFound.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, saved);
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id)?;
        let busy = request(Some(&epoch), body("api", Some("HEAD"), 0)).await?;
        assert_eq!(
            busy.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::LifecycleLocked.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, saved);
        drop(lifecycle);
        let outer = instance_lock.lock().await;
        let busy = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            request(Some(&epoch), body("api", Some("HEAD"), 0)),
        )
        .await??;
        assert_eq!(
            busy.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::LifecycleLocked.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, saved);
        drop(outer);
        let identity = crate::session::acquire_session_identity_lock()?;
        let busy = request(Some(&epoch), body("api", Some("HEAD"), 0)).await?;
        assert_eq!(
            busy.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::LifecycleLocked.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, saved);
        drop(identity);
        assert_eq!(
            request(Some(&epoch), body("api", Some("HEAD"), 0))
                .await?
                .status(),
            200
        );
        let stale = request(Some(&epoch), body("api", None, 0)).await?;
        assert_eq!(
            stale.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::DiffBaseSuperseded.as_str()
        );
        assert_eq!(
            route_refusal(stale).await?,
            SetBaseRefusal::GenerationMismatch {
                expected: 0,
                actual: 1
            }
        );
        let before = std::fs::read(storage.sessions_path())?;
        git.branch("vanishing-base", &git.head()?.peel_to_commit()?, false)?;
        let main = dir.path().to_owned();
        let rename = super::AfterSetBaseValidation(std::sync::Arc::new(move || {
            let _identity = crate::session::acquire_session_identity_lock().unwrap();
            git2::Repository::open(&main)
                .unwrap()
                .find_branch("vanishing-base", git2::BranchType::Local)
                .unwrap()
                .rename("renamed-base", false)
                .unwrap();
        }));
        let missing = request_with_hook(
            Some(&epoch),
            body("api", Some("vanishing-base"), 1),
            Some(rename),
        )
        .await?;
        assert_eq!(
            missing.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::BranchNotFound.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, before);

        let from = checkout.clone();
        let to = checkouts.path().join("moved");
        let move_checkout = super::AfterSetBaseValidation(std::sync::Arc::new(move || {
            let _identity = crate::session::acquire_session_identity_lock().unwrap();
            std::fs::rename(&from, &to).unwrap();
        }));
        let changed = request_with_hook(
            Some(&epoch),
            body("api", Some("HEAD"), 1),
            Some(move_checkout),
        )
        .await?;
        assert_eq!(changed.status(), 409);
        assert_eq!(route_refusal(changed).await?, SetBaseRefusal::TargetChanged);
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        drop(tree);
        drop(git);
        checkouts.close()?;
        dir.close()?;
        assert_eq!(
            request(Some(&epoch), body("api", None, 1)).await?.status(),
            200
        );
        let rows = storage.load()?;
        assert_eq!(rows[0].all_repos()[0].base_branch_override, None);
        assert_eq!(rows[0].all_repos()[0].diff_base_generation, 2);
        assert_eq!(rows[0].all_repos()[1].diff_base_generation, 0);
        let selected = selection("profile=default&repo=api", Some(&epoch)).await?;
        assert_eq!(selected.status(), 200);
        assert_eq!(selected.headers()[RUNTIME_EPOCH_HEADER], epoch.as_str());
        let selected = axum::body::to_bytes(selected.into_body(), 8192).await?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&selected)?,
            serde_json::json!({"profile":"default","session_id":id,"repo":"api","generation":2})
        );

        let bound_state = state.clone();
        let bound = tokio::task::spawn_blocking(move || {
            crate::server::session_store::NativeSessionStore::open(bound_state, "default", None)
        })
        .await??;
        let saved = std::fs::read(storage.sessions_path())?;
        let profile = storage.sessions_path().parent().unwrap();
        let retired = profile
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("retired-profile");
        std::fs::rename(profile, &retired)?;
        std::fs::create_dir(profile)?;
        std::fs::write(storage.sessions_path(), &saved)?;
        let replacement = super::Storage::open("default", state.file_watch.clone())?;
        assert_eq!(replacement.load()?[0].id, id);
        let refused = super::commit_profile_update_with_store(
            &state,
            "default".into(),
            "set-base bound profile test",
            |rows, _| {
                rows[0].title = "must not commit".into();
                Ok(())
            },
            None,
            Some(bound),
            (),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.status(), 503);
        assert_eq!(std::fs::read(replacement.sessions_path())?, saved);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn set_base_matches_cityhall_patch_refusals() -> anyhow::Result<()> {
        use crate::daemon::{ApiErrorCode, RUNTIME_EPOCH_HEADER};
        use tower::ServiceExt;

        let _home = crate::session::test_support::isolate_app_dir();
        let mut hidden = Instance::new("hidden", "/checkout");
        hidden.source_profile = "default".into();
        let hidden_id = hidden.id.clone();
        let state =
            crate::server::test_support::build_test_app_state_cityhall(vec![hidden.clone()]);
        let storage = super::Storage::new("default", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(hidden);
            Ok(())
        })?;
        let before = std::fs::read(storage.sessions_path())?;
        let snapshot = state.runtime.publish(&state).await?;
        let app = crate::server::test_support::build_router_for_test(state);

        for id in [&hidden_id[..], "missing"] {
            for (method, body) in [
                ("PATCH", serde_json::json!({"base_branch": null})),
                (
                    "POST",
                    serde_json::json!({
                        "profile": "default", "identifier": id, "selected_repo": null, "base_branch": null,
                    }),
                ),
                (
                    "POST",
                    serde_json::json!({
                        "profile": "default", "identifier": id, "selected_repo": null, "base_branch": "HEAD",
                    }),
                ),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .method(method)
                            .uri(format!("/api/sessions/{id}/diff-base"))
                            .header("host", "127.0.0.1")
                            .header("content-type", "application/json")
                            .header(RUNTIME_EPOCH_HEADER, &snapshot.value.cursor.epoch)
                            .extension(axum::extract::ConnectInfo(
                                crate::server::peer::ConnectionPeer::UnixOwner {
                                    uid: nix::unistd::geteuid().as_raw(),
                                },
                            ))
                            .body(axum::body::Body::from(body.to_string()))?,
                    )
                    .await?;
                assert_eq!(response.status(), 403);
                assert_eq!(
                    response.headers()[crate::daemon::ERROR_CODE_HEADER],
                    ApiErrorCode::CityhallMode.as_str()
                );
            }
        }
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        Ok(())
    }

    async fn route_refusal(response: axum::response::Response) -> anyhow::Result<SetBaseRefusal> {
        let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    #[tokio::test]
    async fn set_base_rejects_same_path_branch_rename_after_validation() -> anyhow::Result<()> {
        let mut inst = Instance::new("solo", "/tmp/solo");
        inst.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "old".into(),
            main_repo_path: "/tmp/repo".into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        let validated = resolve_base_target(&inst, None).unwrap();
        inst.worktree_info.as_mut().unwrap().branch = "new".into();
        let current = resolve_base_target(&inst, None).unwrap();
        let refused = super::check_validated_target(Some(&validated), &current).unwrap_err();
        assert_eq!(refused.status(), 409);
        assert_eq!(route_refusal(refused).await?, SetBaseRefusal::TargetChanged);
        Ok(())
    }

    #[test]
    fn single_repo_workspace_needs_no_repo_name() {
        let mut inst = workspace_instance();
        inst.workspace_info.as_mut().unwrap().repos.truncate(1);
        let target = resolve_base_target(&inst, None).expect("the only repo resolves");
        assert_eq!(target.repo_name.as_deref(), Some("api"));
        assert_eq!(target.validate_path, "/ws/api");
    }

    #[test]
    fn single_repo_session_targets_its_own_checkout() {
        let inst = Instance::new("solo", "/tmp/solo");
        let target = resolve_base_target(&inst, None).expect("single repo resolves");
        assert_eq!(target.repo_name, None);
        assert_eq!(target.validate_path, "/tmp/solo");

        assert_eq!(
            resolve_base_target(&inst, Some("api")).unwrap_err(),
            SetBaseRefusal::RepoNotApplicable,
        );
    }
}
