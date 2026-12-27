use std::sync::Arc;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

use crate::daemon::{ApiErrorCode, RuntimeHealth};
use crate::server::{api::api_error_with_code_header, AppState};
use crate::session::Storage;

pub(super) fn local_caller(
    headers: &axum::http::HeaderMap,
    principal: Option<axum::Extension<crate::server::principal::Principal>>,
) -> Result<crate::server::orphan_session_cleanup::Caller, Response> {
    use crate::server::orphan_session_cleanup::{caller, denied};

    if !headers.contains_key(crate::daemon::RUNTIME_EPOCH_HEADER) {
        return Err(denied(headers));
    }
    caller(headers, principal, None, None).ok_or_else(|| {
        api_error_with_code_header(
            ApiErrorCode::LocalOwnerRequired,
            "Run this command on the Daemon host through its local Unix socket",
        )
    })
}

pub(super) async fn profile(
    state: &AppState,
    requested: Option<String>,
) -> Result<String, Response> {
    if *state.canonical_health.read().await != RuntimeHealth::Healthy {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let metadata = state.canonical_metadata.read().await;
    let name = requested.unwrap_or_else(|| metadata.default_profile.clone());
    if metadata.profiles.iter().any(|entry| entry.name == name) {
        Ok(name)
    } else {
        Err(api_error_with_code_header(
            ApiErrorCode::ProfileNotFound,
            "Profile not found",
        ))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("The plan is no longer applicable; run a fresh preview")]
pub(super) struct StalePlan;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct BoundProfile {
    pub name: String,
    identity: (u64, u64),
}

impl BoundProfile {
    pub fn from_storage(storage: &Storage) -> anyhow::Result<Self> {
        Ok(Self {
            name: storage.profile().into(),
            identity: storage.bound_profile_identity()?,
        })
    }

    pub fn verify(&self, storage: &Storage) -> anyhow::Result<()> {
        storage
            .verify_bound_profile()
            .map_err(|error| error.context(StalePlan))?;
        anyhow::ensure!(
            storage.bound_profile_identity()? == self.identity,
            StalePlan
        );
        Ok(())
    }
}

pub(super) fn plan_capacity() -> Response {
    api_error_with_code_header(
        ApiErrorCode::CleanupPlanCapacity,
        "Plan capacity reached; try a fresh preview shortly",
    )
}

pub(super) fn stale_plan() -> Response {
    api_error_with_code_header(ApiErrorCode::StaleTarget, StalePlan.to_string())
}

pub(super) fn preview_failed(error: impl std::fmt::Display) -> Response {
    tracing::warn!(%error, "maintenance preview failed");
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

pub(super) fn outcome_unconfirmed() -> Response {
    api_error_with_code_header(
        ApiErrorCode::OutcomeUnconfirmed,
        "Check the same Daemon before trying again",
    )
}

pub(super) async fn receipt(state: &Arc<AppState>, outcome: impl serde::Serialize) -> Response {
    match state.runtime.publish(state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(_) => outcome_unconfirmed(),
    }
}

pub(super) async fn committed_receipt<T: serde::Serialize>(
    state: &Arc<AppState>,
    mut outcome: T,
    on_unpublished: impl FnOnce(&mut T),
) -> Response {
    match state.runtime.publish(state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(error) => {
            tracing::warn!(%error, "committed maintenance outcome could not be published");
            on_unpublished(&mut outcome);
            state.runtime.committed_outcome_response(Json(outcome))
        }
    }
}

pub(super) fn apply_failed(error: anyhow::Error) -> Response {
    if error.is::<StalePlan>() {
        return stale_plan();
    }
    tracing::warn!(%error, "maintenance outcome unavailable");
    outcome_unconfirmed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{
        ApplyMaintenancePlanBody, SessionImportPlanBody, WorktreeCleanupPlanBody,
        RUNTIME_EPOCH_HEADER,
    };
    use crate::server::principal::Principal;
    use axum::{
        extract::{Extension, State},
        Json,
    };

    #[tokio::test]
    #[serial_test::serial]
    async fn tcp_callers_cannot_preview_or_apply_host_maintenance() {
        let _home = crate::session::test_support::isolate_app_dir();
        Storage::new_unwatched("default").unwrap();
        let state =
            State(crate::server::test_support::build_native_test_app_state(Vec::new()).await);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            RUNTIME_EPOCH_HEADER,
            axum::http::HeaderValue::from_static("test"),
        );
        let peer = || Some(Extension(Principal::TokenHolder));
        let apply = || {
            Json(ApplyMaintenancePlanBody {
                plan_id: uuid::Uuid::new_v4().to_string(),
            })
        };
        let result = [
            super::super::plan_session_import(
                state.clone(),
                headers.clone(),
                peer(),
                Json(SessionImportPlanBody {
                    profile: None,
                    roots: None,
                    claude_config_dir: std::env::temp_dir(),
                    structured: false,
                    group: None,
                    prepare_apply: false,
                    launch: false,
                    size: None,
                }),
            )
            .await,
            super::super::apply_session_import(state.clone(), headers.clone(), peer(), apply())
                .await,
            super::super::launch_session_import(
                state.clone(),
                headers.clone(),
                peer(),
                Json(crate::daemon::ImportLaunchSelection {
                    epoch: String::new(),
                    profile: String::new(),
                    targets: Vec::new(),
                    size: None,
                }),
            )
            .await,
            super::super::plan_worktree_cleanup(
                state.clone(),
                headers.clone(),
                peer(),
                Json(WorktreeCleanupPlanBody {
                    profile: None,
                    directory: std::env::temp_dir(),
                    prepare_apply: false,
                }),
            )
            .await,
            super::super::apply_worktree_cleanup(state, headers, peer(), apply()).await,
        ];
        for response in result {
            assert_eq!(
                ApiErrorCode::from_headers(response.status(), response.headers(), false),
                Some(ApiErrorCode::LocalOwnerRequired)
            );
        }
    }
}
