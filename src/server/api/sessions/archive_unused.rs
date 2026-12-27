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
    let (archived, failed) = archive_unused(&state, body.ids, false).await;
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
            "Some Sessions may be archived already. Check the list before trying again.",
        ),
    }
}

/// The Sessions archived and those that failed. One used in the meantime is in neither list.
pub(crate) async fn archive_unused(
    state: &Arc<AppState>,
    ids: Vec<String>,
    automatic: bool,
) -> (Vec<String>, Vec<String>) {
    let mut outcomes = stream::iter(ids)
        .map(|id| async move {
            let archived = archive_if_unused(state, &id, automatic).await;
            (id, archived)
        })
        .buffer_unordered(MAX_PARALLEL);
    let (mut archived, mut failed) = (Vec::new(), Vec::new());
    while let Some((id, outcome)) = outcomes.next().await {
        match outcome {
            Some(true) => archived.push(id),
            Some(false) => failed.push(id),
            None => {}
        }
    }
    (archived, failed)
}

/// Whether the Session is archived now, or `None` for one in use or gone.
async fn archive_if_unused(state: &Arc<AppState>, id: &str, automatic: bool) -> Option<bool> {
    match crate::server::unused::still_unused(state, id, automatic).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            tracing::warn!(target: "session.unused", session = %id, "not archived: {error:#}");
            return Some(false);
        }
    }
    let body = UpdateArchiveBody {
        archived: true,
        kill_pane: true,
    };
    let response = lifecycle::set_archived(state.clone(), id.to_owned(), body, true).await;
    let status = response.status();
    let code = ApiErrorCode::from_headers(status, response.headers(), false);
    if status == StatusCode::NOT_FOUND || code == Some(ApiErrorCode::StaleTarget) {
        return None;
    }
    // An error can follow the save, so the row has the last word.
    let rows = state.instances.read().await;
    Some(status.is_success() || rows.iter().any(|row| row.id == id && row.is_archived()))
}
