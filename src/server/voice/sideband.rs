//! Provider sideband WebSocket: connects to the provider with the API key,
//! translates events into neutral VoiceEvent, forwards to the call WebSocket,
//! and answers tool calls with voice_tool_denied (no catalog yet).

use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::providers::{Connection, VoiceError, VoiceErrorCode, VoiceEvent};
use crate::server::api::api_error;

/// Task that runs the provider sideband WebSocket for a voice session.
///
/// In PR 1 this just answers tool calls with `voice_tool_denied` since the
/// tool catalog isn't built yet (PR 2).
pub async fn run_sideband(
    connection: Connection,
    call_id: String,
    call_events: mpsc::Sender<VoiceEvent>,
) -> Result<(), VoiceError> {
    let sideband_url = connection.strategy().sideband_url(&connection, &call_id);
    let key = match &connection.sign_in {
        super::providers::SignIn::Key { key } => key,
        _ => {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceNotConfigured,
                "No API key for sideband",
            ))
        }
    };

    let (ws_stream, _response) = connect_async(&sideband_url).await.map_err(|e| {
        VoiceError::new(
            VoiceErrorCode::VoiceUnreachable,
            format!("Failed to connect sideband: {e}"),
        )
    })?;

    let (mut write, mut read) = ws_stream.split();

    // Send auth header with key.
    let auth_msg = json!({
        "type": "auth",
        "api_key": key,
    });
    write
        .send(Message::Text(auth_msg.to_string().into()))
        .await
        .map_err(|_| {
            VoiceError::new(
                VoiceErrorCode::VoiceFailed,
                "Failed to send auth to provider",
            )
        })?;

    loop {
        tokio::select! {
            // Receive from provider sideband
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let text_str = text.to_string();
                        if let Ok(event) = serde_json::from_str::<Value>(&text_str) {
                            // Map provider event to neutral VoiceEvent.
                            if let Some(neutral) = connection.strategy().map_event(event) {
                                // In PR 1, intercept tool calls and deny them.
                                if matches!(neutral, VoiceEvent::ToolCall { .. }) {
                                    let denied = VoiceEvent::Error {
                                        code: "voice_tool_denied".to_string(),
                                        message: "Tool calls are not enabled yet".to_string(),
                                    };
                                    let _ = call_events.send(denied).await;
                                } else {
                                    let _ = call_events.send(neutral).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Err(e)) => {
                        tracing::warn!(target: "voice.sideband", "provider sideband error: {e}");
                        break;
                    }
                    None => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

/// Result of a tool call execution on the sideband.
#[derive(Serialize)]
pub struct ToolResult {
    pub call_id: String,
    pub result: Value,
}

/// Error response for a tool call.
#[derive(Serialize)]
pub struct ToolError {
    pub call_id: String,
    pub code: String,
    pub message: String,
}
