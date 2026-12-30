//! Deleting old structured view history on request.

use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;

use crate::acp::prune::PruneResult;
use crate::daemon::{PruneHistoryBody, PruneHistoryOutcome, PruneHistoryPlan, PruneHistoryResult};
use crate::server::api::sessions::local_caller;
use crate::server::api::{api_error, cityhall_block, read_only_block};
use crate::server::principal::Principal;
use crate::server::AppState;

pub async fn plan_acp_prune(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(body): Json<PruneHistoryBody>,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if let Err(response) = admit(&headers, principal, body.before_ms) {
        return response;
    }
    let store = state.acp_event_store.clone();
    let planned = tokio::task::spawn_blocking(move || {
        let plan = store.prune_plan(body.before_ms)?;
        anyhow::Ok(PruneHistoryPlan {
            events: plan.events,
            sessions: plan.sessions,
            store_bytes: store.size_bytes(),
            unused_bytes: store.unused_bytes()?,
        })
    })
    .await;
    match planned.map_err(anyhow::Error::from).and_then(|plan| plan) {
        Ok(plan) => state.runtime.committed_outcome_response(Json(plan)),
        Err(error) => {
            tracing::warn!(target: "acp.event_store", "plan history prune: {error:#}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "prune_plan_failed",
                "AoE could not check how much history can be deleted. Nothing was deleted. Check the Daemon's log, then try again.",
            )
        }
    }
}

pub async fn apply_acp_prune(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(body): Json<PruneHistoryBody>,
) -> Response {
    if let Some(response) = cityhall_block(&state).or_else(|| read_only_block(&state)) {
        return response;
    }
    if let Err(response) = admit(&headers, principal, body.before_ms) {
        return response;
    }
    let store = state.acp_event_store.clone();
    let cache = state.acp_control_cache.clone();
    let pruned =
        tokio::task::spawn_blocking(move || crate::acp::prune::run(&store, &cache, body.before_ms))
            .await;
    match pruned {
        Ok(outcome) => state
            .runtime
            .committed_outcome_response(Json(PruneHistoryOutcome {
                events: outcome.events,
                sessions: outcome.sessions,
                bytes_before: outcome.bytes_before,
                bytes_after: outcome.bytes_after,
                result: match outcome.result {
                    PruneResult::Shrunk => PruneHistoryResult::Shrunk,
                    PruneResult::NotShrunk => PruneHistoryResult::NotShrunk,
                    PruneResult::DeleteFailed => PruneHistoryResult::DeleteFailed,
                },
            })),
        Err(error) => {
            tracing::warn!(target: "acp.event_store", "history prune did not finish: {error}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "prune_unconfirmed",
                "The result of the deletion is unknown. Running it again is safe.",
            )
        }
    }
}

fn admit(
    headers: &HeaderMap,
    principal: Option<Extension<Principal>>,
    before_ms: i64,
) -> Result<(), Response> {
    local_caller(headers, principal)?;
    if before_ms > jiff::Timestamp::now().as_millisecond() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "date_in_future",
            "That date is in the future. Nothing was deleted. Pick today or an earlier date.",
        ));
    }
    Ok(())
}
