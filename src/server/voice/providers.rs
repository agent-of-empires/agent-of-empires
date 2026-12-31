/// Realtime voice provider types and connection store. First provider: GPT-Live.
/// The Daemon keeps the provider API key, creates the call, mints an ephemeral
/// client secret for the browser, and controls the call over a sideband WebSocket.
/// PR 1 ships only the configuration store and provider-neutral types; the
/// provider sideband connection and event mapping are deferred.
use reqwest::header::{self, HeaderName};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::daemon::ApiErrorCode;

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

    /// Mint an ephemeral client secret for the browser to open WebRTC.
    pub async fn mint_client_secret(
        &self,
        connection: &Connection,
    ) -> Result<ClientSecret, VoiceError> {
        let key = match &connection.sign_in {
            SignIn::Key { key } => key,
            _ => {
                return Err(VoiceError::new(
                    VoiceErrorCode::VoiceNotConfigured,
                    "No API key",
                ))
            }
        };

        let client = reqwest::Client::new();
        let response = client
            .post("https://api.openai.com/v1/realtime/client_secrets")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .json(&serde_json::json!({
                "session": {
                    "type": "realtime",
                    "model": connection.model,
                    "audio": { "output": { "voice": connection.voice } },
                }
            }))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| {
                VoiceError::new(VoiceErrorCode::VoiceUnreachable, "Provider unreachable")
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            tracing::warn!(target: "voice.provider", status = %status, "provider refused the request: {body}");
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

        let secret: ClientSecret = response.json().await.map_err(|_| {
            VoiceError::new(VoiceErrorCode::VoiceFailed, "Invalid provider response")
        })?;

        Ok(secret)
    }

    /// Provider sideband WebSocket URL for the Daemon to connect with the key.
    pub fn sideband_url(&self, _connection: &Connection, call_id: &str) -> String {
        format!("wss://api.openai.com/v1/realtime?call_id={call_id}")
    }

    /// Map a provider-specific event to a neutral VoiceEvent.
    pub fn map_event(&self, event: serde_json::Value) -> Option<VoiceEvent> {
        // OpenAI Realtime API events mapping
        let event_type = event.get("type")?.as_str()?;
        match event_type {
            "session.created" => Some(VoiceEvent::State {
                state: VoiceState::Created,
            }),
            "session.updated" => Some(VoiceEvent::State {
                state: VoiceState::Active,
            }),
            "conversation.item.created" => {
                let item = event.get("item")?;
                let role = match item.get("role")?.as_str()? {
                    "user" => TranscriptRole::User,
                    "assistant" => TranscriptRole::Assistant,
                    _ => return None,
                };
                let text = item
                    .get("content")?
                    .get(0)?
                    .get("text")?
                    .as_str()?
                    .to_string();
                Some(VoiceEvent::TranscriptDelta { role, text })
            }
            "input_audio_buffer.speech_started" => Some(VoiceEvent::SpeechStarted),
            "input_audio_buffer.speech_stopped" => Some(VoiceEvent::SpeechStopped),
            "response.done" => Some(VoiceEvent::ResponseDone),
            "error" => {
                let error = event.get("error")?;
                Some(VoiceEvent::Error {
                    code: error.get("code")?.as_str()?.to_string(),
                    message: error.get("message")?.as_str()?.to_string(),
                })
            }
            _ => None,
        }
    }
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

/// Ephemeral client secret for browser WebRTC.
#[derive(Serialize, Deserialize, Debug)]
pub struct ClientSecret {
    pub value: String,
    pub expires_at: u64,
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

    let connection = Connection {
        provider: request.provider,
        sign_in,
        model: request
            .model
            .unwrap_or_else(|| "gpt-4o-realtime-preview".to_string()),
        voice: request.voice.unwrap_or_else(|| "alloy".to_string()),
        backend: request.backend.unwrap_or_default(),
    };

    let started = std::time::Instant::now();
    // Test the connection by minting a client secret (no audio).
    let _secret = connection
        .strategy()
        .mint_client_secret(&connection)
        .await?;
    Ok((connection, started.elapsed().as_secs_f64()))
}

impl Connection {
    pub fn strategy(&self) -> Provider {
        self.provider
    }
}

/// Voice-specific error codes.
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceErrorCode {
    VoiceDisabled,
    VoiceNotConfigured,
    VoiceBusy,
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
