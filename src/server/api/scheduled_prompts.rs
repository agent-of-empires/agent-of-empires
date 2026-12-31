use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Serialize;

use super::sessions::cityhall_block_non_structured;
use super::{read_only_block, AppState};
use crate::server::session_service::{ScheduledPromptAction, ScheduledPromptError};
use crate::session::ScheduledPrompt;

#[derive(Serialize)]
struct ScheduledPromptView {
    #[serde(flatten)]
    prompt: ScheduledPrompt,
    automatic_wake_paused: bool,
}

async fn scheduled_response(
    state: &AppState,
    id: &str,
    prompts: Vec<ScheduledPrompt>,
) -> axum::response::Response {
    if prompts.is_empty() {
        return Json(Vec::<ScheduledPromptView>::new()).into_response();
    }
    let profile = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .map(|row| row.source_profile.clone());
    let automatic_wake_paused = if let Some(profile) = profile {
        !state.acp_supervisor.is_running(id).await
            && crate::server::acp_reconciler::query_store(
                &state.acp_event_store,
                id,
                "scheduled wake budget",
                move |store, id| {
                    let Ok(crate::acp::event_store::ControlKnowledge::Known(Some(park))) =
                        store.rate_limit_park(id)
                    else {
                        return false;
                    };
                    park.scheduled_wake_failures
                        >= crate::server::acp_reconciler::MAX_SCHEDULED_WAKE_FAILURES
                        && (park.cap_reached
                            || !crate::session::config::profile_config::resolve_config_or_warn(
                                &profile,
                            )
                            .acp
                            .rate_limit_auto_resume)
                },
            )
            .await
            .unwrap_or(false)
    } else {
        false
    };
    Json(
        prompts
            .into_iter()
            .map(|prompt| ScheduledPromptView {
                prompt,
                automatic_wake_paused,
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

pub(crate) async fn scheduled_prompts_list(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    match state.session_service.scheduled_prompts(&id).await {
        Some(prompts) => scheduled_response(&state, &id, prompts).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(crate) async fn scheduled_prompts_update(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(action): Json<ScheduledPromptAction>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    let (status, message) = match state
        .session_service
        .update_scheduled_prompt(&id, action)
        .await
    {
        Ok(prompts) => return scheduled_response(&state, &id, prompts).await,
        Err(ScheduledPromptError::NotFound) => {
            (StatusCode::NOT_FOUND, "Session or message not found")
        }
        Err(ScheduledPromptError::InvalidId) => (StatusCode::BAD_REQUEST, "Invalid message ID"),
        Err(ScheduledPromptError::Empty) => (StatusCode::BAD_REQUEST, "Message is empty"),
        Err(ScheduledPromptError::TooLarge) => {
            (StatusCode::PAYLOAD_TOO_LARGE, "Message is too large")
        }
        Err(ScheduledPromptError::Full) => (StatusCode::CONFLICT, "Too many saved messages"),
        Err(ScheduledPromptError::Conflict) => {
            (StatusCode::CONFLICT, "Message ID is already in use")
        }
        Err(ScheduledPromptError::UnknownSave) => (
            StatusCode::CONFLICT,
            "Could not verify the original save. Check the saved messages and conversation before scheduling it again.",
        ),
        Err(ScheduledPromptError::Stale) => {
            return crate::server::api::text_error_with_code_header(
                crate::daemon::ApiErrorCode::StaleTarget,
                "This saved message changed. Review its current text and delivery status before trying again.",
            );
        }
        Err(ScheduledPromptError::Sandbox(refused)) => {
            return crate::server::api::text_error_with_code_header(
                refused.code(),
                refused.to_string(),
            );
        }
        Err(ScheduledPromptError::NotPersisted) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the scheduled messages",
        ),
    };
    (status, message).into_response()
}
