use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;

use super::sessions::cityhall_block_non_structured;
use super::{read_only_block, AppState};
use crate::server::session_service::{ScheduledPromptAction, ScheduledPromptError};

pub(crate) async fn scheduled_prompts_list(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    match state.session_service.scheduled_prompts(&id).await {
        Some(prompts) => Json(prompts).into_response(),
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
        Ok(prompts) => return Json(prompts).into_response(),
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
                "This message's delivery status changed. Check the conversation and try again.",
            );
        }
        Err(ScheduledPromptError::NotPersisted) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the scheduled messages",
        ),
    };
    (status, message).into_response()
}
