//! Voice session registry and runtime: one active call per profile, in-memory only.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

use super::providers::VoiceErrorCode;
use super::providers::{Connection, VoiceState};
use super::VoiceError;

/// A session with no activity for this long ends by itself.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// A live voice call, in memory only. No audio, no transcript text is ever logged.
#[derive(Debug)]
pub struct VoiceSession {
    pub id: String,
    /// Snapshot of the connection at start; the key never leaves this struct.
    pub connection: Connection,
    pub state: VoiceState,
    last_activity: Mutex<Instant>,
}

impl VoiceSession {
    /// Record activity so the idle deadline moves forward.
    pub fn touch(&self) {
        *self.last_activity.lock() = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_activity.lock().elapsed()
    }

    pub fn describe(&self) -> SessionDescription {
        SessionDescription {
            id: self.id.clone(),
            provider: self.connection.provider,
            model: self.connection.model.clone(),
            voice: self.connection.voice.clone(),
            state: self.state,
        }
    }
}

#[derive(Serialize, Debug)]
pub struct SessionDescription {
    pub id: String,
    pub provider: super::providers::Provider,
    pub model: String,
    pub voice: String,
    pub state: VoiceState,
}

/// Global voice session registry: one active session per profile, in-memory only.
/// The registry is process-wide and lives for the daemon's lifetime.
pub struct VoiceRegistry {
    sessions: Mutex<HashMap<String, Arc<VoiceSession>>>,
}

impl Default for VoiceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceRegistry {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Get the single global registry instance.
    pub fn instance() -> &'static Self {
        static INSTANCE: OnceLock<VoiceRegistry> = OnceLock::new();
        INSTANCE.get_or_init(VoiceRegistry::new)
    }

    /// Start a new voice session for the profile. Refuses when one is already
    /// active, when voice is disabled, or when the mode forbids it.
    pub fn start(
        &self,
        profile: &str,
        connection: Connection,
        voice_enabled: bool,
        read_only: bool,
        cityhall_mode: bool,
    ) -> Result<Arc<VoiceSession>, VoiceError> {
        if !voice_enabled {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceDisabled,
                "Voice sessions are off. Enable the voice setting first.",
            ));
        }
        if read_only {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceReadOnly,
                "Voice sessions cannot start in read-only mode.",
            ));
        }
        if cityhall_mode {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceCityhallMode,
                "Voice sessions are not available in CityHall mode.",
            ));
        }
        if matches!(connection.sign_in, super::providers::SignIn::None) {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceNotConfigured,
                "Voice is not set up. Add the provider API key first.",
            ));
        }

        let mut sessions = self.sessions.lock();
        if sessions.contains_key(profile) {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceBusy,
                "A voice session is already active for this profile.",
            ));
        }
        let session = Arc::new(VoiceSession {
            id: uuid::Uuid::new_v4().to_string(),
            connection,
            state: VoiceState::Connecting,
            last_activity: Mutex::new(Instant::now()),
        });
        sessions.insert(profile.to_string(), session.clone());
        // Log metadata only: no key, no audio, no transcript text.
        tracing::info!(target: "voice.session", "voice session started");
        Ok(session)
    }

    /// End a voice session, whether by user request, disconnect, or idle timeout.
    pub fn end(&self, profile: &str, id: &str) -> Result<(), VoiceError> {
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get(profile) {
            if session.id == id {
                sessions.remove(profile);
                tracing::info!(target: "voice.session", "voice session ended");
                return Ok(());
            }
        }
        Err(VoiceError::new(
            VoiceErrorCode::VoiceSessionNotFound,
            "No such voice session for this profile.",
        ))
    }

    /// Look up the active session for a profile.
    pub fn get(&self, profile: &str) -> Option<Arc<VoiceSession>> {
        self.sessions.lock().get(profile).cloned()
    }

    fn session_by_id(&self, id: &str) -> Option<Arc<VoiceSession>> {
        self.sessions.lock().values().find(|s| s.id == id).cloned()
    }

    /// End the session with this id under any profile name.
    pub fn end_by_id(&self, id: &str) -> bool {
        let mut sessions = self.sessions.lock();
        let profile = sessions
            .iter()
            .find_map(|(profile, session)| (session.id == id).then(|| profile.clone()));
        if let Some(profile) = profile {
            sessions.remove(&profile);
            tracing::info!(target: "voice.session", "voice session ended");
            true
        } else {
            false
        }
    }

    /// End every active session, for example when voice is turned off.
    pub fn end_all(&self) {
        let mut sessions = self.sessions.lock();
        if !sessions.is_empty() {
            sessions.clear();
            tracing::info!(target: "voice.session", "voice sessions ended");
        }
    }

    /// End the session when its client never connects or goes idle.
    pub fn spawn_idle_reaper(&'static self, id: String) {
        tokio::spawn(async move {
            loop {
                let Some(session) = self.session_by_id(&id) else {
                    return;
                };
                let idle_for = session.idle_for();
                if idle_for >= IDLE_TIMEOUT {
                    self.end_by_id(&id);
                    return;
                }
                tokio::time::sleep(IDLE_TIMEOUT - idle_for).await;
            }
        });
    }

    /// Move the active session to the profile's new name after a rename.
    pub fn rename_profile(&self, old_name: &str, new_name: &str) {
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.remove(old_name) {
            sessions.insert(new_name.to_string(), session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::voice::providers::{BackendConfig, SignIn};

    fn connection() -> Connection {
        Connection {
            provider: super::super::providers::Provider::GptLive,
            model: "gpt-live-1.2".to_string(),
            voice: "alloy".to_string(),
            backend: BackendConfig::default(),
            sign_in: SignIn::Key {
                key: "test-key".to_string(),
            },
        }
    }

    #[test]
    fn refuses_when_disabled() {
        let registry = VoiceRegistry::instance();
        let err = registry
            .start("p", connection(), false, false, false)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceDisabled);
    }

    #[test]
    fn refuses_read_only() {
        let registry = VoiceRegistry::instance();
        let err = registry
            .start("p", connection(), true, true, false)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceReadOnly);
    }

    #[test]
    fn refuses_cityhall_mode() {
        let registry = VoiceRegistry::instance();
        let err = registry
            .start("p", connection(), true, false, true)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceCityhallMode);
    }

    #[test]
    fn refuses_without_key() {
        let registry = VoiceRegistry::new();
        let mut connection = connection();
        connection.sign_in = SignIn::None;
        let err = registry
            .start("p", connection, true, false, false)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceNotConfigured);
    }

    #[test]
    fn one_session_per_profile() {
        let registry = VoiceRegistry::instance();
        let first = registry
            .start("p", connection(), true, false, false)
            .unwrap();
        let err = registry
            .start("p", connection(), true, false, false)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceBusy);
        // A different profile can still start one.
        registry
            .start("q", connection(), true, false, false)
            .unwrap();
        // End the first session, then a new one may start.
        registry.end("p", &first.id).unwrap();
        registry
            .start("p", connection(), true, false, false)
            .unwrap();
    }

    #[test]
    fn end_by_id_and_end_all_release_sessions() {
        let registry = VoiceRegistry::new();
        let first = registry
            .start("p", connection(), true, false, false)
            .unwrap();
        registry
            .start("q", connection(), true, false, false)
            .unwrap();
        assert!(registry.end_by_id(&first.id));
        assert!(registry.get("p").is_none());
        assert!(registry.get("q").is_some());
        assert!(!registry.end_by_id(&first.id));
        let err = registry.end("p", "missing").unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceSessionNotFound);
        registry.end_all();
        assert!(registry.get("q").is_none());
    }

    #[test]
    fn rename_preserves_the_active_session() {
        let registry = VoiceRegistry::new();
        let first = registry
            .start("p", connection(), true, false, false)
            .unwrap();
        registry.rename_profile("p", "q");
        assert!(registry.get("p").is_none());
        assert_eq!(registry.get("q").unwrap().id, first.id);
    }

    #[test]
    fn no_key_in_description() {
        let registry = VoiceRegistry::new();
        let session = registry
            .start("p", connection(), true, false, false)
            .unwrap();
        let described = serde_json::to_string(&session.describe()).unwrap();
        assert!(!described.contains("test-key"));
        assert!(!format!("{session:?}").contains("test-key"));
    }
}
