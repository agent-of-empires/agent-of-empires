//! Voice session registry and runtime: one active call per profile, in-memory only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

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
    stop: CancellationToken,
    attached: AtomicBool,
}

impl VoiceSession {
    /// Record activity so the idle deadline moves forward.
    pub fn touch(&self) {
        *self.last_activity.lock() = Instant::now();
    }

    /// Reserve the single client attachment for this call.
    pub fn try_attach(self: &Arc<Self>) -> Option<VoiceAttachment> {
        self.attached
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| VoiceAttachment {
                session: Arc::clone(self),
            })
    }

    /// Runs until the socket closes or the session is removed from the registry.
    pub fn stopped(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.stop.cancelled()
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

/// Holds the single attached client for a call; dropping it frees the slot.
pub struct VoiceAttachment {
    session: Arc<VoiceSession>,
}

impl VoiceAttachment {
    pub fn session(&self) -> &Arc<VoiceSession> {
        &self.session
    }
}

impl Drop for VoiceAttachment {
    fn drop(&mut self) {
        self.session.attached.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct RegistryState {
    sessions: HashMap<String, Arc<VoiceSession>>,
    generation: u64,
}

/// Global voice session registry: one active session per profile, in-memory only.
/// The registry is process-wide and lives for the daemon's lifetime.
pub struct VoiceRegistry {
    state: Mutex<RegistryState>,
}

impl Default for VoiceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceRegistry {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
        }
    }

    /// Snapshot of cleanup changes, taken before reading the voice settings.
    pub fn generation(&self) -> u64 {
        self.state.lock().generation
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
        generation: u64,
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

        let mut state = self.state.lock();
        if state.generation != generation {
            return Err(VoiceError::new(
                VoiceErrorCode::VoiceChanged,
                "The voice settings changed. Try again.",
            ));
        }
        if state.sessions.contains_key(profile) {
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
            stop: CancellationToken::new(),
            attached: AtomicBool::new(false),
        });
        state.sessions.insert(profile.to_string(), session.clone());
        // Log metadata only: no key, no audio, no transcript text.
        tracing::info!(target: "voice.session", "voice session started");
        Ok(session)
    }

    /// End a voice session, whether by user request, disconnect, or idle timeout.
    pub fn end(&self, profile: &str, id: &str) -> Result<(), VoiceError> {
        let mut state = self.state.lock();
        if let Some(session) = state.sessions.get(profile) {
            if session.id == id {
                let session = state.sessions.remove(profile).expect("checked present");
                session.stop.cancel();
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
        self.state.lock().sessions.get(profile).cloned()
    }

    /// End the session with this id under any profile name.
    pub fn end_by_id(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        let profile = state
            .sessions
            .iter()
            .find_map(|(profile, session)| (session.id == id).then(|| profile.clone()));
        if let Some(profile) = profile {
            let session = state.sessions.remove(&profile).expect("checked present");
            session.stop.cancel();
            tracing::info!(target: "voice.session", "voice session ended");
            true
        } else {
            false
        }
    }

    /// End every active session, for example when voice is turned off.
    pub fn end_all(&self) {
        let mut state = self.state.lock();
        state.generation = state.generation.wrapping_add(1);
        if !state.sessions.is_empty() {
            for session in state.sessions.values() {
                session.stop.cancel();
            }
            state.sessions.clear();
            tracing::info!(target: "voice.session", "voice sessions ended");
        }
    }

    fn reaper_state(&self, id: &str) -> Option<(Duration, CancellationToken)> {
        let state = self.state.lock();
        let session = state.sessions.values().find(|s| s.id == id)?;
        Some((
            IDLE_TIMEOUT.saturating_sub(session.idle_for()),
            session.stop.clone(),
        ))
    }

    /// End the session when its client never connects or goes idle.
    pub fn spawn_idle_reaper(&'static self, id: String) {
        tokio::spawn(async move {
            loop {
                let Some((remaining, stop)) = self.reaper_state(&id) else {
                    return;
                };
                if remaining.is_zero() {
                    self.end_by_id(&id);
                    return;
                }
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(remaining) => {}
                }
            }
        });
    }

    /// Move the active session to the profile's new name after a rename.
    pub fn rename_profile(&self, old_name: &str, new_name: &str) {
        let mut state = self.state.lock();
        if let Some(session) = state.sessions.remove(old_name) {
            state.sessions.insert(new_name.to_string(), session);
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

    fn start(
        registry: &VoiceRegistry,
        profile: &str,
        connection: Connection,
        enabled: bool,
        read_only: bool,
        cityhall: bool,
    ) -> Result<Arc<VoiceSession>, VoiceError> {
        let generation = registry.generation();
        registry.start(
            profile, connection, enabled, read_only, cityhall, generation,
        )
    }

    #[test]
    fn refuses_when_disabled() {
        let registry = VoiceRegistry::instance();
        let err = start(registry, "p", connection(), false, false, false).unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceDisabled);
    }

    #[test]
    fn refuses_read_only() {
        let registry = VoiceRegistry::instance();
        let err = start(registry, "p", connection(), true, true, false).unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceReadOnly);
    }

    #[test]
    fn refuses_cityhall_mode() {
        let registry = VoiceRegistry::instance();
        let err = start(registry, "p", connection(), true, false, true).unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceCityhallMode);
    }

    #[test]
    fn refuses_without_key() {
        let registry = VoiceRegistry::new();
        let mut connection = connection();
        connection.sign_in = SignIn::None;
        let err = start(&registry, "p", connection, true, false, false).unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceNotConfigured);
    }

    #[test]
    fn one_session_per_profile() {
        let registry = VoiceRegistry::instance();
        let first = start(registry, "p", connection(), true, false, false).unwrap();
        let err = start(registry, "p", connection(), true, false, false).unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceBusy);
        // A different profile can still start one.
        start(registry, "q", connection(), true, false, false).unwrap();
        // End the first session, then a new one may start.
        registry.end("p", &first.id).unwrap();
        start(registry, "p", connection(), true, false, false).unwrap();
    }

    #[test]
    fn end_by_id_and_end_all_release_sessions() {
        let registry = VoiceRegistry::new();
        let first = start(&registry, "p", connection(), true, false, false).unwrap();
        start(&registry, "q", connection(), true, false, false).unwrap();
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
        let first = start(&registry, "p", connection(), true, false, false).unwrap();
        registry.rename_profile("p", "q");
        assert!(registry.get("p").is_none());
        assert_eq!(registry.get("q").unwrap().id, first.id);
    }

    #[test]
    fn no_key_in_description() {
        let registry = VoiceRegistry::new();
        let session = start(&registry, "p", connection(), true, false, false).unwrap();
        let described = serde_json::to_string(&session.describe()).unwrap();
        assert!(!described.contains("test-key"));
        assert!(!format!("{session:?}").contains("test-key"));
    }

    #[test]
    fn removal_signals_the_session_to_stop() {
        let registry = VoiceRegistry::new();
        let session = start(&registry, "p", connection(), true, false, false).unwrap();
        let stop = session.stop.clone();
        registry.end("p", &session.id).unwrap();
        assert!(stop.is_cancelled());
    }

    #[test]
    fn end_all_invalidates_a_stale_generation_even_when_empty() {
        let registry = VoiceRegistry::new();
        let generation = registry.generation();
        registry.end_all();
        assert_ne!(registry.generation(), generation);
        let err = registry
            .start("p", connection(), true, false, false, generation)
            .unwrap_err();
        assert_eq!(err.code, VoiceErrorCode::VoiceChanged);
    }

    #[test]
    fn only_one_attachment_is_allowed_and_releases_on_drop() {
        let registry = VoiceRegistry::new();
        let session = start(&registry, "p", connection(), true, false, false).unwrap();
        let first = session.try_attach().unwrap();
        assert!(session.try_attach().is_none());
        drop(first);
        assert!(session.try_attach().is_some());
    }
}
