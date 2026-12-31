//! Voice API handlers: configuration, session lifecycle, and call WebSocket.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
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

async fn voice_enabled() -> bool {
    tokio::task::spawn_blocking(|| crate::session::Config::load_or_warn().voice.enabled)
        .await
        .unwrap_or(false)
}

async fn require_enabled() -> Result<(), Response> {
    if voice_enabled().await {
        Ok(())
    } else {
        Err(api_error_with_code_header(
            ApiErrorCode::VoiceDisabled,
            "Voice sessions are off. Enable the voice setting first.",
        ))
    }
}

fn current_profile(state: &AppState) -> String {
    let profile = state.profile.read().unwrap();
    profile.clone()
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
    if let Err(response) = require_enabled().await {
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
    if let Err(response) = require_enabled().await {
        return response;
    }
    let seen = match stored(|| Ok(providers::changes())).await {
        Ok(seen) => seen,
        Err(response) => return response,
    };
    // A saved file that cannot be read must not block setting up a new one.
    let saved = stored(providers::load).await.unwrap_or_default();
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
    if let Err(response) = require_enabled().await {
        return response;
    }
    match stored(providers::forget).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

pub async fn post_voice_session(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if let Err(rejection) = body {
        return rejection.into_response();
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let voice_enabled = voice_enabled().await;
    if !voice_enabled {
        return api_error_with_code_header(
            ApiErrorCode::VoiceDisabled,
            "Voice sessions are off. Enable the voice setting first.",
        );
    }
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

    let profile = current_profile(&state);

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
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if let Err(response) = require_enabled().await {
        return response;
    }
    let profile = current_profile(&state);
    let registry = VoiceRegistry::instance();
    if let Some(session) = registry.get(&profile) {
        let described = session.describe();
        Json(json!({ "session_id": described.id, "state": described.state })).into_response()
    } else {
        Json(json!({ "session_id": null, "state": "idle" })).into_response()
    }
}

fn active_session(profile: &str, id: &str) -> Result<(), Response> {
    match VoiceRegistry::instance().get(profile) {
        Some(session) if session.id == id => Ok(()),
        _ => Err(api_error_with_code_header(
            ApiErrorCode::VoiceNotConfigured,
            "No such voice session for this profile.",
        )),
    }
}

pub async fn post_voice_sdp(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if let Err(e) = body {
        return e.into_response();
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if let Err(response) = require_enabled().await {
        return response;
    }
    let profile = current_profile(&state);
    if let Err(response) = active_session(&profile, &id) {
        return response;
    }
    Json(json!({ "status": "sdp_recorded" })).into_response()
}

pub async fn post_voice_end(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    _guard: ElevatedMutationGuard,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if let Err(response) = require_enabled().await {
        return response;
    }
    let profile = current_profile(&state);
    let registry = VoiceRegistry::instance();
    if let Some(session) = registry.get(&profile) {
        if session.id != id {
            return api_error_with_code_header(
                ApiErrorCode::VoiceNotConfigured,
                "No such voice session for this profile.",
            );
        }
        if let Err(e) = registry.end(&profile, &session.id) {
            return e.into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

pub async fn voice_call_ws(
    Path(id): Path<String>,
    ws: axum::extract::WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    if let Err(response) = require_enabled().await {
        return response;
    }
    let profile = current_profile(&state);
    if let Err(response) = active_session(&profile, &id) {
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
