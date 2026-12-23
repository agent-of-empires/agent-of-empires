//! Speech input: the connection to the user's Speech server, and recordings into text.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::mutation_guard::ElevatedMutationGuard;
use super::{api_error, api_error_with_code_header, cityhall_block, AppState};
use crate::daemon::ApiErrorCode;
use crate::server::speech::{self, ConnectRequest, Connection, SignIn, SpeechError};

const HINTS_HEADER: &str = "aoe-speech-hints";
/// The provider the recording began with.
const PROVIDER_HEADER: &str = "aoe-speech-provider";

impl IntoResponse for SpeechError {
    fn into_response(self) -> Response {
        api_error_with_code_header(self.code, self.message)
    }
}

async fn stored<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|e| {
            tracing::error!(target: "http.api.speech", "speech connection file: {e:#}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "speech_store_failed",
                "The saved speech connection cannot be used",
            )
        })
}

async fn configured() -> Result<Connection, Response> {
    stored(speech::load).await?.ok_or_else(|| {
        api_error_with_code_header(
            ApiErrorCode::SpeechNotConfigured,
            "Speech recognition is not set up",
        )
    })
}

/// Everything about the connection except the sign-in itself.
fn describe(connection: &Connection) -> serde_json::Value {
    json!({
        "provider": connection.provider,
        "address": connection.address,
        "model": connection.model,
        "signed_in": !matches!(connection.sign_in, SignIn::None),
        "live_drafts": connection.strategy().live_drafts(),
    })
}

pub async fn get_speech(State(state): State<Arc<AppState>>) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let connection = match stored(speech::load).await {
        Ok(connection) => connection,
        Err(response) => return response,
    };
    let local = match connection {
        None if !state.read_only => speech::local_server().await,
        _ => None,
    };
    Json(json!({
        "connection": connection.as_ref().map(describe),
        "local_server": local,
        "cloud_providers": speech::cloud_providers(),
    }))
    .into_response()
}

pub async fn get_speech_models(State(state): State<Arc<AppState>>) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let connection = match configured().await {
        Ok(connection) => connection,
        Err(response) => return response,
    };
    if !connection.strategy().lists_models() {
        return Json(json!({ "models": [connection.model] })).into_response();
    }
    match speech::models(&connection).await {
        Ok(models) => Json(json!({ "models": models })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub async fn put_speech(
    _guard: ElevatedMutationGuard,
    body: Result<Json<ConnectRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let seen = match stored(|| Ok(speech::changes())).await {
        Ok(seen) => seen,
        Err(response) => return response,
    };
    // A saved file that cannot be read must not block setting up a new one.
    let saved = stored(speech::load).await.unwrap_or_default();
    let (connection, seconds) = match speech::connect(request, saved).await {
        Ok(tested) => tested,
        Err(e) => return e.into_response(),
    };
    let described = describe(&connection);
    match stored(move || speech::save(&connection, seen)).await {
        Ok(true) => {}
        Ok(false) => {
            return api_error_with_code_header(
                ApiErrorCode::SpeechChanged,
                "The speech connection was changed meanwhile. Try again",
            )
        }
        Err(response) => return response,
    }
    tracing::info!(target: "http.api.speech", "speech connection saved");
    Json(json!({ "connection": described, "seconds": seconds })).into_response()
}

pub async fn delete_speech(_guard: ElevatedMutationGuard) -> Response {
    match stored(speech::forget).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

pub async fn transcribe_speech(headers: HeaderMap, wav: Bytes) -> Response {
    if !(wav.starts_with(b"RIFF") && wav.get(8..12) == Some(b"WAVE")) {
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "not_wav",
            "The recording must be a WAV file",
        );
    }
    let shown = headers
        .get(HINTS_HEADER)
        .map(|value| percent_encoding::percent_decode(value.as_bytes()).decode_utf8_lossy())
        .unwrap_or_default();
    let hints = speech::clean_hints(&shown);
    let connection = match configured().await {
        Ok(connection) => connection,
        Err(response) => return response,
    };
    // Which sound a Client sends depends on what the provider bills, so a switch must not redirect it.
    if headers
        .get(PROVIDER_HEADER)
        .is_some_and(|began| began.to_str().ok() != json!(connection.provider).as_str())
    {
        return api_error_with_code_header(
            ApiErrorCode::SpeechChanged,
            "The Speech server was changed during the recording. Try again to use the new one",
        );
    }
    match speech::transcribe(&connection, wav.to_vec(), &hints).await {
        Ok(text) => Json(json!({ "text": text })).into_response(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
#[path = "speech_tests.rs"]
mod tests;
