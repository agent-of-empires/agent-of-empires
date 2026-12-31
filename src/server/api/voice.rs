//! Voice API handlers: configuration, session lifecycle, and call WebSocket.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::mutation_guard::ElevatedMutationGuard;
use super::{api_error, api_error_with_code_header, cityhall_block, read_only_block, AppState};
use crate::daemon::ApiErrorCode;
use crate::server::voice::providers::{self, Connection, SignIn, VoiceError};
use crate::server::voice::session::VoiceRegistry;

async fn stored<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|e| {
            tracing::error!(target: "http.api.voice", "voice store: {e:#}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "voice_store_failed",
                "The saved voice settings cannot be used",
            )
        })
}

fn describe(connection: &Connection) -> serde_json::Value {
    json!({
        "provider": connection.provider,
        "model": connection.model,
        "voice": connection.voice,
        "signed_in": !matches!(connection.sign_in, SignIn::None),
    })
}

pub async fn get_voice(State(state): State<Arc<AppState>>) -> Response {
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let connection = match stored(providers::load).await {
        Ok(connection) => connection,
        Err(response) => return response,
    };
    let configured = connection.is_some();
    Json(json!({ "configured": configured, "connection": connection.as_ref().map(describe) }))
        .into_response()
}

pub async fn put_voice(
    State(_state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<providers::ConnectRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let seen = match stored(|| Ok(providers::changes())).await {
        Ok(seen) => seen,
        Err(response) => return response,
    };
    let saved = match stored(providers::load).await {
        Ok(saved) => saved,
        Err(response) => return response,
    };
    let (connection, seconds) = match providers::connect(request, saved).await {
        Ok(tested) => tested,
        Err(e) => return e.into_response(),
    };
    let described = describe(&connection);
    match stored(move || providers::save(&connection, seen)).await {
        Ok(true) => {}
        Ok(false) => {
            return api_error_with_code_header(
                ApiErrorCode::VoiceChanged,
                "The voice connection was changed meanwhile. Try again",
            )
        }
        Err(response) => return response,
    }
    tracing::info!(target: "http.api.voice", "voice connection saved");
    Json(json!({ "connection": described, "seconds": seconds })).into_response()
}

pub async fn delete_voice(
    State(_state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
) -> Response {
    match stored(providers::forget).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

pub async fn post_voice_session(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<providers::ConnectRequest>, JsonRejection>,
) -> Response {
    match body {
        Ok(_) => {}
        Err(rejection) => return rejection.into_response(),
    };
    let voice_enabled = true; // TODO: read from state.config.voice.enabled when available
    let read_only = state.read_only;
    let cityhall_mode = state.cityhall_mode;

    let connection = match stored(providers::load).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return api_error_with_code_header(
                ApiErrorCode::VoiceNotConfigured,
                "Voice is not configured. Add an API key first.",
            )
        }
        Err(e) => return e.into_response(),
    };

    let profile = {
        let profile_guard = state.profile.read().unwrap();
        profile_guard.clone()
    };

    let session = match VoiceRegistry::instance().start(
        &profile,
        connection,
        voice_enabled,
        read_only,
        cityhall_mode,
    ) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    Json(json!({ "session_id": session.id, "state": session.state })).into_response()
}

pub async fn get_voice_session(State(state): State<Arc<AppState>>) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let profile = {
        let profile_guard = state.profile.read().unwrap();
        profile_guard.clone()
    };
    let registry = VoiceRegistry::instance();
    if let Some(session) = registry.get(&profile) {
        let described = session.describe();
        Json(json!({ "session_id": described.id, "state": described.state })).into_response()
    } else {
        Json(json!({ "session_id": null, "state": "idle" })).into_response()
    }
}

pub async fn post_voice_sdp(
    State(_state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let _offer = match body {
        Ok(o) => o,
        Err(e) => return e.into_response(),
    };
    Json(json!({ "status": "sdp_recorded" })).into_response()
}

pub async fn post_voice_end(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
) -> Response {
    let profile = {
        let profile_guard = state.profile.read().unwrap();
        profile_guard.clone()
    };
    let registry = VoiceRegistry::instance();
    if let Some(session) = registry.get(&profile) {
        if let Err(e) = registry.end(&profile, &session.id) {
            return e.into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

pub async fn voice_call_ws(
    ws: axum::extract::WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    ws.on_upgrade(|ws| async move {
        // In PR 1 this just echoes and denies tool calls.
        // The actual sideband task will be implemented in PR 2.
        let _ = ws;
    })
}

impl IntoResponse for VoiceError {
    fn into_response(self) -> Response {
        let code = self.code.api_code();
        api_error_with_code_header(code, self.message)
    }
}
