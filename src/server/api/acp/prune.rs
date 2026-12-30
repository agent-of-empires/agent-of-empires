//! Deleting old structured view history on request.

use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::daemon::PruneHistoryBody;
use crate::server::principal::Principal;
use crate::server::AppState;

pub async fn plan_acp_prune(
    State(_state): State<Arc<AppState>>,
    _headers: HeaderMap,
    _principal: Option<Extension<Principal>>,
    Json(_body): Json<PruneHistoryBody>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}

pub async fn apply_acp_prune(
    State(_state): State<Arc<AppState>>,
    _headers: HeaderMap,
    _principal: Option<Extension<Principal>>,
    Json(_body): Json<PruneHistoryBody>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
