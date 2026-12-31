//! Read-only durable provider-switch observations, independent of transcript retention.

use super::*;
use crate::acp::provider_switch::ProviderSwitchOutcome;
use crate::daemon::ApiErrorCode;
use crate::server::api::sessions::cityhall_block_non_structured;

pub async fn provider_switch_outcome(
    State(state): State<Arc<AppState>>,
    Path((id, switch_id)): Path<(String, String)>,
) -> Response {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    outcome_response(
        state
            .acp_supervisor
            .provider_switch_outcome(&id, &switch_id)
            .await,
    )
}

pub async fn latest_provider_switch_outcome(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    outcome_response(
        state
            .acp_supervisor
            .latest_provider_switch_outcome(&id)
            .await,
    )
}

fn outcome_response(result: anyhow::Result<Option<ProviderSwitchOutcome>>) -> Response {
    match result {
        Ok(Some(outcome)) => Json(outcome).into_response(),
        Ok(None) => crate::server::api::api_error_with_code_header(
            ApiErrorCode::ProviderSwitchOutcomeNotFound,
            "No provider-switch outcome is recorded for this Session and operation. This does not prove a switch did not run.",
        ),
        Err(error) => {
            tracing::warn!(target: "acp.switch", %error, "could not read provider-switch outcome");
            (StatusCode::SERVICE_UNAVAILABLE, "Provider-switch status is unavailable; continuity is unconfirmed. Retry this read, not the switch.").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::provider_switch::{ProviderSwitchAdmission, ProviderSwitchCommand};

    #[tokio::test]
    async fn outcome_reads_work_read_only_and_missing_is_not_success() {
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.read_only = true
            });
        let switch_id = uuid::Uuid::new_v4().to_string();
        state
            .acp_supervisor
            .provider_switch_command(ProviderSwitchCommand::Admit(ProviderSwitchAdmission {
                switch_id: switch_id.clone(),
                session_id: "s".into(),
                source_profile: "default".into(),
                target_agent: "claude".into(),
                target_provider: "vertex".into(),
                previous_native_session_id: None,
                authorized_session_lifecycle_generation: 1,
            }))
            .await
            .unwrap()
            .unwrap();
        let exact =
            provider_switch_outcome(State(state.clone()), Path(("s".into(), switch_id.clone())))
                .await;
        let latest = latest_provider_switch_outcome(State(state.clone()), Path("s".into())).await;
        assert_eq!(exact.status(), StatusCode::OK);
        assert_eq!(latest.status(), StatusCode::OK);
        let exact = axum::body::to_bytes(exact.into_body(), usize::MAX)
            .await
            .unwrap();
        let latest = axum::body::to_bytes(latest.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(exact, latest);
        let missing =
            provider_switch_outcome(State(state), Path(("foreign".into(), switch_id))).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            missing.headers()[crate::daemon::ERROR_CODE_HEADER],
            "provider_switch_outcome_not_found"
        );
    }

    #[tokio::test]
    async fn cityhall_outcome_reads_do_not_reveal_foreign_or_unknown_sessions() {
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.cityhall_mode = true
            });
        let exact = provider_switch_outcome(
            State(state.clone()),
            Path(("foreign".into(), uuid::Uuid::new_v4().to_string())),
        )
        .await;
        let latest = latest_provider_switch_outcome(State(state), Path("unknown".into())).await;
        assert_eq!(exact.status(), StatusCode::FORBIDDEN);
        assert_eq!(latest.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            exact.headers()[crate::daemon::ERROR_CODE_HEADER],
            "cityhall_mode"
        );
    }
}
