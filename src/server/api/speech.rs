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
use crate::server::speech::suggestions::{self, Change, Fix};
use crate::server::speech::words::{self, SaveWord};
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
    stored_or(|_| "The saved speech settings cannot be used".into(), work).await
}

async fn stored_words<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    stored_or(|_| words::trouble(), work).await
}

async fn stored_suggestions<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    stored_or(suggestions::trouble, work).await
}

async fn stored_or<T: Send + 'static>(
    message: impl FnOnce(&anyhow::Error) -> String,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|e| {
            tracing::error!(target: "http.api.speech", "speech store: {e:#}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "speech_store_failed",
                message(&e),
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
    let own = connection.as_ref().is_some_and(|c| c.strategy().my_words());
    // Without an own server too, since only reading them forgets the old ones.
    let suggestions = if state.read_only {
        None
    } else {
        stored_suggestions(suggestions::summary).await.ok()
    };
    Json(json!({
        "connection": connection.as_ref().map(describe),
        "suggestions": suggestions.filter(|_| own),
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

pub async fn get_speech_words(State(state): State<Arc<AppState>>) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    match stored_words(words::load).await {
        Ok(list) => Json(list.shown()).into_response(),
        Err(response) => response,
    }
}

async fn change_words(
    change: impl FnOnce(&mut words::MyWords) -> Result<Option<words::Changed>, String> + Send + 'static,
) -> Response {
    match stored_words(|| words::change(change)).await {
        Ok(Ok(shown)) => Json(shown).into_response(),
        Ok(Err(refused)) => api_error(StatusCode::BAD_REQUEST, "speech_word_refused", refused),
        Err(response) => response,
    }
}

pub async fn put_speech_word(Json(request): Json<SaveWord>) -> Response {
    change_words(|list| list.set(request)).await
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum DeleteWord {
    /// Oldest first.
    Undo {
        undo: Vec<words::Changed>,
    },
    Word {
        word: String,
    },
}

pub async fn delete_speech_word(Json(request): Json<DeleteWord>) -> Response {
    change_words(move |list| {
        match request {
            DeleteWord::Undo { undo } => undo
                .into_iter()
                .rev()
                .try_for_each(|changed| list.undo(changed))?,
            DeleteWord::Word { word } => list.remove(&word),
        }
        Ok(None)
    })
    .await
}

pub async fn get_speech_suggestions(State(state): State<Arc<AppState>>) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    match stored_suggestions(suggestions::shown).await {
        Ok(shown) => Json(shown).into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
pub struct SentFixes {
    fixes: Vec<Fix>,
}

/// Keeps nothing unless the user's own Speech server is connected.
pub async fn post_speech_suggestions(Json(sent): Json<SentFixes>) -> Response {
    match configured().await {
        Ok(connection) if connection.strategy().my_words() => {}
        Ok(_) => return StatusCode::NO_CONTENT.into_response(),
        Err(response) => return response,
    }
    match stored_suggestions(move || suggestions::note(&sent.fixes)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

pub async fn patch_speech_suggestions(Json(change): Json<Change>) -> Response {
    match stored_suggestions(move || suggestions::change(change)).await {
        Ok(shown) => Json(shown).into_response(),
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
    // Without a list that can be read, dictation still works.
    let use_my_words = connection.strategy().my_words();
    let my_words = if use_my_words {
        stored_words(words::load).await.unwrap_or_default().hints()
    } else {
        Vec::new()
    };
    let hints = speech::clean_hints(&my_words, &shown);
    let text = match speech::transcribe(&connection, wav.to_vec(), &hints).await {
        Ok(text) => text,
        Err(e) => return e.into_response(),
    };
    let text = if use_my_words {
        let heard = text.clone();
        match stored_words(move || words::apply(&heard)).await {
            Ok((text, used)) => {
                if !used.is_empty() {
                    // Not waited for: a slow disk must not hold the text back.
                    tokio::task::spawn_blocking(move || words::mark_used(&used));
                }
                text
            }
            Err(_) => text,
        }
    } else {
        text
    };
    Json(json!({ "text": text })).into_response()
}

#[cfg(test)]
#[path = "speech_tests.rs"]
mod tests;
