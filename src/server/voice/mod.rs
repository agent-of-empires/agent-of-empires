//! Realtime duplex voice sessions: configuration store, provider strategies, in-memory
//! session registry, sideband relay, and confirmation gate.

pub mod providers;
pub mod session;
pub mod sideband;

pub use providers::{Connection, Provider, VoiceError, VoiceErrorCode};
