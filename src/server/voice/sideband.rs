//! Provider sideband WebSocket stub.
//!
//! In PR 1 this module is intentionally empty: no sideband relay is run yet.
//! PR 2 will connect to the provider with the API key, translate events into
//! neutral VoiceEvent, forward to the call WebSocket, and answer tool calls
//! with voice_tool_denied (no catalog yet).
