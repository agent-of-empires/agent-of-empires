use std::sync::Arc;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

use crate::daemon::{ApiErrorCode, RuntimeHealth};
use crate::server::{api::api_error_with_code_header, AppState};
use crate::session::Storage;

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

pub(super) fn apply_failed(error: anyhow::Error) -> Response {
    if error.is::<StalePlan>() {
        return stale_plan();
    }
    tracing::warn!(%error, "maintenance outcome unavailable");
    outcome_unconfirmed()
}
