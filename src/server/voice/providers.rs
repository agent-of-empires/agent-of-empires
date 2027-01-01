/// GPT-Live voice provider types and connection store.
/// The Daemon keeps the provider API key and, in a later PR, creates the call
/// with `POST /v1/live/sessions` and controls it over a sideband WebSocket.
/// PR 1 ships only the configuration store, key/model validation, and the
/// provider-neutral event types.
use reqwest::header::{self, HeaderName};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::daemon::ApiErrorCode;

const ERROR_BODY_LIMIT: usize = 1024;
const LIVE_MODEL: &str = "gpt-live-1.2";

/// Provider kind stored in the connection.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    GptLive,
}

impl Provider {
    pub const ALL: [Provider; 1] = [Provider::GptLive];

    pub fn key_header(&self, key: &str) -> (HeaderName, String) {
        (header::AUTHORIZATION, format!("Bearer {key}"))
    }

    /// Check that the key can reach GPT-Live and that the model is available.
    /// This uses the Models API so setup never creates or bills a live session.
    pub async fn validate(&self, connection: &Connection) -> Result<(), VoiceError> {
        let key = match &connection.sign_in {
            SignIn::Key { key } => key,
            _ => {
                return Err(VoiceError::new(
                    VoiceErrorCode::VoiceNotConfigured,
                    "No API key",
                ))
            }
        };

        let url = model_url(&connection.model)?;

        let response = reqwest::Client::new()
            .get(url)
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| {
                VoiceError::new(VoiceErrorCode::VoiceUnreachable, "Provider unreachable")
            })?;

        let status = response.status();
        if !status.is_success() {
            match provider_error_code(response).await {
                Some(provider_code) => tracing::warn!(
                    target: "voice.provider",
                    %status,
                    provider_code,
                    "voice provider refused the request"
                ),
                None => tracing::warn!(
                    target: "voice.provider",
                    %status,
                    "voice provider refused the request"
                ),
            }
            let (code, message) =
                if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    (
                        VoiceErrorCode::VoiceSignInRefused,
                        "The voice provider refused the sign-in. Check the API key and try again.",
                    )
                } else {
                    (
                        VoiceErrorCode::VoiceFailed,
                        "The voice provider could not complete the request. Try again.",
                    )
                };
            return Err(VoiceError::new(code, message));
        }

        Ok(())
    }

    /// GPT-Live sideband WebSocket URL for the Daemon to attach with the key.
    pub fn sideband_url(&self, _connection: &Connection, session_id: &str) -> String {
        format!("wss://api.openai.com/v1/live/sessions/{session_id}/attach")
    }

    /// Map a GPT-Live event to a neutral VoiceEvent.
    pub fn map_event(&self, event: serde_json::Value) -> Option<VoiceEvent> {
        let event_type = event.get("type")?.as_str()?;
        match event_type {
            "session.started" | "session.resumed" | "session.updated" => Some(VoiceEvent::State {
                state: VoiceState::Active,
            }),
            "session.closed" => Some(VoiceEvent::State {
                state: VoiceState::Ended,
            }),
            "session.input_transcript.delta" => Some(VoiceEvent::TranscriptDelta {
                role: TranscriptRole::User,
                text: event.get("delta")?.as_str()?.to_string(),
            }),
            "session.output_transcript.delta" => Some(VoiceEvent::TranscriptDelta {
                role: TranscriptRole::Assistant,
                text: event.get("delta")?.as_str()?.to_string(),
            }),
            "error" => {
                let error = event.get("error")?;
                let code = error
                    .get("code")
                    .and_then(|value| value.as_str())
                    .or_else(|| error.get("type").and_then(|value| value.as_str()))
                    .unwrap_or("error");
                Some(VoiceEvent::Error {
                    code: code.to_string(),
                    message: error
                        .get("message")
                        .and_then(|value| value.as_str())
                        .unwrap_or("Provider error")
                        .to_string(),
                })
            }
            _ => None,
        }
    }
}

fn model_url(model: &str) -> Result<reqwest::Url, VoiceError> {
    let mut url = reqwest::Url::parse("https://api.openai.com/v1/models")
        .map_err(|_| VoiceError::new(VoiceErrorCode::VoiceFailed, "Invalid provider URL"))?;
    url.path_segments_mut()
        .map_err(|_| VoiceError::new(VoiceErrorCode::VoiceFailed, "Invalid provider URL"))?
        .push(model);
    Ok(url)
}

fn supported_live_model(requested: Option<&str>) -> Result<String, VoiceError> {
    match requested {
        None => Ok(LIVE_MODEL.to_string()),
        Some(model) if model == LIVE_MODEL => Ok(LIVE_MODEL.to_string()),
        Some(_) => Err(VoiceError::new(
            VoiceErrorCode::VoiceFailed,
            "This model cannot run voice calls. Use gpt-live-1.2 and try again.",
        )),
    }
}

fn known_error_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "authentication_error" => "authentication_error",
        "insufficient_quota" => "insufficient_quota",
        "invalid_api_key" => "invalid_api_key",
        "invalid_request_error" => "invalid_request_error",
        "model_not_found" => "model_not_found",
        "not_found_error" => "not_found_error",
        "permission_error" => "permission_error",
        "rate_limit_exceeded" => "rate_limit_exceeded",
        _ => return None,
    })
}

fn provider_error_code_from_body(body: &[u8]) -> Option<&'static str> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(|code| code.as_str())?;
    known_error_code(code)
}

/// Read at most `ERROR_BODY_LIMIT` bytes and return a known provider error code.
async fn provider_error_code(mut response: reqwest::Response) -> Option<&'static str> {
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(ERROR_BODY_LIMIT - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    provider_error_code_from_body(&body)
}

/// Neutral event set for call WebSocket messages.
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VoiceEvent {
    State {
        state: VoiceState,
    },
    TranscriptDelta {
        role: TranscriptRole,
        text: String,
    },
    SpeechStarted,
    SpeechStopped,
    ResponseDone,
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    Error {
        code: String,
        message: String,
    },
    Usage {
        input_tokens: u32,
        output_tokens: u32,
    },
}

/// Voice session state.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum VoiceState {
    Created,
    Connecting,
    Active,
    Ended,
    Error,
}

/// Transcript role.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptRole {
    User,
    Assistant,
}

/// Connection stored on disk (like speech.json).
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub struct Connection {
    pub provider: Provider,
    pub model: String,
    pub voice: String,
    #[serde(default)]
    pub backend: BackendConfig,
    pub sign_in: SignIn,
}

/// Backend agent configuration (placeholder for PR 4).
#[derive(Clone, Default, Serialize, Deserialize, Debug)]
pub struct BackendConfig {
    #[serde(default)]
    pub agent: String,
}

/// Sign-in method (API key for GPT-Live).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SignIn {
    #[default]
    None,
    Key {
        key: String,
    },
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Key { .. } => f.write_str("Key { key: <redacted> }"),
        }
    }
}

/// Request to connect/test the voice provider.
#[derive(Deserialize, Debug)]
pub struct ConnectRequest {
    pub provider: Provider,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub backend: Option<BackendConfig>,
    pub sign_in: Option<SignIn>,
}

/// Connection store path.
fn store_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::session::get_app_dir()?.join("voice.json"))
}

/// Load the stored voice connection.
pub fn load() -> anyhow::Result<Option<Connection>> {
    let path = store_path()?;
    crate::util::secure_store::check_path_security(&path)?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Save the voice connection (with optimistic locking via changes counter).
static CHANGES: std::sync::Mutex<u64> = std::sync::Mutex::new(0);

pub fn changes() -> u64 {
    *CHANGES.lock().unwrap()
}

pub fn save(connection: &Connection, seen: u64) -> anyhow::Result<bool> {
    let mut changes = CHANGES.lock().unwrap();
    if *changes != seen {
        return Ok(false);
    }
    crate::util::secure_store::write_private(
        &store_path()?,
        &serde_json::to_vec_pretty(connection)?,
    )?;
    *changes += 1;
    Ok(true)
}

pub fn forget() -> anyhow::Result<()> {
    let mut changes = CHANGES.lock().unwrap();
    *changes += 1;
    match std::fs::remove_file(store_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Test the connection before saving.
pub async fn connect(
    request: ConnectRequest,
    saved: Option<Connection>,
) -> Result<(Connection, f64), VoiceError> {
    let saved = saved.filter(|saved| saved.provider == request.provider);
    let sign_in = match &request.sign_in {
        Some(sign_in) => sign_in.clone(),
        None => saved
            .as_ref()
            .map(|saved| saved.sign_in.clone())
            .unwrap_or_default(),
    };

    let model = supported_live_model(request.model.as_deref())?;
    let connection = Connection {
        provider: request.provider,
        sign_in,
        model,
        voice: request.voice.unwrap_or_else(|| "marin".to_string()),
        backend: request.backend.unwrap_or_default(),
    };

    let started = std::time::Instant::now();
    connection.strategy().validate(&connection).await?;
    Ok((connection, started.elapsed().as_secs_f64()))
}

impl Connection {
    pub fn strategy(&self) -> Provider {
        self.provider
    }
}

/// Voice-specific error codes.
#[allow(
    clippy::enum_variant_names,
    reason = "The Voice prefix matches the names exposed by the API"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceErrorCode {
    VoiceDisabled,
    VoiceNotConfigured,
    VoiceBusy,
    VoiceSessionNotFound,
    VoiceReadOnly,
    VoiceCityhallMode,
    VoiceSignInRefused,
    VoiceUnreachable,
    VoiceFailed,
    VoiceChanged,
    VoiceSdpExchangeFailed,
    VoiceToolDenied,
    VoiceToolTimeout,
    VoiceToolConfirmationRequired,
    VoiceToolRateLimited,
}

impl VoiceErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::VoiceDisabled => "voice_disabled",
            Self::VoiceNotConfigured => "voice_not_configured",
            Self::VoiceBusy => "voice_busy",
            Self::VoiceSessionNotFound => "voice_session_not_found",
            Self::VoiceReadOnly => "read_only",
            Self::VoiceCityhallMode => "cityhall_mode",
            Self::VoiceSignInRefused => "voice_sign_in_refused",
            Self::VoiceUnreachable => "voice_unreachable",
            Self::VoiceFailed => "voice_failed",
            Self::VoiceChanged => "voice_changed",
            Self::VoiceSdpExchangeFailed => "voice_sdp_exchange_failed",
            Self::VoiceToolDenied => "voice_tool_denied",
            Self::VoiceToolTimeout => "voice_tool_timeout",
            Self::VoiceToolConfirmationRequired => "voice_tool_confirmation_required",
            Self::VoiceToolRateLimited => "voice_tool_rate_limited",
        }
    }

    pub fn api_code(self) -> ApiErrorCode {
        match self {
            VoiceErrorCode::VoiceDisabled => ApiErrorCode::VoiceDisabled,
            VoiceErrorCode::VoiceNotConfigured => ApiErrorCode::VoiceNotConfigured,
            VoiceErrorCode::VoiceBusy => ApiErrorCode::VoiceBusy,
            VoiceErrorCode::VoiceSessionNotFound => ApiErrorCode::VoiceSessionNotFound,
            VoiceErrorCode::VoiceSignInRefused => ApiErrorCode::VoiceSignInRefused,
            VoiceErrorCode::VoiceUnreachable => ApiErrorCode::VoiceUnreachable,
            VoiceErrorCode::VoiceFailed => ApiErrorCode::VoiceFailed,
            VoiceErrorCode::VoiceChanged => ApiErrorCode::VoiceChanged,
            VoiceErrorCode::VoiceSdpExchangeFailed => ApiErrorCode::VoiceSdpExchangeFailed,
            VoiceErrorCode::VoiceReadOnly => ApiErrorCode::ReadOnly,
            VoiceErrorCode::VoiceCityhallMode => ApiErrorCode::CityhallMode,
            VoiceErrorCode::VoiceToolDenied => ApiErrorCode::VoiceToolDenied,
            VoiceErrorCode::VoiceToolTimeout => ApiErrorCode::VoiceToolTimeout,
            VoiceErrorCode::VoiceToolConfirmationRequired => {
                ApiErrorCode::VoiceToolConfirmationRequired
            }
            VoiceErrorCode::VoiceToolRateLimited => ApiErrorCode::VoiceToolRateLimited,
        }
    }
}

/// Voice error used by handlers.
#[derive(Debug)]
pub struct VoiceError {
    pub code: VoiceErrorCode,
    pub message: String,
}

impl VoiceError {
    pub fn new(code: VoiceErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<VoiceError> for axum::response::Response {
    fn from(err: VoiceError) -> Self {
        let code = err.code.api_code();
        crate::server::api::api_error_with_code_header(code, err.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_lookup_url_has_one_slash() {
        assert_eq!(
            model_url("gpt-live-1.2").unwrap().as_str(),
            "https://api.openai.com/v1/models/gpt-live-1.2"
        );
    }

    #[test]
    fn only_the_live_model_is_accepted() {
        assert_eq!(supported_live_model(None).unwrap(), "gpt-live-1.2");
        assert_eq!(
            supported_live_model(Some("gpt-live-1.2")).unwrap(),
            "gpt-live-1.2"
        );
        assert!(supported_live_model(Some("gpt-realtime-2.1")).is_err());
    }

    #[test]
    fn provider_error_code_accepts_only_known_codes() {
        assert_eq!(
            provider_error_code_from_body(br#"{"error":{"code":"invalid_api_key"}}"#),
            Some("invalid_api_key")
        );
        assert_eq!(
            provider_error_code_from_body(br#"{"error":{"type":"authentication_error"}}"#),
            Some("authentication_error")
        );
        assert_eq!(
            provider_error_code_from_body(br#"{"error":{"code":"sk-secret123"}}"#),
            None
        );
    }
}
