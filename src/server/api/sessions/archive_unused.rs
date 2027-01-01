//! Archives the unused Sessions a Client shows, or that the Daemon's own look found.

use super::*;
use crate::daemon::{ArchiveUnusedBody, ArchiveUnusedOutcome};
use crate::server::unused::{has_work, look, ArchivedBy};
use crate::session::config::UnusedSessions;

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
    let ids = match body {
        Ok(Json(body)) => body.ids,
        Err(error) => return error.into_response(),
    };
    // Their marks can be a minute old.
    let setting = look(&state).await;
    let mut outcome = match setting {
        Some(_) => archive_unused(&state, ids, ArchivedBy::User).await,
        None => ArchiveUnusedOutcome {
            failed: ids,
            ..Default::default()
        },
    };
    outcome.automatic = setting == Some(UnusedSessions::MarkAndArchive);
    match state.runtime.publish(&state).await {
        Ok(snapshot) => {
            crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(outcome))
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(crate) async fn archive_unused(
    state: &Arc<AppState>,
    ids: Vec<String>,
    by: ArchivedBy,
) -> ArchiveUnusedOutcome {
    let mut outcome = ArchiveUnusedOutcome::default();
    for id in ids {
        // The ones before it took their time.
        if has_work(state, &id).await {
            continue;
        }
        let body = UpdateArchiveBody {
            archived: true,
            kill_pane: true,
        };
        let archived = lifecycle::set_archived(state.clone(), id.clone(), body, Some(by));
        match archived.await.status() {
            status if status.is_success() => outcome.archived.push(id),
            StatusCode::NOT_FOUND => {}
            _ => outcome.failed.push(id),
        }
    }
    outcome
}
