//! Group/notification/diff-base updates and the shared persist helper.

use super::*;
use crate::server::api::api_error_with_code_header;
use crate::session::diff_base::{apply_diff_base_update, DiffBaseUpdateError};

pub(super) fn apply_session_group(inst: &mut Instance, group: String) {
    inst.group_path = group;
}

/// `PATCH /api/sessions/:id/group`. Moves an existing session to another
/// group, creates a new group by assigning its path, or clears the group
/// (empty string). Web parity with the TUI rename dialog and `aoe session
/// rename --group`, which already support post-create group edits.
pub async fn update_session_group(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<UpdateGroupBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    let group = body.group;
    // Match `create_session`'s group handling exactly: display-label check on a
    // non-empty path, no trimming or slash normalization. The empty string is
    // the ungroup sentinel and skips validation.
    if !group.is_empty() {
        if let Err(msg) = validate_display_label(&group, "group") {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "message": msg })),
            )
                .into_response();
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

    let persist_id = id.clone();
    let value = group.clone();
    let committed = commit_profile_update(
        &state,
        profile,
        "group update",
        move |instances| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == persist_id) {
                apply_session_group(inst, group);
            }
        },
        None,
    )
    .await;
    if let Err(response) = committed {
        return response;
    }
    tracing::info!(target: "session.sync", session = %id, field = "group", %value, "session updated");
    drop(_guard);
    drop(namespace);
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
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let commit_state = state.clone();
    let commit_profile = profile.clone();
    let persisted = tokio::task::spawn_blocking(move || {
        let store = match crate::server::session_store::NativeSessionStore::open(
            commit_state,
            &commit_profile,
            status_id,
        ) {
            Ok(store) => store,
            Err(error) => return (Err(error), None),
        };
        let mut mutate = Some(mutate);
        let mut refusal = None;
        let result = (&store as &dyn crate::session::SessionStore).update(|rows, _| {
            let mutate = mutate.take().expect("profile mutation invoked twice");
            match mutate(rows) {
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

pub async fn set_session_diff_base(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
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
    let value = body.update.base_branch;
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
    let repo = body.update.repo;
    let expected = body.update.expected_generation;
    let cityhall = state.cityhall_mode;
    let select = move |rows: &[Instance], id: &str, repo: Option<&str>, selected: Option<&str>| {
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or_else(crate::server::api::session_not_found)?;
        if cityhall && !row.is_structured() {
            return Err(crate::server::api::cityhall_response());
        }
        if row.is_trashed() {
            return Err(diff_base_refusal(DiffBaseUpdateError::Trashed));
        }
        let target = resolve_base_target(row, repo).map_err(|error| {
            api_error(StatusCode::BAD_REQUEST, "bad_request", error.to_string())
        })?;
        if target.repo_name.as_deref() != selected {
            return Err(api_error_with_code_header(
                ApiErrorCode::DiffBaseSuperseded,
                "Diff base target changed",
            ));
        }
        Ok(target)
    };

    let selected_repo = body.selected_repo;
    let validated = if let Some(reference) = value.clone() {
        let namespace = state.profile_namespace.clone().read_owned().await;
        if !state
            .instances
            .read()
            .await
            .iter()
            .any(|row| row.id == id && row.source_profile == profile)
        {
            return crate::server::api::session_not_found();
        }
        let read_state = state.clone();
        let (profile, id, repo) = (profile.clone(), id.clone(), repo.clone());
        let selected = selected_repo.clone();
        let checked = tokio::task::spawn_blocking(move || {
            let store =
                crate::server::session_store::NativeSessionStore::open(read_state, &profile, None)
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
            let target = select(
                &store
                    .load()
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?,
                &id,
                repo.as_deref(),
                selected.as_deref(),
            )?;
            drop(namespace);
            crate::git::diff::validate_ref(std::path::Path::new(&target.validate_path), &reference)
                .map_err(|_| {
                    api_error_with_code_header(
                        ApiErrorCode::BranchNotFound,
                        "Branch does not resolve in the selected checkout",
                    )
                })?;
            Ok(target)
        })
        .await;
        match checked {
            Ok(Ok(target)) => Some(target),
            Ok(Err(response)) => return response,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    } else {
        None
    };

    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if !state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && row.source_profile == profile)
    {
        return crate::server::api::session_not_found();
    }
    let committed = commit_profile_update_with_refusal(
        &state,
        profile,
        "strict diff-base update",
        move |rows| {
            let target = select(rows, &id, repo.as_deref(), selected_repo.as_deref())?;
            if validated
                .as_ref()
                .is_some_and(|validated| *validated != target)
            {
                return Err(api_error_with_code_header(
                    ApiErrorCode::DiffBaseSuperseded,
                    "Diff base target changed",
                ));
            }
            let generation = apply_diff_base_update(
                rows,
                &id,
                target.repo_name.as_deref(),
                value.clone(),
                expected,
            )
            .map_err(diff_base_refusal)?;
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
    )
    .await;
    drop(guard);
    drop(namespace);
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

use anyhow::bail;

#[derive(Debug, PartialEq, Eq)]
struct BaseTarget {
    repo_name: Option<String>,
    validate_path: String,
}

fn resolve_base_target(inst: &Instance, repo: Option<&str>) -> anyhow::Result<BaseTarget> {
    let names = || {
        inst.all_repos()
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match repo {
        Some(name) => match inst.all_repos().iter().find(|r| r.name == name) {
            Some(r) => Ok(BaseTarget {
                repo_name: Some(r.name.clone()),
                validate_path: r.worktree_path.clone(),
            }),
            None if inst.all_repos().is_empty() => bail!(
                "This session has no workspace repos, so --repo does not apply. Drop it to set \
                 the session's own diff base."
            ),
            None => bail!("Unknown repo '{}'. This session has: {}", name, names()),
        },
        None => match inst.all_repos() {
            // A single-repo workspace has one unambiguous entry.
            [only] => Ok(BaseTarget {
                repo_name: Some(only.name.clone()),
                validate_path: only.worktree_path.clone(),
            }),
            _ if inst.workspace_info.is_some() => bail!(
                "This session is a multi-repo workspace, and each repo has its own diff base.\nPass \
                 --repo <name> to pick one. Available: {}",
                names()
            ),
            _ => Ok(BaseTarget {
                repo_name: None,
                validate_path: inst.project_path.clone(),
            }),
        },
    }
}
#[cfg(test)]
mod set_base_target_tests {
    use super::resolve_base_target;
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

        let err = resolve_base_target(&inst, Some("nope"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("api, web"),
            "should list the repos, got: {err}"
        );

        let err = resolve_base_target(&inst, None).unwrap_err().to_string();
        assert!(
            err.contains("--repo") && err.contains("api, web"),
            "should demand a repo and list them, got: {err}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn strict_set_base_validates_target_and_clears_without_git() -> anyhow::Result<()> {
        use crate::daemon::{ApiErrorCode, SetBaseBody, RUNTIME_EPOCH_HEADER};

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let dir = tempfile::tempdir()?;
        let git = git2::Repository::init(dir.path())?;
        let tree = git.find_tree(git.index()?.write_tree()?)?;
        let sig = git2::Signature::now("Test", "test@example.com")?;
        git.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])?;
        let mut row = workspace_instance();
        row.source_profile = "default".into();
        row.workspace_info.as_mut().unwrap().repos[0].worktree_path =
            dir.path().to_str().unwrap().into();
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = super::Storage::new("default", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let request = |repo: &str, reference: Option<&str>, generation| {
            let state = state.clone();
            let id = id.clone();
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
            let body = SetBaseBody {
                profile: "default".into(),
                selected_repo: Some(repo.into()),
                update: super::UpdateDiffBaseBody {
                    base_branch: reference.map(str::to_owned),
                    repo: Some(repo.into()),
                    expected_generation: Some(generation),
                },
            };
            async move {
                super::set_session_diff_base(
                    super::State(state),
                    super::Path(id),
                    headers,
                    Ok(super::Json(body)),
                )
                .await
            }
        };
        let wrong = request("web", Some("HEAD"), 0).await;
        assert_eq!(
            wrong.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::BranchNotFound.as_str()
        );
        assert_eq!(request("api", Some("HEAD"), 0).await.status(), 200);
        let stale = request("api", None, 0).await;
        assert_eq!(
            stale.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::DiffBaseSuperseded.as_str()
        );
        drop(tree);
        drop(git);
        dir.close()?;
        assert_eq!(request("api", None, 1).await.status(), 200);
        let rows = storage.load()?;
        assert_eq!(rows[0].all_repos()[0].base_branch_override, None);
        assert_eq!(rows[0].all_repos()[0].diff_base_generation, 2);
        assert_eq!(rows[0].all_repos()[1].diff_base_generation, 0);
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

        let err = resolve_base_target(&inst, Some("api"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no workspace repos"),
            "should explain --repo does not apply, got: {err}"
        );
    }
}
