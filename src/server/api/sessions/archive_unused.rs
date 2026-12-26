//! Archives the unused Sessions a Client shows, or that the Daemon's own check found.

use super::*;
use crate::daemon::{ApiErrorCode, ArchiveUnusedBody, ArchiveUnusedOutcome};
use crate::session::config::UnusedSessions;
use futures_util::{stream, StreamExt};

const MAX_PARALLEL: usize = 4;

pub async fn archive_unused_sessions(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ArchiveUnusedBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let setting = crate::server::unused::setting().await;
    let (archived, failed) = archive_unused(&state, body.ids).await;
    let outcome = ArchiveUnusedOutcome {
        archived,
        failed,
        automatic: setting.is_ok_and(|setting| setting == UnusedSessions::MarkAndArchive),
    };
    match state.runtime.publish(&state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(_) => crate::server::api::api_error_with_code_header(
            ApiErrorCode::OutcomeUnconfirmed,
            "The Sessions may have been archived, but no receipt could be published",
        ),
    }
}

/// The Sessions archived and those that failed; one used in the meantime is neither.
pub(crate) async fn archive_unused(
    state: &Arc<AppState>,
    ids: Vec<String>,
) -> (Vec<String>, Vec<String>) {
    let responses: Vec<_> = stream::iter(ids)
        .map(|id| async move {
            let body = UpdateArchiveBody {
                archived: true,
                kill_pane: true,
            };
            let response = lifecycle::set_archived(state.clone(), id.clone(), body, true).await;
            (id, response)
        })
        .buffer_unordered(MAX_PARALLEL)
        .collect()
        .await;
    let (mut archived, mut failed) = (Vec::new(), Vec::new());
    for (id, response) in responses {
        let status = response.status();
        let code = ApiErrorCode::from_headers(status, response.headers(), false);
        if status.is_success() {
            archived.push(id);
        } else if status != StatusCode::NOT_FOUND && code != Some(ApiErrorCode::StaleTarget) {
            failed.push(id);
        }
    }
    (archived, failed)
}
