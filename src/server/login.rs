//! Passphrase-based login as a second authentication factor.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, State};
use axum::http::{header, request::Parts, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::device_code::{Collect, DeviceCodes, NewCode};
use super::secure_store::{check_path_security, write_private};
use super::AppState;
pub(crate) use crate::util::binding_secret::decode_binding_secret;
use crate::util::binding_secret::BINDING_SECRET_BYTES;
use crate::util::{now_ms, system_time_to_ms};

/// Session lifetime (sliding window).
pub(crate) const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The longest wait between two removals of expired sessions and page tickets.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

/// Step-up elevation window.
const ELEVATION_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// Maximum concurrent login sessions before evicting the oldest.
const MAX_SESSIONS: usize = 50;

pub const MIN_PASSPHRASE_LENGTH: usize = 8;

/// Filename for the persisted login-session store under the app dir.
const SESSIONS_FILE: &str = "login_sessions.toml";

/// How long a plugin page ticket lets its frame load. A session's is reusable until then, so a
/// reload or a second tab within the window still loads.
const PAGE_TICKET_LIFETIME: Duration = Duration::from_secs(60);

/// Schema version stamped into the persisted store.
const SESSIONS_SCHEMA_VERSION: u32 = 1;

/// The sliding window refreshes `expires_at` on every authenticated request, but rewriting
/// the store on every request is unacceptable write amplification.
const REFRESH_PERSIST_THRESHOLD: Duration = Duration::from_secs(24 * 60 * 60);

struct LoginSession {
    expires_at: Instant,
    /// SHA-256 hash of the client-presented device binding secret.
    binding_hash: [u8; 32],
    /// Step-up elevation deadline.
    elevated_until: Option<Instant>,
    /// Per-session failed elevation attempts since the last reset.
    elevation_failures: u32,
    /// Lockout deadline that gates further `/api/login/elevate` attempts for this session.
    elevation_locked_until: Option<Instant>,
    /// Wall-clock creation time, for the connected-devices view.
    created_at: SystemTime,
    /// Client IP at creation, display-only telemetry for the devices view.
    created_ip: String,
    /// User-agent string captured at login, for a friendly device
    /// label in the devices view. Display-only.
    user_agent: String,
    /// Deadline value at the last time this session was persisted to disk.
    last_persisted_expires_at: Instant,
    sockets: OpenSockets,
}

/// Stops the open sockets of a login when its session goes, however it is removed.
#[derive(Default)]
struct OpenSockets(Option<CancellationToken>);

impl Drop for OpenSockets {
    fn drop(&mut self) {
        if let Some(stop) = &self.0 {
            stop.cancel();
        }
    }
}

/// When a WebSocket must close: the Daemon stops, or the login that opened it ends.
pub struct SocketStop(pub CancellationToken);

impl FromRequestParts<Arc<AppState>> for SocketStop {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let login = parts
            .extensions
            .get::<super::auth::AuthenticatedBrowserSession>();
        Ok(Self(match login {
            Some(login) => {
                let manager = &state.login_manager;
                manager.socket_stop(&login.0, &state.shutdown).await
            }
            None => state.shutdown.clone(),
        }))
    }
}

impl SocketStop {
    /// Runs `connection` until this stop, checked before each poll of `connection`. A poll already
    /// running when the stop comes can still send what it has ready.
    pub async fn run<F: std::future::Future>(self, connection: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            _ = self.0.cancelled() => None,
            output = connection => Some(output),
        }
    }
}

impl LoginSession {
    fn new(binding_secret_bytes: &[u8], created_ip: &str, user_agent: &str) -> Self {
        let expires_at = Instant::now() + SESSION_LIFETIME;
        Self {
            expires_at,
            binding_hash: hash_binding_secret(binding_secret_bytes),
            elevated_until: None,
            elevation_failures: 0,
            elevation_locked_until: None,
            created_at: SystemTime::now(),
            created_ip: created_ip.to_string(),
            user_agent: user_agent.to_string(),
            last_persisted_expires_at: expires_at,
            sockets: OpenSockets::default(),
        }
    }
}

/// A frame load cannot send the device-binding header or the token, so a signed-in request
/// mints this to stand in for it on one plugin page route.
struct PageTicket {
    /// `None` for a token holder, whose ticket rides the frame's address and works once.
    session_id: Option<String>,
    plugin_id: String,
    page_id: String,
    expires_at: Instant,
}

/// Threshold for the per-session elevation rate limiter.
const MAX_ELEVATION_FAILURES: u32 = 3;
const ELEVATION_LOCKOUT: Duration = Duration::from_secs(15 * 60);

/// Manages passphrase verification and login session lifecycle.
pub struct LoginManager {
    passphrase_hash: Option<String>,
    sessions: Arc<RwLock<HashMap<String, LoginSession>>>,
    /// Keyed by the SHA-256 of the ticket value; never persisted.
    page_tickets: RwLock<HashMap<[u8; 32], PageTicket>>,
    pub(super) device_codes: DeviceCodes,
    /// Path to the on-disk session store, when persistence is enabled and an app dir is
    /// available.
    sessions_path: Option<Arc<Mutex<PathBuf>>>,
    /// The session store could not be read and still stands, so what it holds is unknown.
    store_unread: AtomicBool,
}

/// Argon2 hash of a passphrase with a fresh random salt.
pub(super) fn hash_passphrase(passphrase: &str) -> String {
    use argon2::{Argon2, PasswordHasher};

    Argon2::default()
        .hash_password(passphrase.as_bytes())
        .expect("argon2 hashing must not fail")
        .to_string()
}

/// Verify a passphrase against a stored argon2 PHC hash string.
pub(super) fn argon2_verify(passphrase: &str, hash: &str) -> bool {
    use argon2::{Argon2, PasswordVerifier};

    Argon2::default()
        .verify_password(passphrase.as_bytes(), hash)
        .is_ok()
}

impl LoginManager {
    /// Create a new login manager without persistence.
    pub fn new(passphrase: Option<&str>) -> Self {
        Self {
            passphrase_hash: passphrase.map(hash_passphrase),
            sessions: Arc::default(),
            page_tickets: RwLock::new(HashMap::new()),
            device_codes: DeviceCodes::default(),
            sessions_path: None,
            store_unread: AtomicBool::new(false),
        }
    }

    /// Create a login manager that persists sessions under `app_dir`, rehydrating any
    /// previously stored sessions whose passphrase still matches and whose sliding window
    /// has not lapsed. Without a passphrase the store is neither read nor written, so a
    /// passphrase-less Daemon run in between does not sign every device out.
    pub fn with_persistence(passphrase: Option<&str>, app_dir: &Path) -> Self {
        let Some(passphrase) = passphrase else {
            return Self::new(None);
        };
        let passphrase_hash = Some(hash_passphrase(passphrase));
        let sessions_path = app_dir.join(SESSIONS_FILE);

        let (sessions, store_unread) = match load_sessions(&sessions_path, passphrase) {
            Ok(map) => (map, false),
            Err(e) => {
                tracing::warn!(
                    target: "auth.passphrase",
                    error = %e,
                    "could not load persisted login sessions; starting empty"
                );
                (HashMap::new(), true)
            }
        };

        // Rewrite the store once at startup so the passphrase hash is refreshed (rotates
        // the salt) and any dropped/expired entries are pruned on disk. An unread store stays
        // until a sign-in replaces it, as a later start may read it.
        if !store_unread {
            let snapshot = build_persisted(&passphrase_hash, &sessions);
            write_sessions(&sessions_path, &snapshot);
        }

        Self {
            passphrase_hash,
            sessions: Arc::new(RwLock::new(sessions)),
            page_tickets: RwLock::new(HashMap::new()),
            device_codes: DeviceCodes::default(),
            sessions_path: Some(Arc::new(Mutex::new(sessions_path))),
            store_unread: AtomicBool::new(store_unread),
        }
    }

    /// Whether passphrase login is enabled.
    pub fn is_enabled(&self) -> bool {
        self.passphrase_hash.is_some()
    }

    /// Verify a passphrase against the stored hash.
    pub fn verify_passphrase(&self, input: &str) -> bool {
        match self.passphrase_hash {
            Some(ref hash) => argon2_verify(input, hash),
            None => false,
        }
    }

    /// Create a new login session bound to a device.
    pub async fn create_session(
        &self,
        binding_secret_bytes: &[u8],
        created_ip: &str,
        user_agent: &str,
    ) -> String {
        let session_id = super::generate_token();
        let session = LoginSession::new(binding_secret_bytes, created_ip, user_agent);
        {
            let mut sessions = self.sessions.write().await;
            self.add_session(&mut sessions, &session_id, session);
        }
        self.persist().await;
        session_id
    }

    /// Adds a session; at capacity, the oldest makes room and its one-time codes end.
    fn add_session(
        &self,
        sessions: &mut HashMap<String, LoginSession>,
        id: &str,
        session: LoginSession,
    ) {
        if sessions.len() >= MAX_SESSIONS {
            if let Some(oldest_id) = sessions
                .iter()
                .min_by_key(|(_, s)| s.expires_at)
                .map(|(id, _)| id.clone())
            {
                sessions.remove(&oldest_id);
                self.device_codes.close_for_session(&oldest_id);
            }
        }
        sessions.insert(id.to_string(), session);
    }

    /// Makes a one-time code, unless `owner` has signed out since its request was let in.
    pub(super) async fn start_device_code(&self, owner: Option<&str>) -> Option<NewCode> {
        // Signing out ends a session's codes under this lock, so none can slip in after it.
        let sessions = self.sessions.read().await;
        let signed_out = owner.is_some_and(|id| !sessions.contains_key(id));
        (!signed_out).then(|| self.device_codes.start(owner, Instant::now()))
    }

    /// Signs in the browser that claimed `code`, once it is allowed. The code and the session change
    /// under one lock, so neither knows of a login that the other does not. The caller announces a
    /// first one and persists; nothing here awaits after the change, so a dropped request can't skip it.
    pub(super) async fn sign_in_device(
        &self,
        code: &str,
        binding_secret_bytes: &[u8],
        ip: std::net::IpAddr,
        user_agent: &str,
    ) -> Collect {
        let mut sessions = self.sessions.write().await;
        let answer = self
            .device_codes
            .collect(code, binding_secret_bytes, Instant::now());
        if let Collect::SignedIn { login, first: true } = &answer {
            let session = LoginSession::new(binding_secret_bytes, &ip.to_string(), user_agent);
            self.add_session(&mut sessions, login, session);
        }
        answer
    }

    /// Validate a session.
    pub async fn validate_session(&self, session_id: &str, presented_binding: &[u8]) -> bool {
        if session_id.is_empty() || presented_binding.len() != BINDING_SECRET_BYTES {
            return false;
        }

        let presented_hash = hash_binding_secret(presented_binding);

        // `needs_persist` is set under the lock, acted on after release.
        let mut needs_persist = false;
        // `Some(deadline)` when this validation refreshed the sliding window far enough to
        // re-persist.
        let mut refreshed_deadline: Option<Instant> = None;
        let valid = {
            let mut sessions = self.sessions.write().await;
            let Some(session) = sessions.get_mut(session_id) else {
                return false;
            };

            if Instant::now() > session.expires_at {
                sessions.remove(session_id);
                needs_persist = true;
                false
            } else if session.binding_hash.ct_eq(&presented_hash).unwrap_u8() == 0 {
                // Constant-time compare.
                false
            } else {
                // Sliding window: extend expiry on each valid access.
                let new_expiry = Instant::now() + SESSION_LIFETIME;
                session.expires_at = new_expiry;
                if new_expiry.saturating_duration_since(session.last_persisted_expires_at)
                    > REFRESH_PERSIST_THRESHOLD
                {
                    needs_persist = true;
                    refreshed_deadline = Some(new_expiry);
                }
                true
            }
        };

        if needs_persist && self.persist().await {
            if let Some(deadline) = refreshed_deadline {
                if let Some(session) = self.sessions.write().await.get_mut(session_id) {
                    session.last_persisted_expires_at = deadline;
                }
            }
        }
        valid
    }

    /// Mint a ticket that lets `session_id`, or a token holder, load one plugin page frame.
    pub async fn mint_page_ticket(
        &self,
        session_id: Option<&str>,
        plugin_id: &str,
        page_id: &str,
    ) -> String {
        let ticket = super::generate_token();
        self.page_tickets.write().await.insert(
            Sha256::digest(ticket.as_bytes()).into(),
            PageTicket {
                session_id: session_id.map(str::to_string),
                plugin_id: plugin_id.to_string(),
                page_id: page_id.to_string(),
                expires_at: Instant::now() + PAGE_TICKET_LIFETIME,
            },
        );
        ticket
    }

    /// Whether `ticket` was minted by the still-live `session_id` for this exact page.
    /// Does not slide the session window.
    pub async fn page_ticket_valid(
        &self,
        ticket: &str,
        session_id: &str,
        plugin_id: &str,
        page_id: &str,
    ) -> bool {
        let key: [u8; 32] = Sha256::digest(ticket.as_bytes()).into();
        let now = Instant::now();
        let matches = self.page_tickets.read().await.get(&key).is_some_and(|t| {
            now < t.expires_at
                && t.session_id.as_deref() == Some(session_id)
                && t.plugin_id == plugin_id
                && t.page_id == page_id
        });
        matches && self.session_live(session_id).await
    }

    /// Spends a token holder's `ticket`; true when it was minted for this exact page.
    pub async fn redeem_page_ticket(&self, ticket: &str, plugin_id: &str, page_id: &str) -> bool {
        let key: [u8; 32] = Sha256::digest(ticket.as_bytes()).into();
        let spent = self.page_tickets.write().await.remove(&key);
        spent.is_some_and(|t| {
            Instant::now() < t.expires_at
                && t.session_id.is_none()
                && t.plugin_id == plugin_id
                && t.page_id == page_id
        })
    }

    /// Whether `session_id` names an unexpired session, without checking its device binding.
    pub async fn session_live(&self, session_id: &str) -> bool {
        self.sessions
            .read()
            .await
            .get(session_id)
            .is_some_and(|s| Instant::now() < s.expires_at)
    }

    /// [`Self::session_live`] for what a push subscription stores of its login.
    pub(super) async fn binding_live(&self, binding: &str) -> bool {
        let sessions = self.sessions.read().await;
        let now = Instant::now();
        sessions
            .iter()
            .any(|(id, s)| now < s.expires_at && super::push::login_binding(id) == binding)
    }

    /// Whether a session missing here has ended for certain.
    pub(super) fn knows_every_login(&self) -> bool {
        !self.store_unread.load(Ordering::Relaxed)
    }

    /// Cancelled with `shutdown` and when `session_id` ends, so at once if it already has.
    async fn socket_stop(
        &self,
        session_id: &str,
        shutdown: &CancellationToken,
    ) -> CancellationToken {
        match self.sessions.write().await.get_mut(session_id) {
            Some(session) => session
                .sockets
                .0
                .get_or_insert_with(|| shutdown.child_token())
                .child_token(),
            None => {
                let ended = CancellationToken::new();
                ended.cancel();
                ended
            }
        }
    }

    /// Mark a session as elevated (passphrase confirmed) for `ELEVATION_LIFETIME`.
    pub async fn elevate_session(&self, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        {
            let mut sessions = self.sessions.write().await;
            let Some(session) = sessions.get_mut(session_id) else {
                return false;
            };
            if Instant::now() > session.expires_at {
                return false;
            }
            session.elevated_until = Some(Instant::now() + ELEVATION_LIFETIME);
            session.elevation_failures = 0;
            session.elevation_locked_until = None;
        }
        // Persist the cleared lockout counters; `elevated_until` itself
        // is intentionally never written. See #1235.
        self.persist().await;
        true
    }

    /// Whether the session's elevation endpoint is locked out.
    pub async fn elevation_lockout_remaining(&self, session_id: &str) -> Option<u64> {
        if session_id.is_empty() {
            return None;
        }
        let sessions = self.sessions.read().await;
        let session = sessions.get(session_id)?;
        let locked_until = session.elevation_locked_until?;
        let now = Instant::now();
        if now >= locked_until {
            return None;
        }
        Some(locked_until.saturating_duration_since(now).as_secs().max(1))
    }

    /// Record a failed passphrase entry on `/api/login/elevate` for this session.
    pub async fn record_elevation_failure(&self, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let mut armed = false;
        let changed = {
            let mut sessions = self.sessions.write().await;
            let Some(session) = sessions.get_mut(session_id) else {
                return false;
            };
            let now = Instant::now();
            // Existing lockout still in force: ignore the attempt.
            if let Some(deadline) = session.elevation_locked_until {
                if now < deadline {
                    return false;
                }
                session.elevation_failures = 0;
                session.elevation_locked_until = None;
            }
            session.elevation_failures = session.elevation_failures.saturating_add(1);
            if session.elevation_failures >= MAX_ELEVATION_FAILURES {
                session.elevation_locked_until = Some(now + ELEVATION_LOCKOUT);
                tracing::warn!(
                    target: "auth.passphrase",
                    failures = session.elevation_failures,
                    lockout_secs = ELEVATION_LOCKOUT.as_secs(),
                    "session elevation lockout armed after threshold"
                );
                armed = true;
            }
            true
        };
        // Persist the updated lockout counters so a restart cannot reset
        // an attacker's failure budget. See #1235.
        if changed {
            self.persist().await;
        }
        armed
    }

    /// Read elevation state.
    pub async fn elevation_state(&self, session_id: &str) -> (bool, Option<u64>) {
        if session_id.is_empty() {
            return (false, None);
        }
        let sessions = self.sessions.read().await;
        let Some(session) = sessions.get(session_id) else {
            return (false, None);
        };
        let now = Instant::now();
        if now > session.expires_at {
            return (false, None);
        }
        let Some(deadline) = session.elevated_until else {
            return (false, None);
        };
        if now > deadline {
            return (false, None);
        }
        let remaining = deadline.saturating_duration_since(now).as_secs();
        (true, Some(remaining))
    }

    /// Whether the session is currently elevated.
    pub async fn is_elevated(&self, session_id: &str) -> bool {
        self.elevation_state(session_id).await.0
    }

    /// Invalidate a session (logout).
    pub async fn invalidate_session(&self, session_id: &str) {
        self.revoke_session(session_id).await;
    }

    /// Revoke a single session by id from the connected-devices view.
    pub async fn revoke_session(&self, session_id: &str) -> bool {
        let removed = {
            let mut sessions = self.sessions.write().await;
            self.device_codes.close_for_session(session_id);
            sessions.remove(session_id).is_some()
        };
        if removed {
            self.persist().await;
        }
        removed
    }

    /// Sign out every device, returning the ids it cleared.
    pub async fn logout_all(&self) -> Vec<String> {
        let cleared = {
            let mut sessions = self.sessions.write().await;
            self.device_codes.close_all();
            let cleared: Vec<String> = sessions.keys().cloned().collect();
            sessions.clear();
            cleared
        };
        self.persist().await;
        cleared
    }

    /// Snapshot of the current sessions for the connected-devices view.
    pub async fn device_snapshot(&self, current_session_id: Option<&str>) -> Vec<DeviceSession> {
        let sessions = self.sessions.read().await;
        let now_inst = Instant::now();
        let now_sys = SystemTime::now();
        let mut out: Vec<DeviceSession> = sessions
            .iter()
            .map(|(id, s)| {
                // last_seen = now - (time remaining until the deadline minus the full
                // lifetime).
                let remaining = s.expires_at.saturating_duration_since(now_inst);
                let since_last_seen = SESSION_LIFETIME.saturating_sub(remaining);
                let last_seen = now_sys.checked_sub(since_last_seen).unwrap_or(now_sys);
                DeviceSession {
                    session_id: id.clone(),
                    user_agent: s.user_agent.clone(),
                    created_ip: s.created_ip.clone(),
                    created_at: crate::time::Timestamp::from(s.created_at),
                    last_seen: crate::time::Timestamp::from(last_seen),
                    current: current_session_id == Some(id.as_str()),
                }
            })
            .collect();
        // Newest sign-in first for a stable, predictable ordering.
        out.sort_by_key(|d| std::cmp::Reverse(d.created_at));
        out
    }

    /// Remove expired sessions. Returns when to call it again: a session ends on time, as its
    /// open sockets do. So this does not wait for a save; loading the store drops expired ones.
    pub async fn cleanup_expired(&self) -> Instant {
        let next = {
            let mut sessions = self.sessions.write().await;
            let now = Instant::now();
            sessions.retain(|_, s| now < s.expires_at);
            sessions
                .values()
                .map(|s| s.expires_at)
                .fold(now + CLEANUP_INTERVAL, Instant::min)
        };
        self.page_tickets
            .write()
            .await
            .retain(|_, t| Instant::now() < t.expires_at);
        next
    }

    /// Persist the current sessions to disk when persistence is enabled.
    pub(super) async fn persist(&self) -> bool {
        let Some(path) = self.sessions_path.clone() else {
            return true;
        };
        let (passphrase_hash, sessions) = (self.passphrase_hash.clone(), self.sessions.clone());
        let written = tokio::task::spawn_blocking(move || {
            // Before the sessions are read, so an older list never lands on a newer one.
            let path = path.lock().unwrap_or_else(PoisonError::into_inner);
            let snapshot = {
                let sessions = sessions.blocking_read();
                build_persisted(&passphrase_hash, &sessions)
            };
            write_sessions(&path, &snapshot)
        })
        .await
        .unwrap_or(false);
        if written {
            self.store_unread.store(false, Ordering::Relaxed);
        }
        written
    }

    /// Spawn periodic cleanup.
    /// Exits cleanly on shutdown so `aoe serve --stop` drains within one
    /// tick instead of waiting for the 5 s force exit safety net.
    pub fn spawn_cleanup_task(self: &Arc<Self>, shutdown: CancellationToken) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let next = manager.cleanup_expired().await;
                tokio::select! {
                    _ = tokio::time::sleep_until(next.into()) => {}
                    _ = shutdown.cancelled() => break,
                }
            }
        });
    }
}

/// Hash a device binding secret with SHA-256.
fn hash_binding_secret(secret: &[u8]) -> [u8; 32] {
    Sha256::digest(secret).into()
}

// ── Persistence ──────────────────────────────────────────────────────────────

/// A login session as surfaced to the connected-devices view.
#[derive(Clone, Serialize)]
pub struct DeviceSession {
    pub session_id: String,
    pub user_agent: String,
    pub created_ip: String,
    pub created_at: crate::time::Timestamp,
    pub last_seen: crate::time::Timestamp,
    /// True for the session making the request, so the UI can label
    /// "this device" and guard self-revocation.
    pub current: bool,
}

/// On-disk shape of `login_sessions.toml`. `passphrase_hash` is the argon2 PHC string of
/// the passphrase in force when the file was last written; on load it gates whether the
/// sessions are rehydrated (same passphrase) or dropped (changed).
#[derive(Serialize, Deserialize)]
struct PersistedFile {
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passphrase_hash: Option<String>,
    #[serde(default)]
    sessions: Vec<PersistedSession>,
}

#[derive(Serialize, Deserialize)]
struct PersistedSession {
    id: String,
    /// base64url (no pad) of the 32-byte SHA-256 binding hash.
    binding_hash: String,
    /// Sliding-window deadline as Unix epoch milliseconds (wall clock,
    /// since `Instant` is process-local and cannot be persisted).
    expires_at_ms: u64,
    created_at_ms: u64,
    #[serde(default)]
    created_ip: String,
    #[serde(default)]
    user_agent: String,
    #[serde(default)]
    elevation_failures: u32,
    /// Lockout deadline as Unix epoch milliseconds; 0 means no lockout.
    #[serde(default)]
    elevation_locked_until_ms: u64,
}

/// Convert an in-memory `Instant` deadline to a wall-clock epoch-ms value for persistence.
fn instant_deadline_to_ms(deadline: Instant, now_inst: Instant, now_ms_val: u64) -> u64 {
    let remaining = deadline.saturating_duration_since(now_inst);
    if remaining.is_zero() {
        0
    } else {
        now_ms_val.saturating_add(remaining.as_millis() as u64)
    }
}

/// Build the on-disk representation from the live session map.
fn build_persisted(
    passphrase_hash: &Option<String>,
    sessions: &HashMap<String, LoginSession>,
) -> PersistedFile {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let now_inst = Instant::now();
    let now = now_ms();
    let persisted = sessions
        .iter()
        .map(|(id, s)| PersistedSession {
            id: id.clone(),
            binding_hash: URL_SAFE_NO_PAD.encode(s.binding_hash),
            expires_at_ms: instant_deadline_to_ms(s.expires_at, now_inst, now),
            created_at_ms: system_time_to_ms(s.created_at),
            created_ip: s.created_ip.clone(),
            user_agent: s.user_agent.clone(),
            elevation_failures: s.elevation_failures,
            elevation_locked_until_ms: s
                .elevation_locked_until
                .map(|d| instant_deadline_to_ms(d, now_inst, now))
                .unwrap_or(0),
        })
        .collect();

    PersistedFile {
        schema_version: SESSIONS_SCHEMA_VERSION,
        passphrase_hash: passphrase_hash.clone(),
        sessions: persisted,
    }
}

/// Atomically write the session store, owner-only (0600).
fn write_sessions(path: &Path, file: &PersistedFile) -> bool {
    let toml = match toml::to_string(file) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "auth.passphrase", error = %e, "serialize login sessions");
            return false;
        }
    };
    if let Err(e) = write_private(path, toml.as_bytes()) {
        tracing::warn!(target: "auth.passphrase", error = %e, "write login sessions");
        return false;
    }
    true
}

pub(crate) fn check_preserved_sessions(
    app_dir: &Path,
    passphrase: Option<&str>,
) -> anyhow::Result<()> {
    let Some(passphrase) = passphrase else {
        return Ok(());
    };
    let path = app_dir.join(SESSIONS_FILE);
    check_path_security(&path)?;
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let store: PersistedFile = toml::from_str(&raw)?;
    let now = now_ms();
    anyhow::ensure!(
        store
            .sessions
            .iter()
            .all(|session| session.expires_at_ms <= now)
            || store
                .passphrase_hash
                .as_deref()
                .is_some_and(|hash| argon2_verify(passphrase, hash)),
        "Stop and start the Daemon explicitly to change the passphrase protecting saved logins"
    );
    Ok(())
}

/// Load and rehydrate persisted sessions.
fn load_sessions(path: &Path, passphrase: &str) -> anyhow::Result<HashMap<String, LoginSession>> {
    use anyhow::Context;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    check_path_security(path)?;

    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e).context("read login sessions file"),
    };
    let file: PersistedFile = toml::from_str(&raw).context("parse login sessions file")?;

    if file.schema_version != SESSIONS_SCHEMA_VERSION {
        tracing::info!(
            target: "auth.passphrase",
            found = file.schema_version,
            expected = SESSIONS_SCHEMA_VERSION,
            "login sessions schema mismatch; dropping persisted sessions"
        );
        return Ok(HashMap::new());
    }

    // Drop everything if the passphrase changed since the file was
    // written (or the file carries no hash to verify against).
    match file.passphrase_hash.as_deref() {
        Some(hash) if argon2_verify(passphrase, hash) => {}
        _ => {
            let n = file.sessions.len();
            if n > 0 {
                tracing::info!(
                    target: "auth.passphrase",
                    dropped = n,
                    "passphrase changed since last run; persisted sessions invalidated"
                );
            }
            return Ok(HashMap::new());
        }
    }

    let now_inst = Instant::now();
    let now = now_ms();
    let lifetime_ms = SESSION_LIFETIME.as_millis() as u64;

    let mut out = HashMap::new();
    for ps in file.sessions {
        // Drop already-expired entries; clamp future deadlines back to
        // the lifetime ceiling (clock skew or tampering).
        if ps.expires_at_ms <= now {
            continue;
        }
        let remaining_ms = (ps.expires_at_ms - now).min(lifetime_ms);
        let expires_at = now_inst + Duration::from_millis(remaining_ms);

        let Ok(binding_vec) = URL_SAFE_NO_PAD.decode(ps.binding_hash.as_bytes()) else {
            continue;
        };
        let Ok(binding_hash) = <[u8; 32]>::try_from(binding_vec.as_slice()) else {
            continue;
        };

        let created_at = UNIX_EPOCH
            .checked_add(Duration::from_millis(ps.created_at_ms))
            .unwrap_or_else(SystemTime::now);

        let elevation_locked_until = if ps.elevation_locked_until_ms > now {
            let rem =
                (ps.elevation_locked_until_ms - now).min(ELEVATION_LOCKOUT.as_millis() as u64);
            Some(now_inst + Duration::from_millis(rem))
        } else {
            None
        };

        out.insert(
            ps.id,
            LoginSession {
                expires_at,
                binding_hash,
                // Never persisted: a restart drops elevation.
                elevated_until: None,
                elevation_failures: ps.elevation_failures,
                elevation_locked_until,
                created_at,
                created_ip: ps.created_ip,
                user_agent: ps.user_agent,
                last_persisted_expires_at: expires_at,
                sockets: OpenSockets::default(),
            },
        );
    }
    Ok(out)
}

pub fn short_passphrase_length(passphrase: &str) -> Option<usize> {
    let length = passphrase.chars().count();
    (length < MIN_PASSPHRASE_LENGTH).then_some(length)
}

/// Check if passphrase meets minimum length. Returns a warning message if not.
pub fn check_passphrase_strength(passphrase: &str) -> Option<String> {
    short_passphrase_length(passphrase).map(|length| {
        format!(
            "WARNING: Passphrase is only {length} characters. \
             Consider using at least {MIN_PASSPHRASE_LENGTH} characters for better security."
        )
    })
}

// ── Handlers ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct LoginRequest {
    passphrase: String,
    /// Base64url encoding of 32 random bytes the client persists in `localStorage`.
    device_binding_secret: String,
}

/// Create a device-bound login session and build the success response (cookie and
/// new-login push). Shared by the passphrase and passkeys.
pub(super) async fn issue_session(
    state: &Arc<AppState>,
    binding_bytes: &[u8],
    client_ip: std::net::IpAddr,
    headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    let user_agent = user_agent(headers);
    let session_id = state
        .login_manager
        .create_session(binding_bytes, &client_ip.to_string(), user_agent)
        .await;
    announce_login(state, user_agent);
    login_response(state, &session_id)
}

/// Display-only, for the connected-devices label and the new-login push.
pub(super) fn user_agent(headers: &axum::http::HeaderMap) -> &str {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
}

/// Fire-and-forget push to every existing subscriber.
pub(super) fn announce_login(state: &Arc<AppState>, user_agent: &str) {
    let (state, user_agent) = (state.clone(), user_agent.to_string());
    tokio::spawn(async move {
        trigger_new_login_push(&state, &user_agent).await;
    });
}

/// The answer that signs a browser in as `session_id`.
pub(super) fn login_response(state: &AppState, session_id: &str) -> axum::response::Response {
    let cookie = build_login_cookie(session_id, state.behind_tunnel);
    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        cookie.parse().expect("cookie format must be valid"),
    );
    response
}

/// POST /api/login
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    peer: super::peer::ConnectionPeer,
    headers: axum::http::HeaderMap,
    login_body: Result<Json<LoginRequest>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    let super::peer::ConnectionPeer::Tcp(addr) = peer else {
        return (
            StatusCode::CONFLICT,
            "Local owner authentication does not use browser login",
        )
            .into_response();
    };
    let client_ip = state.ingress(addr, &headers).client_ip;

    if !state.login_manager.is_enabled() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "not_found",
                "message": "Login is not enabled"
            })),
        )
            .into_response();
    }

    // Rate limit check
    if let Some(remaining) = state
        .rate_limiter
        .check_locked(client_ip, super::rate_limit::AuthBudget::Passphrase)
        .await
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", remaining.to_string())],
            Json(serde_json::json!({
                "error": "rate_limited",
                "message": format!("Too many failed attempts. Try again in {} seconds.", remaining)
            })),
        )
            .into_response();
    }

    let login_req = match login_body {
        Ok(Json(req)) => req,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "bad_request",
                    "message": "Missing or invalid passphrase / device_binding_secret"
                })),
            )
                .into_response();
        }
    };

    let Some(binding_bytes) = decode_binding_secret(&login_req.device_binding_secret) else {
        // Treat malformed bindings as a usage error (the client sent garbage), not a failed
        // login attempt.
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "bad_request",
                "message": format!(
                    "device_binding_secret must be base64url of {} random bytes",
                    BINDING_SECRET_BYTES
                )
            })),
        )
            .into_response();
    };

    tracing::debug!(target: "auth.passphrase",
        ip = %client_ip,
        passphrase_len = login_req.passphrase.len(),
        "Login attempt"
    );

    if state.login_manager.verify_passphrase(&login_req.passphrase) {
        state
            .rate_limiter
            .record_success(client_ip, super::rate_limit::AuthBudget::Passphrase)
            .await;
        tracing::info!(target: "auth.passphrase", ip = %client_ip, "passphrase login successful");
        issue_session(&state, &binding_bytes, client_ip, &headers).await
    } else {
        let locked = state
            .rate_limiter
            .record_failure(client_ip, super::rate_limit::AuthBudget::Passphrase)
            .await;
        tracing::warn!(
            target: "auth.passphrase",
            ip = %client_ip,
            locked = locked,
            reason = "incorrect_passphrase",
            "passphrase login failed"
        );

        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "unauthorized",
                "message": "Incorrect passphrase"
            })),
        )
            .into_response()
    }
}

#[derive(Deserialize)]
pub struct ElevateRequest {
    passphrase: String,
}

/// POST /api/login/elevate
pub async fn elevate_handler(
    State(state): State<Arc<AppState>>,
    peer: super::peer::ConnectionPeer,
    request: axum::extract::Request,
) -> axum::response::Response {
    let super::peer::ConnectionPeer::Tcp(addr) = peer else {
        return (
            StatusCode::CONFLICT,
            "Local owner authentication does not use browser elevation",
        )
            .into_response();
    };
    let client_ip = state.ingress(addr, request.headers()).client_ip;

    if !state.login_manager.is_enabled() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "not_found",
                "message": "Login is not enabled"
            })),
        )
            .into_response();
    }

    let Some(session_id) = extract_login_session(&request) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "login_required",
                "message": "No active login session"
            })),
        )
            .into_response();
    };

    // Two rate limiters guard this endpoint.
    if let Some(remaining) = state
        .login_manager
        .elevation_lockout_remaining(&session_id)
        .await
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", remaining.to_string())],
            Json(serde_json::json!({
                "error": "rate_limited",
                "message": format!("Too many failed attempts. Try again in {} seconds.", remaining)
            })),
        )
            .into_response();
    }

    if let Some(remaining) = state
        .rate_limiter
        .check_locked(client_ip, super::rate_limit::AuthBudget::Passphrase)
        .await
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", remaining.to_string())],
            Json(serde_json::json!({
                "error": "rate_limited",
                "message": format!("Too many failed attempts. Try again in {} seconds.", remaining)
            })),
        )
            .into_response();
    }

    let elevate_req: ElevateRequest =
        match axum::Json::<ElevateRequest>::from_request(request, &()).await {
            Ok(axum::Json(req)) => req,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": "bad_request",
                        "message": "Missing or invalid passphrase field"
                    })),
                )
                    .into_response();
            }
        };

    if !state
        .login_manager
        .verify_passphrase(&elevate_req.passphrase)
    {
        let ip_locked = state
            .rate_limiter
            .record_failure(client_ip, super::rate_limit::AuthBudget::Passphrase)
            .await;
        let session_locked = state
            .login_manager
            .record_elevation_failure(&session_id)
            .await;
        tracing::warn!(
            target: "auth.passphrase",
            ip = %client_ip,
            ip_locked = ip_locked,
            session_locked = session_locked,
            reason = "incorrect_passphrase_on_elevate",
            "elevation failed"
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "unauthorized",
                "message": "Incorrect passphrase"
            })),
        )
            .into_response();
    }

    state
        .rate_limiter
        .record_success(client_ip, super::rate_limit::AuthBudget::Passphrase)
        .await;
    let elevated = state.login_manager.elevate_session(&session_id).await;
    if !elevated {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "login_required",
                "message": "Login session expired"
            })),
        )
            .into_response();
    }

    let (_, remaining_secs) = state.login_manager.elevation_state(&session_id).await;
    tracing::info!(
        target: "auth.passphrase",
        ip = %client_ip,
        "session elevated"
    );

    Json(serde_json::json!({
        "ok": true,
        "elevated_until_secs": remaining_secs,
    }))
    .into_response()
}

/// POST /api/logout
pub async fn logout_handler(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let mut push_cleanup_failed = false;
    if let Some(session_id) = extract_login_session(&request) {
        state.login_manager.invalidate_session(&session_id).await;
        {
            let _gate = state.push_login_gate.lock().await;
            if let Err(error) =
                drop_push_subscriptions(&state, std::slice::from_ref(&session_id)).await
            {
                push_cleanup_failed = true;
                tracing::warn!(target: "auth.passphrase", error = %error, "could not persist dropped push subscriptions");
            }
        }
        // Read off the request, not an extractor: a missing peer stamp must
        // not fail the logout before the session is invalidated.
        let addr = match request
            .extensions()
            .get::<ConnectInfo<super::peer::ConnectionPeer>>()
        {
            Some(ConnectInfo(super::peer::ConnectionPeer::Tcp(addr))) => Some(*addr),
            Some(_) => None,
            None => request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr),
        };
        match addr {
            Some(addr) => {
                let ip = state.ingress(addr, request.headers()).client_ip;
                tracing::info!(target: "auth.passphrase", %ip, "device logged out");
            }
            None => tracing::info!(target: "auth.passphrase", "device logged out"),
        }
    }

    let clear_cookie = clear_login_cookie(state.behind_tunnel);

    let body = if push_cleanup_failed {
        serde_json::json!({ "ok": true, "push_cleanup_failed": true })
    } else {
        serde_json::json!({ "ok": true })
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        clear_cookie.parse().expect("cookie format must be valid"),
    );

    response
}

/// Build a `Set-Cookie` header that clears the login session cookie.
fn clear_login_cookie(secure: bool) -> String {
    format!(
        "aoe_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    )
}

/// GET /api/devices
pub async fn devices_handler(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Json<Vec<DeviceSession>> {
    let current = extract_login_session(&request);
    Json(
        state
            .login_manager
            .device_snapshot(current.as_deref())
            .await,
    )
}

/// Drop the push subscriptions the named login sessions registered, so those devices stop
/// receiving pushes and the action tokens they already hold stop resolving. Runs even when
/// push delivery is disabled: the persisted rows must not outlive their signed-out login.
async fn drop_push_subscriptions(state: &AppState, sessions: &[String]) -> anyhow::Result<usize> {
    if let Some(push) = state.push.as_ref() {
        return push.store.drop_login_sessions(sessions).await;
    }
    let app_dir = crate::session::get_app_dir()?;
    let store = crate::server::push::SubscriptionStore::load(
        app_dir.join(crate::server::push::SUBSCRIPTIONS_FILE),
    )?;
    store.drop_login_sessions(sessions).await
}

/// POST /api/login/logout-all
pub async fn logout_all_handler(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let cleared = state.login_manager.logout_all().await;
    let push_cleanup = {
        let _gate = state.push_login_gate.lock().await;
        drop_push_subscriptions(&state, &cleared).await
    };
    let count = cleared.len();
    tracing::info!(target: "auth.passphrase", count, "signed out all devices");
    let push_cleanup_failed = match push_cleanup {
        Ok(dropped) => {
            if dropped > 0 {
                tracing::info!(target: "auth.passphrase", dropped, "dropped push subscriptions for signed-out devices");
            }
            false
        }
        Err(error) => {
            tracing::warn!(target: "auth.passphrase", error = %error, "could not persist dropped push subscriptions");
            true
        }
    };

    let body = if push_cleanup_failed {
        serde_json::json!({ "ok": true, "count": count, "push_cleanup_failed": true })
    } else {
        serde_json::json!({ "ok": true, "count": count })
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        clear_login_cookie(state.behind_tunnel)
            .parse()
            .expect("cookie format must be valid"),
    );
    response
}

/// DELETE /api/login/sessions/{id}
pub async fn revoke_session_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let is_self = extract_login_session(&request).as_deref() == Some(id.as_str());
    let revoked = state.login_manager.revoke_session(&id).await;
    let push_cleanup = if revoked {
        let _gate = state.push_login_gate.lock().await;
        drop_push_subscriptions(&state, std::slice::from_ref(&id)).await
    } else {
        Ok(0)
    };
    tracing::info!(target: "auth.passphrase", revoked, is_self, "revoked device session");
    let push_cleanup_failed = match push_cleanup {
        Ok(dropped) => {
            if dropped > 0 {
                tracing::info!(target: "auth.passphrase", dropped, "dropped push subscriptions for signed-out devices");
            }
            false
        }
        Err(error) => {
            tracing::warn!(target: "auth.passphrase", error = %error, "could not persist dropped push subscriptions");
            true
        }
    };

    let body = if push_cleanup_failed {
        serde_json::json!({ "ok": true, "revoked": revoked, "push_cleanup_failed": true })
    } else {
        serde_json::json!({ "ok": true, "revoked": revoked })
    };
    let mut response = Json(body).into_response();
    if is_self && revoked {
        response.headers_mut().insert(
            header::SET_COOKIE,
            clear_login_cookie(state.behind_tunnel)
                .parse()
                .expect("cookie format must be valid"),
        );
    }
    response
}

#[derive(Deserialize)]
pub struct LoginStatusQuery {
    /// The browser's `window.location.origin`; same-origin GETs carry no `Origin` header.
    origin: Option<String>,
}

/// GET /api/login/status
pub async fn login_status_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<LoginStatusQuery>,
    request: axum::extract::Request,
) -> Json<serde_json::Value> {
    if request
        .extensions()
        .get::<super::principal::Principal>()
        .is_some_and(super::principal::Principal::is_local_peer)
    {
        return Json(serde_json::json!({
            "required": false, "authenticated": true, "elevated": true,
            "elevated_until_secs": null, "principal": "local_owner"
        }));
    }
    let required = state.login_manager.is_enabled();

    if !required {
        return Json(serde_json::json!({
            "required": false,
            "authenticated": true,
            "elevated": true,
            "elevated_until_secs": null,
        }));
    }

    let session_id = extract_login_session(&request);
    let presented_binding = super::auth::extract_device_binding(&request);

    let (authenticated, session_id_for_elevation) = match (session_id, presented_binding) {
        (Some(sid), Some(secret)) => {
            let ok = state.login_manager.validate_session(&sid, &secret).await;
            (ok, if ok { Some(sid) } else { None })
        }
        _ => (false, None),
    };

    let (elevated, elevated_secs) = match session_id_for_elevation {
        Some(sid) => state.login_manager.elevation_state(&sid).await,
        None => (false, None),
    };

    let passkey_available =
        super::passkeys::availability(&state, request.headers(), query.origin.as_deref()).await;

    Json(serde_json::json!({
        "required": required,
        "authenticated": authenticated,
        "elevated": elevated,
        "elevated_until_secs": elevated_secs,
        "passkey_available": passkey_available,
    }))
}

/// Extract the `aoe_session` cookie value from a request.
pub fn extract_login_session(request: &axum::extract::Request) -> Option<String> {
    session_id_from_headers(request.headers())
}

/// The `aoe_session` cookie value in `headers`.
pub(super) fn session_id_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie_str = headers.get(header::COOKIE)?.to_str().ok()?;
    for cookie in cookie_str.split(';') {
        let cookie = cookie.trim();
        if let Some(value) = cookie.strip_prefix("aoe_session=") {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Fire a fire-and-forget web push to every existing subscriber that a new dashboard login
/// just succeeded.
async fn trigger_new_login_push(state: &AppState, user_agent: &str) {
    let Some(push) = state.push.as_ref() else {
        return;
    };
    if !state.push_enabled {
        return;
    }
    let subs =
        super::push::live_subscriptions(push, &state.login_manager, push.store.snapshot().await)
            .await;
    if subs.is_empty() {
        return;
    }
    let truncated_ua = user_agent.chars().take(80).collect::<String>();
    let title = "New aoe dashboard login".to_string();
    let body = format!("New device signed in. UA: {truncated_ua}");
    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "auth.passphrase", "build_client: {e}");
            return;
        }
    };
    let messages = subs
        .into_iter()
        .filter_map(|sub| {
            let payload = super::push_send::PushPayload {
                kind: None,
                title: title.clone(),
                body: body.clone(),
                url: super::push::build_push_url(&sub, "/")?,
                tag: "aoe-new-login".to_string(),
                session_id: String::new(),
            };
            Some((sub, payload))
        })
        .collect();
    super::push::deliver_all(push, &state.login_manager, &client, messages, 60, false).await;
}

/// Build a Set-Cookie header for the login session.
pub fn build_login_cookie(session_id: &str, secure: bool) -> String {
    let mut cookie = format!(
        "aoe_session={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000",
        session_id
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Build the Set-Cookie header carrying a plugin page ticket, scoped to that page's URL.
pub fn build_page_ticket_cookie(ticket: &str, page_path: &str, secure: bool) -> String {
    let mut cookie = format!(
        "aoe_page_ticket={ticket}; HttpOnly; SameSite=Strict; Path={page_path}; Max-Age={}",
        PAGE_TICKET_LIFETIME.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Every `aoe_page_ticket` cookie value on the request; an older ticket can share the name.
pub fn extract_page_tickets(request: &axum::extract::Request) -> Vec<String> {
    request
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .filter_map(|c| c.trim().strip_prefix("aoe_page_ticket="))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use futures_util::FutureExt as _;
    use std::net::IpAddr;

    fn binding(byte: u8) -> Vec<u8> {
        vec![byte; BINDING_SECRET_BYTES]
    }

    async fn session(mgr: &LoginManager, secret: &[u8]) -> String {
        mgr.create_session(secret, "127.0.0.1", "test-agent").await
    }

    #[tokio::test]
    async fn a_repeated_answer_evicts_nobody_and_an_evicted_owner_has_no_codes() {
        let mgr = LoginManager::new(Some("example passphrase"));
        let owner = session(&mgr, &binding(1)).await;
        let new = mgr.start_device_code(Some(&owner)).await.unwrap();
        let (phone, ip, now) = (binding(2), "203.0.113.7".parse().unwrap(), Instant::now());
        mgr.device_codes
            .claim(&new.code, &phone, "phone", ip, now)
            .unwrap();
        assert!(mgr.device_codes.allow(&new.id, Some(&owner), now));
        for _ in 0..MAX_SESSIONS - 2 {
            session(&mgr, &binding(3)).await;
        }
        for _ in 0..2 {
            let answer = mgr.sign_in_device(&new.code, &phone, ip, "phone").await;
            let Collect::SignedIn { login, .. } = answer else {
                panic!("allowed");
            };
            assert!(mgr.session_live(&login).await);
            assert!(mgr.session_live(&owner).await, "the oldest");
        }

        let open = mgr.start_device_code(Some(&owner)).await.unwrap();
        session(&mgr, &binding(4)).await;
        assert!(!mgr.session_live(&owner).await);
        let claimed = mgr.device_codes.claim(&open.code, &phone, "", ip, now);
        assert_eq!(claimed, None);
        assert!(mgr.start_device_code(Some(&owner)).await.is_none());
    }

    fn bound(endpoint: &str, login: &str) -> crate::server::push::Subscription {
        crate::server::push::Subscription {
            endpoint: endpoint.into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [0u8; 32],
            user_agent: "UA".into(),
            created_at: crate::time::Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example.test".into(),
            login: Some(crate::server::push::login_binding(login)),
            registration: "reg-1".into(),
            client: None,
        }
    }

    #[test]
    fn passphrase_verification_is_all_or_nothing() {
        let mgr = LoginManager::new(Some("my_secret"));
        assert!(mgr.is_enabled());
        assert!(mgr.verify_passphrase("my_secret"));
        for wrong in ["wrong", "", "my_secre"] {
            assert!(!mgr.verify_passphrase(wrong), "{wrong:?}");
        }

        let disabled = LoginManager::new(None);
        assert!(!disabled.is_enabled());
        assert!(!disabled.verify_passphrase("anything"));

        // Persisted stores hold hashes produced by argon2 0.5.3.
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$YW9lLWZpeGVkLXNhbHQxNg$DsLn90oHo6VdenuubImBcuPgEWcMMEPqYxc8jPxJZcY";
        assert!(argon2_verify("hunter2", hash));
        assert!(!argon2_verify("hunter3", hash));

        assert!(check_passphrase_strength("short").is_some());
        assert!(check_passphrase_strength("ääää")
            .is_some_and(|warning| warning.contains("only 4 characters")));
        assert!(check_passphrase_strength("longenough").is_none());
    }

    /// The three routes that end a login each drop exactly that login's push subscriptions,
    /// so the device stops receiving pushes and its older buttons stop resolving.
    #[tokio::test]
    #[serial_test::serial]
    async fn every_sign_out_route_drops_the_subscriptions_of_the_logins_it_ends() {
        use crate::server::push::{device_id, PushState};

        /// Two logins, each with its own device.
        async fn fixture() -> (tempfile::TempDir, Arc<AppState>, String, String) {
            let home = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let dir = tempfile::tempdir().unwrap();
            let push = PushState::init(dir.path()).unwrap();
            let login = Arc::new(LoginManager::new(Some("pass")));
            let first = login
                .create_session(&[0xAB; 32], "203.0.113.7", "one")
                .await;
            let other = login
                .create_session(&[0xCD; 32], "203.0.113.8", "two")
                .await;
            push.store
                .upsert(bound("https://p/a", &first))
                .await
                .unwrap();
            push.store
                .upsert(bound("https://p/b", &other))
                .await
                .unwrap();
            let state =
                crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                    state.push = Some(Arc::new(push));
                    state.push_enabled = true;
                    state.login_manager = login;
                });
            (dir, state, first, other)
        }

        fn store(state: &Arc<AppState>) -> Arc<PushState> {
            state.push.clone().unwrap()
        }

        let endpoints = ["https://p/a", "https://p/b"];

        // POST /api/logout ends the presented login only.
        let (_dir, state, first, _other) = fixture().await;
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/logout")
            .header("cookie", format!("aoe_session={first}"))
            .body(axum::body::Body::empty())
            .unwrap();
        logout_handler(State(state.clone()), request).await;
        let push = store(&state);
        let left = [
            push.store
                .for_device(&device_id(endpoints[0]))
                .await
                .is_some(),
            push.store
                .for_device(&device_id(endpoints[1]))
                .await
                .is_some(),
        ];
        assert_eq!(left, [false, true], "logout");

        // DELETE /api/login/sessions/{id} ends the named login only.
        let (_dir, state, _first, other) = fixture().await;
        let request = axum::http::Request::builder()
            .method("DELETE")
            .uri("/api/login/sessions/other")
            .body(axum::body::Body::empty())
            .unwrap();
        revoke_session_handler(
            State(state.clone()),
            axum::extract::Path(other.clone()),
            request,
        )
        .await;
        let push = store(&state);
        let left = [
            push.store
                .for_device(&device_id(endpoints[0]))
                .await
                .is_some(),
            push.store
                .for_device(&device_id(endpoints[1]))
                .await
                .is_some(),
        ];
        assert_eq!(left, [true, false], "revoke");

        // POST /api/login/logout-all ends both.
        let (_dir, state, ..) = fixture().await;
        logout_all_handler(State(state.clone())).await;
        let push = store(&state);
        let left = [
            push.store
                .for_device(&device_id(endpoints[0]))
                .await
                .is_some(),
            push.store
                .for_device(&device_id(endpoints[1]))
                .await
                .is_some(),
        ];
        assert_eq!(left, [false, false], "logout-all");
    }

    /// A subscription holds the gate while it is saved, which must not keep a login's sockets open.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_revoke_ends_the_login_before_it_waits_for_the_push_gate() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = login_state();
        let id = session(&state.login_manager, &binding(1)).await;
        let saving = state.push_login_gate.lock().await;
        let request = axum::extract::Request::new(axum::body::Body::empty());
        let path = axum::extract::Path(id.clone());
        let revoke = revoke_session_handler(State(state.clone()), path, request);
        tokio::pin!(revoke);
        let ended = async {
            while state.login_manager.session_live(&id).await {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = &mut revoke => panic!("the revoke did not wait for the gate"),
            ended = tokio::time::timeout(Duration::from_secs(10), ended) => ended.unwrap(),
        }
        drop(saving);
        revoke.await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sign_out_drops_persisted_subscriptions_even_with_push_disabled() {
        use crate::server::push::{PushState, Subscription, SubscriptionStore, SUBSCRIPTIONS_FILE};
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        let login = Arc::new(LoginManager::new(Some("pass")));
        let sid = login
            .create_session(&[0xAB; 32], "203.0.113.7", "one")
            .await;
        {
            let push = PushState::init(&app_dir).unwrap();
            push.store
                .upsert(Subscription {
                    endpoint: "https://p/a".into(),
                    p256dh: "pk".into(),
                    auth: "auth".into(),
                    owner_token_hash: [0u8; 32],
                    user_agent: "UA".into(),
                    created_at: crate::time::Timestamp::now(),
                    generation: 0,
                    origin: "https://aoe.example.test".into(),
                    login: Some(crate::server::push::login_binding(&sid)),
                    registration: "reg-1".into(),
                    client: None,
                })
                .await
                .unwrap();
        }
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = login;
                state.push = None;
                state.push_enabled = false;
            });
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/logout")
            .header("cookie", format!("aoe_session={sid}"))
            .body(axum::body::Body::empty())
            .unwrap();
        logout_handler(State(state), request).await;
        let store = SubscriptionStore::load_or_empty(app_dir.join(SUBSCRIPTIONS_FILE));
        assert!(
            store.snapshot().await.is_empty(),
            "sign-out must remove the persisted row even when push state is absent"
        );
    }

    /// A session is keyed by its binding secret, not its IP (#1131), and the secret must
    /// match in full: a prefix of the right bytes is still a different device.
    #[tokio::test]
    async fn validate_session_matches_on_the_whole_binding_secret() {
        let mgr = LoginManager::new(Some("test"));
        let secret = binding(0xAA);
        let id = session(&mgr, &secret).await;

        assert!(mgr.validate_session(&id, &secret).await);
        assert!(mgr.validate_session(&id, &secret).await, "IP is not bound");
        assert!(!mgr.validate_session(&id, &binding(0xBB)).await);
        assert!(
            !mgr.validate_session(&id, &[0xAA; BINDING_SECRET_BYTES - 1])
                .await,
            "a truncated secret must not match on its prefix"
        );
        for unknown in ["nonexistent", ""] {
            assert!(!mgr.validate_session(unknown, &secret).await, "{unknown:?}");
        }

        mgr.invalidate_session(&id).await;
        assert!(!mgr.validate_session(&id, &secret).await);
        mgr.invalidate_session("nonexistent").await;
    }

    /// #1131 follow-up: the failure budget arms a lockout once, a success resets it,
    /// and an unknown session never arms anything.
    #[tokio::test]
    async fn elevation_lockout_arms_once_per_failure_budget() {
        let mgr = LoginManager::new(Some("test"));
        let secret = binding(0x77);
        let id = session(&mgr, &secret).await;

        assert!(mgr.elevation_lockout_remaining(&id).await.is_none());
        for _ in 0..(MAX_ELEVATION_FAILURES - 1) {
            assert!(!mgr.record_elevation_failure(&id).await);
        }
        assert!(mgr.record_elevation_failure(&id).await, "threshold crossed");
        assert!(mgr.elevation_lockout_remaining(&id).await.is_some());
        assert!(
            !mgr.record_elevation_failure(&id).await,
            "failures while locked do not extend the window"
        );

        assert!(mgr.elevate_session(&id).await);
        for _ in 0..(MAX_ELEVATION_FAILURES - 1) {
            assert!(!mgr.record_elevation_failure(&id).await);
        }
        assert!(
            mgr.elevation_lockout_remaining(&id).await.is_none(),
            "a success starts a fresh budget"
        );

        assert!(!mgr.record_elevation_failure("nope").await);
        assert!(mgr.elevation_lockout_remaining("nope").await.is_none());

        // Elevation starts false, expires, and is refused for an unknown session.
        let mgr = LoginManager::new(Some("test"));
        let secret = binding(0x22);
        let id = session(&mgr, &secret).await;

        assert!(!mgr.is_elevated(&id).await);
        assert!(mgr.elevate_session(&id).await);
        let (elevated, remaining) = mgr.elevation_state(&id).await;
        assert!(elevated && remaining.is_some());

        {
            let mut sessions = mgr.sessions.write().await;
            let entry = sessions.get_mut(&id).expect("session");
            entry.elevated_until = Some(Instant::now() - Duration::from_secs(1));
        }
        assert!(!mgr.is_elevated(&id).await);

        assert!(!mgr.elevate_session("nope").await);
        assert!(!mgr.is_elevated("nope").await);
    }

    #[tokio::test]
    async fn revoke_and_expiry_end_a_session() {
        let mgr = LoginManager::new(Some("pass"));
        let secret = binding(0xF6);
        let id = session(&mgr, &secret).await;
        assert!(mgr.revoke_session(&id).await);
        assert!(!mgr.validate_session(&id, &secret).await);
        assert!(
            !mgr.revoke_session(&id).await,
            "a gone session reports false"
        );

        let id = session(&mgr, &secret).await;
        let stop = mgr.socket_stop(&id, &CancellationToken::new()).await;
        let idle = Instant::now() + CLEANUP_INTERVAL;
        assert!(mgr.cleanup_expired().await >= idle);
        let left = Duration::from_secs(5);
        for (expires_at, live) in [
            (Instant::now() + left, true),
            (Instant::now() - left, false),
        ] {
            mgr.sessions
                .write()
                .await
                .get_mut(&id)
                .expect("session")
                .expires_at = expires_at;
            // The next sweep comes no later than the session's end.
            assert_eq!(mgr.cleanup_expired().await <= expires_at, live);
            assert_eq!(mgr.sessions.read().await.contains_key(&id), live);
            assert_eq!(stop.is_cancelled(), !live);
        }
        let late = mgr.socket_stop(&id, &CancellationToken::new()).await;
        assert!(late.is_cancelled(), "a login gone before the upgrade");
    }

    #[tokio::test]
    async fn a_login_that_ends_while_its_binding_waits_for_the_lock_is_not_live() {
        let mgr = LoginManager::new(Some("pass"));
        let id = session(&mgr, &binding(0xF7)).await;
        let bound = crate::server::push::login_binding(&id);
        let mut sessions = mgr.sessions.write().await;
        let mut live = std::pin::pin!(mgr.binding_live(&bound));
        assert!(futures_util::poll!(live.as_mut()).is_pending());
        sessions.get_mut(&id).unwrap().expires_at = Instant::now();
        drop(sessions);
        assert!(!live.await);
    }

    #[tokio::test]
    async fn a_subscription_is_not_removed_while_a_send_waits_for_its_login() {
        let dir = tempfile::tempdir().unwrap();
        let push = crate::server::push::PushState::init(dir.path()).unwrap();
        let mgr = LoginManager::new(Some("pass"));
        let id = session(&mgr, &binding(0xF7)).await;
        let endpoint = "https://p/a";
        push.store.upsert(bound(endpoint, &id)).await.unwrap();
        let row = push.store.get(endpoint).await.unwrap();

        let sessions = mgr.sessions.write().await;
        let mut check = std::pin::pin!(crate::server::push::subscription_is_current(
            &push, &mgr, &row
        ));
        assert!(futures_util::poll!(check.as_mut()).is_pending());
        let mut removal =
            Box::pin(
                push.store
                    .remove_if_owner(endpoint, &row.owner_token_hash, None, None),
            );
        assert!(futures_util::poll!(removal.as_mut()).is_pending());
        drop(sessions);
        assert!(check.await);
        drop(removal);
        assert!(push.store.get(endpoint).await.is_some());
    }

    const PEER_IP: [u8; 4] = [127, 0, 0, 1];

    async fn post_json(
        state: &Arc<AppState>,
        path: &str,
        session: Option<(&str, &[u8])>,
        body: serde_json::Value,
    ) -> axum::response::Response {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "localhost")
            .header("origin", "http://localhost")
            .header("content-type", "application/json");
        if let Some((id, secret)) = session {
            req = req
                .header("cookie", format!("aoe_session={id}"))
                .header("x-aoe-device-binding", URL_SAFE_NO_PAD.encode(secret));
        }
        let mut req = req.body(axum::body::Body::from(body.to_string())).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(crate::server::peer::ConnectionPeer::Tcp(
                SocketAddr::from((PEER_IP, 5555)),
            )));
        crate::server::test_support::build_router_for_test(state.clone())
            .oneshot(req)
            .await
            .unwrap()
    }

    fn login_state() -> Arc<AppState> {
        crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".to_string()],
            vec!["http://localhost".to_string()],
            None,
            |state| state.login_manager = Arc::new(LoginManager::new(Some("pw"))),
        )
    }

    async fn error_code(res: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        json["error"].as_str().unwrap().to_string()
    }

    fn retry_after(res: &axum::response::Response) -> u64 {
        res.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn login_refuses_a_locked_ip_even_with_the_right_passphrase() {
        let _home = crate::session::test_support::isolate_app_dir();
        use crate::server::rate_limit::AuthBudget;
        let state = login_state();
        let body = |pw: &str| {
            serde_json::json!({
                "passphrase": pw,
                "device_binding_secret": URL_SAFE_NO_PAD.encode(binding(1)),
            })
        };

        let ip = IpAddr::from(PEER_IP);
        for count in 1..=5 {
            if count > 1 {
                state
                    .rate_limiter
                    .elapse_coalesce_window_for_test(ip, AuthBudget::Passphrase)
                    .await;
            }
            let res = post_json(&state, "/api/login", None, body("wrong")).await;
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(error_code(res).await, "unauthorized");
            assert_eq!(
                state
                    .rate_limiter
                    .failure_count(ip, AuthBudget::Passphrase)
                    .await,
                count
            );
        }
        let res = post_json(&state, "/api/login", None, body("pw")).await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(retry_after(&res) > 0);
        assert_eq!(error_code(res).await, "rate_limited");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn elevate_refuses_a_locked_ip_or_session_even_with_the_right_passphrase() {
        let _home = crate::session::test_support::isolate_app_dir();
        use crate::server::rate_limit::AuthBudget;
        let secret = binding(2);
        let elevate = |state: Arc<AppState>, id: String, pw: &'static str| {
            let secret = secret.clone();
            async move {
                let body = serde_json::json!({ "passphrase": pw });
                post_json(&state, "/api/login/elevate", Some((&id, &secret)), body).await
            }
        };

        let state = login_state();
        let id = session(&state.login_manager, &secret).await;
        let res = elevate(state.clone(), id, "wrong").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(error_code(res).await, "unauthorized");
        let ip = IpAddr::from(PEER_IP);
        let failures = state.rate_limiter.failure_count(ip, AuthBudget::Passphrase);
        assert_eq!(failures.await, 1);

        for session_lock in [false, true] {
            let state = login_state();
            let id = session(&state.login_manager, &secret).await;
            if session_lock {
                // Coalesced on the IP budget, so only the session limit can lock here.
                for _ in 0..MAX_ELEVATION_FAILURES {
                    let res = elevate(state.clone(), id.clone(), "wrong").await;
                    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
                }
            } else {
                state
                    .rate_limiter
                    .lock_for_test(ip, AuthBudget::Passphrase)
                    .await;
            }
            let res = elevate(state, id, "pw").await;
            assert_eq!(
                res.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "{session_lock}"
            );
            assert!(retry_after(&res) > 0, "{session_lock}");
        }
    }

    #[tokio::test]
    async fn expired_sessions_and_page_tickets_are_not_valid() {
        let mgr = LoginManager::new(Some("pass"));
        let secret = binding(0x31);
        let past = Instant::now() - Duration::from_secs(1);
        let id = session(&mgr, &secret).await;
        let ticket = mgr.mint_page_ticket(Some(&id), "plug", "page").await;
        let once = mgr.mint_page_ticket(None, "plug", "page").await;
        assert!(mgr.page_ticket_valid(&ticket, &id, "plug", "page").await);

        for t in mgr.page_tickets.write().await.values_mut() {
            t.expires_at = past;
        }
        assert!(mgr.session_live(&id).await);
        assert!(!mgr.page_ticket_valid(&ticket, &id, "plug", "page").await);
        assert!(!mgr.redeem_page_ticket(&once, "plug", "page").await);

        let fresh = mgr.mint_page_ticket(Some(&id), "plug", "page").await;
        mgr.sessions.write().await.get_mut(&id).unwrap().expires_at = past;
        assert!(!mgr.page_ticket_valid(&fresh, &id, "plug", "page").await);
        assert!(!mgr.session_live(&id).await);
        assert!(!mgr.validate_session(&id, &secret).await);
    }

    #[tokio::test]
    async fn device_snapshot_reports_metadata_and_current() {
        let mgr = LoginManager::new(Some("pass"));
        let secret = binding(0x17);
        let id = mgr
            .create_session(&secret, "10.0.0.9", "Mozilla/5.0 Firefox/123")
            .await;

        let devices = mgr.device_snapshot(Some(&id)).await;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].session_id, id);
        assert_eq!(devices[0].created_ip, "10.0.0.9");
        assert_eq!(devices[0].user_agent, "Mozilla/5.0 Firefox/123");
        assert!(devices[0].current, "the requesting session is flagged");
        assert!(!mgr.device_snapshot(Some("someone-else")).await[0].current);
    }

    #[test]
    fn extract_login_session_reads_only_the_session_cookie() {
        let request = |cookie: Option<&str>| {
            let mut builder = axum::http::Request::builder();
            if let Some(cookie) = cookie {
                builder = builder.header(header::COOKIE, cookie);
            }
            builder.body(axum::body::Body::empty()).unwrap()
        };
        assert_eq!(
            extract_login_session(&request(Some("aoe_token=foo; aoe_session=bar123"))),
            Some("bar123".to_string())
        );
        assert_eq!(extract_login_session(&request(Some("aoe_token=foo"))), None);
        assert_eq!(extract_login_session(&request(None)), None);

        let insecure = build_login_cookie("abc123", false);
        for needle in [
            "aoe_session=abc123",
            "HttpOnly",
            "SameSite=Strict",
            "Max-Age=2592000",
        ] {
            assert!(insecure.contains(needle), "{insecure:?} lacks {needle}");
        }
        assert!(!insecure.contains("Secure"));
        assert!(build_login_cookie("abc123", true).contains("Secure"));
    }

    #[tokio::test]
    async fn a_write_that_waited_saves_the_sessions_as_they_are_by_then() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LoginManager::with_persistence(Some("example passphrase"), dir.path());
        let id = session(&mgr, &binding(1)).await;
        let mut write = Box::pin(mgr.elevate_session(&id));
        {
            let _file = mgr.sessions_path.as_ref().unwrap().lock().unwrap();
            assert!(write.as_mut().now_or_never().is_none(), "waits its turn");
            mgr.sessions.try_write().unwrap().remove(&id);
        }
        assert!(write.await);
        let restarted = LoginManager::with_persistence(Some("example passphrase"), dir.path());
        assert!(!restarted.session_live(&id).await);
    }

    /// #1235: a session survives a restart, but only while the passphrase that minted
    /// it does. Elevation is a recency claim, so a restart breaks it; an armed lockout
    /// is an attacker's budget, so a restart must not reset it.
    #[tokio::test]
    async fn persisted_sessions_rehydrate_but_elevation_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let secret = binding(0xA1);

        let id = {
            let mgr = LoginManager::with_persistence(Some("hunter2"), dir.path());
            let id = session(&mgr, &secret).await;
            assert!(mgr.elevate_session(&id).await);
            for _ in 0..MAX_ELEVATION_FAILURES {
                mgr.record_elevation_failure(&id).await;
            }
            id
        };

        let restarted = LoginManager::with_persistence(Some("hunter2"), dir.path());
        assert!(restarted.validate_session(&id, &secret).await);
        assert!(
            !restarted.is_elevated(&id).await,
            "elevation is not persisted"
        );
        assert!(
            restarted.elevation_lockout_remaining(&id).await.is_some(),
            "an armed lockout must survive a restart"
        );

        LoginManager::with_persistence(None, dir.path());
        let back = LoginManager::with_persistence(Some("hunter2"), dir.path());
        assert!(
            back.validate_session(&id, &secret).await,
            "a passphrase-less run must leave the store alone"
        );

        let rekeyed = LoginManager::with_persistence(Some("second-pass"), dir.path());
        assert!(
            !rekeyed.validate_session(&id, &secret).await,
            "changing the passphrase must drop persisted sessions"
        );

        // An expired persisted entry is dropped on load.
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SESSIONS_FILE);
        let file = PersistedFile {
            schema_version: SESSIONS_SCHEMA_VERSION,
            passphrase_hash: Some(hash_passphrase("pass")),
            sessions: vec![PersistedSession {
                id: "stale".to_string(),
                binding_hash: URL_SAFE_NO_PAD.encode([0x18u8; 32]),
                expires_at_ms: now_ms().saturating_sub(60_000),
                created_at_ms: now_ms().saturating_sub(120_000),
                created_ip: "127.0.0.1".to_string(),
                user_agent: "old".to_string(),
                elevation_failures: 0,
                elevation_locked_until_ms: 0,
            }],
        };
        write_sessions(&path, &file);

        let loaded = load_sessions(&path, "pass").unwrap();
        assert!(loaded.is_empty(), "expired entry must be dropped on load");
    }

    #[tokio::test]
    async fn logout_all_clears_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let secret = binding(0xE5);

        let id = {
            let mgr = LoginManager::with_persistence(Some("pass"), dir.path());
            let id = session(&mgr, &secret).await;
            let (codes, phone, now) = (&mgr.device_codes, binding(0xE6), Instant::now());
            let ip = IpAddr::from([203, 0, 113, 7]);
            let new = mgr.start_device_code(Some(&id)).await.unwrap();
            codes.claim(&new.code, &phone, "", ip, now).unwrap();
            assert!(codes.allow(&new.id, Some(&id), now));

            assert_eq!(mgr.logout_all().await, vec![id.clone()]);
            assert!(!mgr.validate_session(&id, &secret).await);
            let late = mgr.sign_in_device(&new.code, &phone, ip, "").await;
            assert_eq!(late, Collect::Ended, "an allowed code signs nobody in");
            id
        };

        let restarted = LoginManager::with_persistence(Some("pass"), dir.path());
        assert!(!restarted.validate_session(&id, &secret).await);
    }

    /// The store is fail-closed on a planted symlink: neither the write path nor the
    /// startup rewrite may follow one, and a loose-permission file is refused too.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_session_store_is_refused_not_followed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.toml");
        std::fs::write(&target, "original").unwrap();
        let store = dir.path().join(SESSIONS_FILE);
        std::os::unix::fs::symlink(&target, &store).unwrap();

        let file = PersistedFile {
            schema_version: SESSIONS_SCHEMA_VERSION,
            passphrase_hash: Some(hash_passphrase("pass")),
            sessions: vec![],
        };
        assert!(!write_sessions(&store, &file));
        assert!(check_path_security(&store).is_err());

        let _mgr = LoginManager::with_persistence(Some("pass"), dir.path());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "original",
            "the symlink target must never receive the session store"
        );

        // Permissions: only a 0600 file (under the 0700 tempdir) is accepted, and a
        // path that does not exist yet is fine.
        for (mode, ok) in [(0o644, false), (0o600, true)] {
            let path = dir.path().join(format!("perm{mode:o}.toml"));
            std::fs::write(&path, "x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(check_path_security(&path).is_ok(), ok, "mode {mode:o}");
        }
        assert!(check_path_security(&dir.path().join("missing.toml")).is_ok());
    }
}
