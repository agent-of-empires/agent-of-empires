#![allow(
    clippy::result_large_err,
    reason = "push handlers return Axum responses directly to preserve route-specific HTTP status and body"
)]
//! Web Push notifications for the dashboard PWA.
//!
//! Sends VAPID-signed pushes to subscribed browsers when session status
//! transitions require user attention (v1: Running -> Waiting only).
//! Consumed via a broadcast channel on `AppState.status_tx`, so the
//! transition-detection logic is decoupled from tmux polling and can be
//! unit-tested by feeding events directly.
//!
//! Who a subscription belongs to is decided in `Subscription::belongs_to`.

use crate::acp::protocol::ApprovalDecisionWire;
use crate::session::Status;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::RwLock;

use super::push_send::PUSH_TTL_SECS;
use crate::session::status_change::PublicationFence;
pub use crate::session::status_change::StatusChange;

/// Publish once after the authoritative status commit; unchanged rows emit nothing.
/// Returns the broadcast's commit fence for other consumers publishing the same change.
pub fn publish_status_change(
    status_tx: &tokio::sync::broadcast::Sender<StatusChange>,
    inst: &crate::session::Instance,
    old: Status,
) -> Option<PublicationFence> {
    publish_committed(status_tx, inst, old, false, false)
}

/// [`publish_status_change`] for a deferred boot seed ([`StatusChange::boot_seed`]).
pub fn publish_boot_seed(
    status_tx: &tokio::sync::broadcast::Sender<StatusChange>,
    inst: &crate::session::Instance,
    old: Status,
) -> Option<PublicationFence> {
    publish_committed(status_tx, inst, old, false, true)
}

/// [`publish_status_change`] for a failed Retry's rollback to the status it replaced.
pub fn publish_retry_rollback(
    status_tx: &tokio::sync::broadcast::Sender<StatusChange>,
    inst: &crate::session::Instance,
    old: Status,
) -> Option<PublicationFence> {
    publish_committed(status_tx, inst, old, true, false)
}

fn publish_committed(
    status_tx: &tokio::sync::broadcast::Sender<StatusChange>,
    inst: &crate::session::Instance,
    old: Status,
    restores_prior: bool,
    boot_seed: bool,
) -> Option<PublicationFence> {
    if inst.status == old {
        return None;
    }
    let publication_fence = PublicationFence::capture();
    publish(
        status_tx,
        StatusChange {
            instance_id: inst.id.clone(),
            instance_title: inst.title.clone(),
            effective_profile: inst.effective_profile(),
            old,
            new: inst.status,
            at: Timestamp::now(),
            publication_fence,
            restores_prior,
            boot_seed,
        },
    );
    Some(publication_fence)
}

/// Re-arms push's error dwell for a row already in Error: a failed Retry's rollback put that
/// status back before the new worker's own startup error arrived, so the failure is new. Every
/// other consumer, the status WebSocket's sound dwell included, skips it
/// ([`StatusChange::rearms_error`]).
pub fn publish_new_failure(
    status_tx: &tokio::sync::broadcast::Sender<StatusChange>,
    inst: &crate::session::Instance,
) {
    publish(
        status_tx,
        StatusChange {
            instance_id: inst.id.clone(),
            instance_title: inst.title.clone(),
            effective_profile: inst.effective_profile(),
            old: Status::Error,
            new: Status::Error,
            at: Timestamp::now(),
            publication_fence: PublicationFence::capture(),
            restores_prior: false,
            boot_seed: false,
        },
    );
}

/// Logs then broadcasts; the log must not depend on a subscriber existing.
pub fn publish(status_tx: &tokio::sync::broadcast::Sender<StatusChange>, change: StatusChange) {
    tracing::info!(
        target: "session.status_change",
        session = %change.instance_id,
        title = %change.instance_title,
        from = change.old.wire_str(),
        to = change.new.wire_str(),
        "session status changed"
    );
    _ = status_tx.send(change);
}

/// Capacity of the broadcast channel. Every handler, the reload and the ACP events publish
/// here, so a bulk start or delete can emit hundreds of moves before a slow subscriber lags.
pub const STATUS_CHANNEL_CAPACITY: usize = 256;

/// Dwell requirement for Waiting: Claude sometimes pauses briefly in
/// Waiting before resolving, and tmux scrape results flicker. Require
/// 5s of continuous Waiting before firing.
pub const DWELL_WAITING_MS: u64 = 5_000;

/// Dwell for Idle and Error is shorter because these are terminal
/// states and far less flicker-prone. Still non-zero to absorb the
/// 2s poll-loop update boundary.
pub const DWELL_TERMINAL_MS: u64 = 2_000;

/// Post-send cooldown per session. After a push fires for a session,
/// suppress further pushes until the session leaves the firing state
/// OR this long has passed, whichever comes second.
pub const COOLDOWN_MS: u64 = 60_000;

/// Delay between hitting "Send test notification" and the server actually
/// firing the push. Gives the user time to lock their phone so the
/// notification lands on the Lock Screen instead of in the foreground
/// app, which is what they actually want to verify.
const TEST_DELAY_MS: u64 = 3_000;

// ── VAPID keypair ───────────────────────────────────────────────────────────

/// Persisted form of the VAPID keypair. PKCS#8 PEM for the private key,
/// base64url for the uncompressed public key (which is what the browser's
/// `applicationServerKey` expects after base64url decoding).
#[derive(Serialize, Deserialize)]
pub struct VapidKeypairFile {
    pub private_pem: String,
    pub public_b64url: String,
    pub created_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
pub struct ActionKeyFile {
    pub key_b64url: String,
    pub created_at: Timestamp,
}

pub struct VapidKeypair {
    pub signing_key: p256::ecdsa::SigningKey,
    pub public_b64url: String,
    pub private_pem: String,
}

impl VapidKeypair {
    /// Load from disk, or generate and persist a new keypair. Uses an
    /// exclusive file lock on `<path>.lock` to prevent two concurrent
    /// `aoe serve` invocations from racing and producing two keypairs.
    pub fn load_or_generate(path: &Path) -> anyhow::Result<Self> {
        use fs2::FileExt;
        use std::fs::OpenOptions;

        // Short-circuit: file already present, load directly.
        if path.exists() {
            return Self::load(path);
        }

        // Acquire the generate-lock (creating the lock file if absent).
        let lock_path = path.with_extension("json.lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock_exclusive()?;

        // Re-check.
        if path.exists() {
            if let Err(e) = FileExt::unlock(&lock_file) {
                tracing::debug!(target: "push", "Failed to release lock file: {e}");
            }
            return Self::load(path);
        }

        let kp = Self::generate()?;
        kp.persist(path)?;
        if let Err(e) = FileExt::unlock(&lock_file) {
            tracing::debug!(target: "push", "Failed to release lock file: {e}");
        }
        Ok(kp)
    }

    fn generate() -> anyhow::Result<Self> {
        use p256::ecdsa::SigningKey;
        use p256::pkcs8::EncodePrivateKey;

        // Pull 32 bytes of OS entropy and reduce via SigningKey::from_slice;
        // avoids the rand/rand_core OsRng shuffle across major versions.
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("getrandom failed: {}", e))?;
        let signing_key = SigningKey::from_slice(&seed)
            .map_err(|e| anyhow::anyhow!("derive signing key: {}", e))?;
        let verifying_key = signing_key.verifying_key();

        // Private key as PKCS#8 PEM.
        let private_pem = signing_key
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)?
            .to_string();

        // Public key in uncompressed SEC1 form, base64url encoded.
        let public_bytes = verifying_key.to_sec1_point(false);
        let public_b64url = base64_url_encode(public_bytes.as_bytes());

        Ok(Self {
            signing_key,
            public_b64url,
            private_pem,
        })
    }

    fn load(path: &Path) -> anyhow::Result<Self> {
        use p256::ecdsa::SigningKey;
        use p256::pkcs8::DecodePrivateKey;

        let raw = std::fs::read_to_string(path)?;
        let file: VapidKeypairFile = serde_json::from_str(&raw)?;
        let signing_key = SigningKey::from_pkcs8_pem(&file.private_pem)?;
        Ok(Self {
            signing_key,
            public_b64url: file.public_b64url,
            private_pem: file.private_pem,
        })
    }

    fn persist(&self, path: &Path) -> anyhow::Result<()> {
        let file = VapidKeypairFile {
            private_pem: self.private_pem.clone(),
            public_b64url: self.public_b64url.clone(),
            created_at: Timestamp::now(),
        };
        let body = serde_json::to_string_pretty(&file)?;

        // Atomic: write to tmp, fsync, rename.
        let tmp = path.with_extension("json.tmp");
        write_private_file(&tmp, &body)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Load or generate the random key used to sign notification action tokens.
/// Stored beside `push.vapid.json` as `push.action.key.json`.
pub fn load_or_generate_action_key(path: &Path) -> anyhow::Result<[u8; 32]> {
    use fs2::FileExt;
    use std::fs::OpenOptions;

    if path.exists() {
        return load_action_key(path);
    }

    let lock_path = path.with_extension("json.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    lock_file.lock_exclusive()?;

    if path.exists() {
        let result = load_action_key(path);
        _ = FileExt::unlock(&lock_file);
        return result;
    }

    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("getrandom failed: {}", e))?;
    persist_action_key(path, &key)?;
    _ = FileExt::unlock(&lock_file);
    Ok(key)
}

fn load_action_key(path: &Path) -> anyhow::Result<[u8; 32]> {
    let raw = std::fs::read_to_string(path)?;
    let file: ActionKeyFile = serde_json::from_str(&raw)?;
    let bytes = base64_url_decode(&file.key_b64url)?;
    if bytes.len() != 32 {
        anyhow::bail!("action key has wrong length");
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn persist_action_key(path: &Path, key: &[u8; 32]) -> anyhow::Result<()> {
    let file = ActionKeyFile {
        key_b64url: base64_url_encode(key),
        created_at: Timestamp::now(),
    };
    let body = serde_json::to_string_pretty(&file)?;
    let tmp = path.with_extension("json.tmp");
    write_private_file(&tmp, &body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ── Subscription store ──────────────────────────────────────────────────────

/// A browser push subscription. Fields mirror the browser-side
/// `PushSubscription.toJSON()` with added ownership and bookkeeping.
#[derive(Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// SHA-256 of the bearer token at the time of subscribe.
    pub owner_token_hash: [u8; 32],
    pub user_agent: String,
    pub created_at: Timestamp,
    /// Monotonic counter for optimistic-lock GC: the send path snapshots
    /// the generation before sending; the GC path removes only if the
    /// counter still matches. Prevents wiping an entry whose owner, login or
    /// keys changed when a concurrent send returns 410.
    pub generation: u64,
    /// Origin (scheme + host + optional port) the subscriber registered
    /// from, e.g. `http://localhost:42041` or `https://aoe.example.com`.
    /// Used to build absolute URLs in push payloads so the SW's
    /// `clients.openWindow` resolves to the right deployment regardless
    /// of its registration scope. Empty on legacy entries that predate
    /// #1188; the send path skips those with a one-time info log.
    #[serde(default)]
    pub origin: String,
    /// [`login_binding`] of the login that subscribed this device, never its id, which is the
    /// cookie value. Revoking that login drops the subscription and stops notification actions
    /// from resolving; `None` when login is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// Random id minted for this registration. Notification action tokens bind it so a button
    /// from before an unsubscribe or re-register cannot resolve on the replacement row.
    #[serde(default)]
    pub registration: String,
    /// Hashed device-binding secret of the browser that subscribed, matching
    /// `WebPresenceKey::client`, so pushes can target the last-active device.
    /// `None` on subscriptions stored before device tracking.
    #[serde(default)]
    pub client: Option<[u8; 32]>,
}

impl Subscription {
    /// Whether this is the caller's own subscription. One made by a passphrase login belongs to
    /// that login, however often the access token changes; any other belongs to its token.
    /// `login` is the caller's login id, `None` without a passphrase.
    fn belongs_to(&self, token: &[u8; 32], login: Option<&str>) -> bool {
        match (self.login.as_deref(), login) {
            (Some(bound), Some(login)) => login_binding(login) == bound,
            _ => &self.owner_token_hash == token,
        }
    }

    /// Whether these are its keys. Besides the server only the device itself knows `auth`.
    fn has_keys(&self, p256dh: &str, auth: &str) -> bool {
        use subtle::ConstantTimeEq as _;
        self.p256dh == p256dh && bool::from(self.auth.as_bytes().ct_eq(auth.as_bytes()))
    }
}

pub struct SubscriptionStore {
    path: PathBuf,
    subs: RwLock<HashMap<String, Subscription>>,
    /// Strictly increases for every new or changed registration, including one that reuses an
    /// endpoint after its earlier row was removed, so an in-flight GC cannot delete the replacement.
    next_generation: AtomicU64,
    /// Set while an in-memory change has not reached disk, so a later cleanup retries the save.
    pending_persist: std::sync::Arc<AtomicBool>,
    /// Per-endpoint dirty revisions: an endpoint is unsaved when its latest mutation revision is
    /// newer than the last successfully persisted one. Tracked independently of the store-wide
    /// flag so an unrelated save does not mark healthy subscriptions as unsaved.
    mutation_counter: std::sync::Arc<AtomicU64>,
    endpoint_dirty_revision: std::sync::Arc<std::sync::Mutex<HashMap<String, u64>>>,
    saved_mutation_revision: std::sync::Arc<AtomicU64>,
    /// Serializes persistence, held from the snapshot through the rename so a later snapshot
    /// cannot be overwritten by an older write. Owned into the blocking task so a cancelled
    /// caller cannot release it mid-write.
    persist_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Rows whose push service gave the address up, so that no page signs up the same dead address
    /// again. Changed only while `subs` is held for writing: an endpoint is never in both.
    retired: std::sync::Mutex<HashMap<String, StoredRow>>,
    /// Latest send result per endpoint. In memory only: it is diagnostic, and a restart
    /// resets it to "unknown" rather than writing the store file on every push.
    delivery: std::sync::Mutex<HashMap<String, DeliveryRecord>>,
}

/// Most recent delivery results for one endpoint, reported by `/api/push/status`.
#[derive(Clone, Default, Serialize, Debug, PartialEq)]
pub struct DeliveryRecord {
    pub last_success_at: Option<Timestamp>,
    pub last_failure_at: Option<Timestamp>,
    pub last_failure: Option<&'static str>,
}

/// One entry of the stored list.
#[derive(Serialize, Deserialize)]
struct StoredRow {
    #[serde(flatten)]
    sub: Subscription,
    /// Set when the push service gave the address up. An older aoe ignores it and takes the row for
    /// live; its next send there fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retired: Option<Retired>,
}

#[derive(Serialize, Deserialize)]
struct Retired {
    /// The outcome of the send that found out.
    reason: String,
    at: Timestamp,
}

impl Retired {
    fn record(&self) -> DeliveryRecord {
        use super::push_send::SendOutcome::{Gone, KeyMismatch};
        let key = self.reason == KeyMismatch.as_str();
        DeliveryRecord {
            last_success_at: None,
            last_failure_at: Some(self.at),
            last_failure: Some(if key { KeyMismatch } else { Gone }.as_str()),
        }
    }
}

/// Most retired rows kept. A forgotten one is found out again by the next message.
const MAX_RETIRED: usize = 100;

/// Short, stable name for one subscription. Its endpoint is a capability, so notification
/// tokens carry this instead of the endpoint itself.
pub fn device_id(endpoint: &str) -> String {
    sha256_token(endpoint)[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Short, stable name for one login session. A notification token is readable from any page
/// that calls `getNotifications()`, so it carries this instead of the `aoe_session` cookie
/// value.
pub fn login_binding(login: &str) -> String {
    sha256_token(login)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Short, stable name for the bearer token that authorized one subscription.
pub fn owner_binding(owner: &[u8; 32]) -> String {
    owner[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Short, stable name for one registration. A notification token carries this hash instead of
/// the raw per-registration id.
pub fn registration_binding(registration: &str) -> String {
    sha256_token(registration)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Random id for one registration, so a button minted before an unsubscribe or re-register
/// cannot resolve on the replacement row.
fn new_registration_id() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Create `target` fresh with private permissions before any sensitive bytes are written. An
/// existing temp file is removed first, so a reader that opened it cannot read what is written
/// next.
fn write_private_file(target: &Path, body: &str) -> anyhow::Result<()> {
    use std::io::Write;
    match std::fs::remove_file(target) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(target)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    Ok(())
}

impl SubscriptionStore {
    fn new(path: PathBuf, rows: Vec<StoredRow>) -> Self {
        let next_generation = rows
            .iter()
            .map(|row| row.sub.generation.saturating_add(1))
            .max()
            .unwrap_or(0);
        let (retired, live): (Vec<_>, Vec<_>) =
            rows.into_iter().partition(|row| row.retired.is_some());
        let live = live
            .into_iter()
            .map(|row| (row.sub.endpoint.clone(), row.sub));
        let retired = retired
            .into_iter()
            .map(|row| (row.sub.endpoint.clone(), row));
        Self {
            path,
            subs: RwLock::new(live.collect()),
            retired: std::sync::Mutex::new(retired.collect()),
            next_generation: AtomicU64::new(next_generation),
            pending_persist: std::sync::Arc::new(AtomicBool::new(false)),
            mutation_counter: std::sync::Arc::new(AtomicU64::new(0)),
            endpoint_dirty_revision: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            saved_mutation_revision: std::sync::Arc::new(AtomicU64::new(0)),
            persist_lock: Default::default(),
            delivery: Default::default(),
        }
    }

    /// Load the persisted rows, treating only an absent store as an empty one.
    pub fn load(path: PathBuf) -> anyhow::Result<Self> {
        let rows = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self::new(path, rows))
    }

    /// Startup retains its existing best-effort behavior; sign-out uses [`Self::load`] so a
    /// cleanup failure cannot masquerade as an already empty store.
    pub fn load_or_empty(path: PathBuf) -> Self {
        Self::load(path.clone()).unwrap_or_else(|_| Self::new(path, Vec::new()))
    }

    #[cfg(test)]
    fn has_unsaved_changes(&self) -> bool {
        self.pending_persist.load(Ordering::SeqCst)
    }

    /// Whether the given endpoint has a mutation that has not reached disk yet. Unlike the
    /// store-wide flag, this is scoped to the subscription that actually changed.
    pub fn has_unsaved_changes_for(&self, endpoint: &str) -> bool {
        let rev = self
            .endpoint_dirty_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(endpoint)
            .copied()
            .unwrap_or(0);
        rev > self.saved_mutation_revision.load(Ordering::SeqCst)
    }

    /// Whether any mutation (including a deletion) has not reached disk yet.
    fn has_unsaved_mutations(&self) -> bool {
        self.saved_mutation_revision.load(Ordering::SeqCst)
            < self.mutation_counter.load(Ordering::SeqCst)
    }

    fn mark_dirty(&self, endpoints: &[String]) {
        if endpoints.is_empty() {
            return;
        }
        // Allocate the revision while holding the dirty map lock, so revision publication and
        // map insertion cannot be reordered with a concurrent persist's prune.
        let mut map = self
            .endpoint_dirty_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rev = self.mutation_counter.fetch_add(1, Ordering::SeqCst) + 1;
        for endpoint in endpoints {
            // Never move an endpoint's dirty revision backwards.
            let entry = map.entry(endpoint.clone()).or_insert(0);
            if rev > *entry {
                *entry = rev;
            }
        }
    }

    pub async fn get(&self, endpoint: &str) -> Option<Subscription> {
        self.subs.read().await.get(endpoint).cloned()
    }

    /// Notes how a send to `sub` ended, unless another row took its address meanwhile.
    pub async fn record_delivery(
        &self,
        sub: &Subscription,
        outcome: super::push_send::SendOutcome,
    ) {
        // Held until it is noted, so that no other row can come in between.
        let subs = self.subs.read().await;
        let current = subs.get(&sub.endpoint);
        if current.is_some_and(|row| row.generation == sub.generation) {
            self.note_delivery(&sub.endpoint, outcome);
        }
    }

    fn note_delivery(&self, endpoint: &str, outcome: super::push_send::SendOutcome) {
        if outcome == super::push_send::SendOutcome::TooLarge {
            return; // the device takes the next, smaller message
        }
        let mut map = self.delivery.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.entry(endpoint.to_string()).or_default();
        let now = Timestamp::now();
        if outcome == super::push_send::SendOutcome::Delivered {
            rec.last_success_at = Some(now);
        } else {
            rec.last_failure_at = Some(now);
            rec.last_failure = Some(outcome.as_str());
        }
    }

    /// Whether a send may still go to `endpoint`, now or after a restart: a removal counts once it
    /// is saved.
    async fn is_registered(&self, endpoint: &str) -> bool {
        // Held for both, since a removal is marked as unsaved under the same lock.
        let subs = self.subs.read().await;
        subs.contains_key(endpoint) || self.has_unsaved_changes_for(endpoint)
    }

    /// The latest result, or why the address was retired.
    pub fn delivery(&self, endpoint: &str) -> Option<DeliveryRecord> {
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(retired) = retired.get(endpoint).and_then(|row| row.retired.as_ref()) {
            return Some(retired.record());
        }
        let map = self.delivery.lock().unwrap_or_else(|e| e.into_inner());
        map.get(endpoint).cloned()
    }

    /// Drops the records of removed subscriptions.
    fn forget_deliveries<'a>(&self, endpoints: impl IntoIterator<Item = &'a String>) {
        let mut map = self.delivery.lock().unwrap_or_else(|e| e.into_inner());
        for endpoint in endpoints {
            map.remove(endpoint);
        }
    }

    pub async fn snapshot(&self) -> Vec<Subscription> {
        self.subs.read().await.values().cloned().collect()
    }

    /// The subscription a notification token was minted for, if the device is still
    /// subscribed.
    pub async fn for_device(&self, device: &str) -> Option<Subscription> {
        self.subs
            .read()
            .await
            .values()
            .find(|s| device_id(&s.endpoint) == device)
            .cloned()
    }

    /// Drop the subscriptions of the login sessions in `sessions`.
    pub async fn drop_login_sessions(&self, sessions: &[String]) -> anyhow::Result<usize> {
        let ended: Vec<_> = sessions.iter().map(|id| Some(login_binding(id))).collect();
        self.drop_logins(&ended).await
    }

    /// The logins of retired rows.
    fn retired_logins(&self) -> HashSet<Option<String>> {
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        retired.values().map(|row| row.sub.login.clone()).collect()
    }

    /// Drops the rows bound to a login in `ended`, retired ones too: nothing of the device stays.
    async fn drop_logins(&self, ended: &[Option<String>]) -> anyhow::Result<usize> {
        let dropped = {
            let mut guard = self.subs.write().await;
            let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
            let dropped: Vec<String> = guard
                .values()
                .chain(retired.values().map(|row| &row.sub))
                .filter(|s| ended.contains(&s.login))
                .map(|s| s.endpoint.clone())
                .collect();
            for endpoint in &dropped {
                guard.remove(endpoint);
                retired.remove(endpoint);
            }
            drop(retired);
            self.forget_deliveries(&dropped);
            self.mark_dirty(&dropped);
            dropped
        };
        // Retry based on the latest mutation actually saved, including deletions: a write that
        // already held the lock can clear `pending_persist` after this call sets it but before
        // this call acquires the lock, and a cancelled or failed write leaves the deletion
        // unsaved. A queued cleanup whose write fails or is cancelled still has a mutation
        // newer than the last saved one, so a no-op retry persists it.
        if !dropped.is_empty()
            || self.has_unsaved_mutations()
            || self.pending_persist.load(Ordering::SeqCst)
        {
            self.persist().await?;
        }
        Ok(dropped.len())
    }

    /// Record the device behind a subscription when the dashboard that owns it
    /// asks for its status, binding subscriptions stored before device tracking.
    pub async fn bind_client(
        &self,
        endpoint: &str,
        token: &[u8; 32],
        login: Option<&str>,
        client: [u8; 32],
    ) -> anyhow::Result<bool> {
        let changed = {
            let mut guard = self.subs.write().await;
            match guard.get_mut(endpoint) {
                Some(s) if s.belongs_to(token, login) && s.client != Some(client) => {
                    s.client = Some(client);
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.mark_dirty(&[endpoint.to_string()]);
            self.persist().await?;
        }
        Ok(changed)
    }

    /// Stores a sign-up. False when its address was retired with the same keys: only new ones show
    /// that the device renewed it.
    pub async fn upsert(&self, mut sub: Subscription) -> anyhow::Result<bool> {
        let endpoint = sub.endpoint.clone();
        {
            let mut guard = self.subs.write().await;
            {
                let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
                if retired
                    .get(&endpoint)
                    .is_some_and(|row| row.sub.has_keys(&sub.p256dh, &sub.auth))
                {
                    return Ok(false);
                }
                retired.remove(&endpoint);
            }
            sub.generation = self.next_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(existing) = guard.get(&sub.endpoint) {
                sub.created_at = existing.created_at;
                // Decide the registration identity under this same write guard, so an
                // unsubscribe that retires the row between a lookup and the insert cannot
                // make this upsert revive the retired identity.
                if existing.owner_token_hash == sub.owner_token_hash
                    && existing.login == sub.login
                    && existing.p256dh == sub.p256dh
                    && existing.auth == sub.auth
                    && !existing.registration.is_empty()
                {
                    // Sends queued for the unchanged row stay valid.
                    sub.registration = existing.registration.clone();
                    sub.generation = existing.generation;
                }
            }
            guard.insert(sub.endpoint.clone(), sub);
            self.mark_dirty(std::slice::from_ref(&endpoint));
        }
        self.persist().await?;
        Ok(true)
    }

    pub async fn remove_if_owner(
        &self,
        endpoint: &str,
        token: &[u8; 32],
        login: Option<&str>,
        keys: Option<&SubscribeKeys>,
    ) -> anyhow::Result<bool> {
        let its_own = |row: &Subscription| {
            row.belongs_to(token, login)
                || keys.is_some_and(|keys| row.has_keys(&keys.p256dh, &keys.auth))
        };
        let removed = {
            let mut guard = self.subs.write().await;
            let removed = match guard.get(endpoint) {
                Some(s) if its_own(s) => guard.remove(endpoint).is_some(),
                Some(_) => false,
                // No owner is kept, and nobody gains anything by removing the mark.
                None => {
                    let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
                    retired.remove(endpoint).is_some()
                }
            };
            if removed {
                self.forget_deliveries([&endpoint.to_string()]);
                self.mark_dirty(&[endpoint.to_string()]);
            }
            removed
        };
        // Also when an earlier removal was not saved: a restart would bring the device back.
        if removed || self.has_unsaved_changes_for(endpoint) {
            self.persist().await?;
        }
        Ok(removed)
    }

    /// Removes a row that can't be used any more, gated on the generation counter so we don't wipe
    /// an entry whose owner, login or keys changed meanwhile.
    pub async fn gc_stale(&self, endpoint: &str, observed_generation: u64) -> anyhow::Result<bool> {
        self.remove_generation(endpoint, observed_generation, None)
            .await
    }

    /// `gc_stale` for an address that its push service gave up with `outcome`. The row goes and the
    /// mark comes in one step and in one save, so no other send's result can take its place.
    pub(super) async fn retire(
        &self,
        endpoint: &str,
        observed_generation: u64,
        outcome: super::push_send::SendOutcome,
    ) -> anyhow::Result<bool> {
        let retired = Retired {
            reason: outcome.as_str().to_string(),
            at: Timestamp::now(),
        };
        self.remove_generation(endpoint, observed_generation, Some(retired))
            .await
    }

    async fn remove_generation(
        &self,
        endpoint: &str,
        observed_generation: u64,
        retired: Option<Retired>,
    ) -> anyhow::Result<bool> {
        let removed = {
            let mut guard = self.subs.write().await;
            let current = guard
                .get(endpoint)
                .is_some_and(|row| row.generation == observed_generation);
            let row = current.then(|| guard.remove(endpoint)).flatten();
            let removed = row.is_some();
            if let (Some(sub), Some(retired)) = (row, retired) {
                self.keep_retired(sub, retired);
            }
            if removed {
                self.forget_deliveries([&endpoint.to_string()]);
                self.mark_dirty(&[endpoint.to_string()]);
            }
            removed
        };
        // Also when an earlier removal was not saved: a restart would bring the device back.
        if removed || self.has_unsaved_changes_for(endpoint) {
            self.persist().await?;
        }
        Ok(removed)
    }

    /// Keeps the address and its keys, which a new sign-up is compared with, and the login that the
    /// row ends with. An older aoe needs `origin` to find out by itself.
    fn keep_retired(&self, sub: Subscription, retired: Retired) {
        let mut rows = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        let row = StoredRow {
            sub: Subscription {
                owner_token_hash: [0; 32],
                user_agent: String::new(),
                created_at: retired.at,
                registration: String::new(),
                client: None,
                ..sub
            },
            retired: Some(retired),
        };
        rows.insert(row.sub.endpoint.clone(), row);
        if rows.len() > MAX_RETIRED {
            let oldest = rows
                .iter()
                .min_by_key(|(_, row)| row.retired.as_ref().map(|retired| retired.at))
                .map(|(endpoint, _)| endpoint.clone());
            if let Some(oldest) = oldest {
                rows.remove(&oldest);
            }
        }
    }

    async fn persist(&self) -> anyhow::Result<()> {
        // Mark pending before waiting for the lock so a writer cancelled while queued still
        // leaves its mutation recorded for a later retry.
        self.pending_persist.store(true, Ordering::SeqCst);
        // Own the guard in a blocking task so a cancelled caller cannot release it mid-write.
        let serialized = self.persist_lock.clone().lock_owned().await;
        // Load the mutation counter before cloning the rows: a mutation that marks dirty after
        // this load but is not in the snapshot below must not be counted as saved.
        let snapshot_mutation = self.mutation_counter.load(Ordering::SeqCst);
        let body = {
            let subs = self.subs.read().await;
            let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
            let live = subs.values().map(|sub| StoredRow {
                sub: sub.clone(),
                retired: None,
            });
            let live: Vec<StoredRow> = live.collect();
            let all: Vec<&StoredRow> = live.iter().chain(retired.values()).collect();
            serde_json::to_string_pretty(&all)?
        };
        let path = self.path.clone();
        let pending = self.pending_persist.clone();
        let saved_mutation = self.saved_mutation_revision.clone();
        let endpoint_dirty = self.endpoint_dirty_revision.clone();
        let mutation_counter = self.mutation_counter.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _serialized = serialized;
            let tmp = path.with_extension("json.tmp");
            write_private_file(&tmp, &body)?;
            std::fs::rename(&tmp, &path)?;
            saved_mutation.store(snapshot_mutation, Ordering::SeqCst);
            // Prune endpoints whose mutations are now saved, including removed ones, so the
            // map does not grow without bound.
            if let Ok(mut map) = endpoint_dirty.lock() {
                map.retain(|_, rev| *rev > snapshot_mutation);
            }
            // Clear the store-wide flag only when no mutation landed after this snapshot; a
            // later mutation re-sets it when its persist starts.
            if mutation_counter.load(Ordering::SeqCst) == snapshot_mutation {
                pending.store(false, Ordering::SeqCst);
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|error| anyhow::anyhow!("push store persist task failed: {error}"))?;
        result?;
        Ok(())
    }
}

// ── Module-level state ──────────────────────────────────────────────────────

/// The push feature's mutable state, owned by `AppState.push`.
pub struct PushState {
    pub vapid: VapidKeypair,
    pub expo: super::push_expo::Expo,
    pub store: SubscriptionStore,
    /// Random key used to sign notification action tokens, stored beside
    /// `push.vapid.json`. Kept separate from the VAPID keypair so a VAPID
    /// rotation does not invalidate in-flight action tokens and vice versa.
    pub action_key: [u8; 32],
    /// VAPID `sub:` claim identifying the sending application. Must be
    /// either `mailto:` or an `https://` URL per the spec. Not strongly
    /// validated by push endpoints in practice.
    pub subject: String,
    /// Shared `SEND_CONCURRENCY` budget across the consumer-driven
    /// (`fire_due_pushes`) and wake-fire (`fire_wake_fired_push`) fan-out
    /// paths, so a session with many subscribers cannot fan out beyond
    /// the gateway concurrency the consumer pipeline expects. The admin
    /// test-push handler (`send_one` in the `/api/push/test` route) is
    /// intentionally ungated since it is a one-shot user-triggered send.
    pub(super) send_semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    /// The same for the phone app, whose second try waits a few seconds: that must not hold up
    /// the browsers.
    phone_semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    /// Sessions the idle stop is stopping, whose notification stays.
    auto_stops: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The devices each notification tag was sent to since the daemon started.
    shown: std::sync::Mutex<HashMap<String, Shown>>,
    /// When each device's pushes that show nothing were sent, for `MAX_WITHDRAWALS`.
    silent: std::sync::Mutex<HashMap<String, Vec<i64>>>,
    /// Per plugin notification tag, the latest `seq` sent and the one the worker answered.
    plugin_prompts: tokio::sync::Mutex<HashMap<String, PluginPrompt>>,
}

#[derive(Default)]
struct PluginPrompt {
    latest: i64,
    answered: Option<i64>,
}

#[derive(Default)]
struct Shown {
    /// Each device's endpoint, with the `seq` of its latest notification.
    devices: HashMap<String, i64>,
    /// The highest `seq` a clear withdrew.
    cleared: Option<i64>,
    /// When the last clear came. Only some kinds count their `seq` in milliseconds.
    cleared_at: i64,
}

impl Shown {
    fn add(&mut self, endpoint: &str, seq: i64) {
        let latest = self.devices.entry(endpoint.to_string()).or_insert(seq);
        *latest = seq.max(*latest);
    }
}

/// How long a tag remembers its clear, for a sender that chose its `seq` before it.
const CLEAR_REMEMBERED_MS: i64 = 60_000;

/// Withdrawals per device in `WITHDRAWALS_MS`. Chrome shows a notice of its own and Firefox ends
/// the subscription after too many pushes that show nothing.
const MAX_WITHDRAWALS: usize = 5;
const WITHDRAWALS_MS: i64 = 24 * 60 * 60 * 1000;

/// VAPID `sub` claim (RFC 8292). Spec requires a `mailto:` or `https://`
/// URL but does not require deliverability; major push services do not
/// validate this for reachability in practice. We use the project's
/// public URL so providers that do care have somewhere real to reach.
pub const VAPID_SUBJECT: &str = "https://github.com/agent-of-empires/agent-of-empires";

/// Persisted subscription store file inside the app directory.
pub const SUBSCRIPTIONS_FILE: &str = "push.subscriptions.json";

fn is_false(value: &bool) -> bool {
    !*value
}

/// A response button a notification offers, so it can be handled without opening the
/// dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushAction {
    /// Stable identifier the service worker reports back (`allow`, `deny`, `answer`).
    pub action: String,
    pub title: String,
    /// Signed capability for this one approval or answer.
    pub token: String,
    /// A text-input action: the device shows a field and sends what was typed with the token.
    #[serde(default, skip_serializing_if = "is_false")]
    pub input: bool,
    /// Placeholder text for a text-input action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

/// Covers a notification answered while it is still on screen, and stays inside the
/// dashboard token's lifetime. The pending nonce is the real bound: once the request is
/// handled the token resolves to `pending_target_gone`.
pub const ACTION_TOKEN_TTL_SECS: i64 = 60 * 60;

/// A signed token longer than this would push the whole payload past what push services
/// accept, so the option that produced it is offered without a button instead.
pub const MAX_ACTION_TOKEN_BYTES: usize = 1024;

/// What a notification action resolves. Signed into the token so the service worker
/// cannot pick a different session, nonce, decision or answer.
///
/// `device` names the subscription the push went to, so a device that has since been
/// revoked can no longer redeem the button it was shown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionPayload {
    Approval {
        session: String,
        nonce: String,
        device: String,
        decision: ApprovalDecisionWire,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        /// A [`login_binding`] of the login that minted the button. An endpoint can be
        /// re-registered by a different login, and the old button must not resolve on the new
        /// one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<String>,
        /// An [`owner_binding`] of the token that authorized the subscription. A retired token's
        /// button must not resolve when the same endpoint registers under a replacement token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        /// A [`registration_binding`] of the row this button was minted for. A re-registered
        /// endpoint gets a new id, so a button from before the re-register cannot resolve.
        registration: String,
        exp: i64,
    },
    Answer {
        session: String,
        nonce: String,
        device: String,
        field: String,
        value: String,
        /// A [`login_binding`] of the login that minted the button.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<String>,
        /// An [`owner_binding`] of the token that authorized the subscription.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        /// A [`registration_binding`] of the row this button was minted for.
        registration: String,
        exp: i64,
    },
    /// A choice or text input of a plugin notification: `plugin.notify.action` reaches the
    /// plugin's worker with the plugin's own `tag` and this `action`.
    Plugin {
        plugin: String,
        tag: String,
        action: String,
        /// The `seq` of the notification that showed this button. A press on a replaced or
        /// cleared notification is refused.
        seq: i64,
        /// The action asks for typed text, which the POST body carries.
        #[serde(default)]
        input: bool,
        device: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        registration: String,
        exp: i64,
    },
}

impl ActionPayload {
    /// The Session an approval or answer is for; `None` for a plugin notification.
    pub fn session(&self) -> Option<&str> {
        match self {
            Self::Approval { session, .. } | Self::Answer { session, .. } => Some(session),
            Self::Plugin { .. } => None,
        }
    }

    pub fn device(&self) -> &str {
        match self {
            Self::Approval { device, .. }
            | Self::Answer { device, .. }
            | Self::Plugin { device, .. } => device,
        }
    }

    pub fn login(&self) -> Option<&str> {
        match self {
            Self::Approval { login, .. }
            | Self::Answer { login, .. }
            | Self::Plugin { login, .. } => login.as_deref(),
        }
    }

    pub fn owner(&self) -> Option<&str> {
        match self {
            Self::Approval { owner, .. }
            | Self::Answer { owner, .. }
            | Self::Plugin { owner, .. } => owner.as_deref(),
        }
    }

    pub fn registration(&self) -> &str {
        match self {
            Self::Approval { registration, .. }
            | Self::Answer { registration, .. }
            | Self::Plugin { registration, .. } => registration,
        }
    }
}

/// The supervisor call a verified capability stands for. Kept apart from the handler so the
/// token-to-request mapping is testable without a live agent.
#[derive(Clone, Debug, PartialEq)]
pub enum ActionRequest {
    Permission {
        nonce: String,
        decision: ApprovalDecisionWire,
        option_id: Option<String>,
    },
    Answer {
        nonce: String,
        field: String,
        value: String,
    },
}

impl ActionPayload {
    /// The agent supervisor request an approval or answer token stands for.
    pub fn into_request(self) -> Option<ActionRequest> {
        match self {
            Self::Approval {
                nonce,
                decision,
                option_id,
                ..
            } => Some(ActionRequest::Permission {
                nonce,
                decision,
                option_id,
            }),
            Self::Answer {
                nonce,
                field,
                value,
                ..
            } => Some(ActionRequest::Answer {
                nonce,
                field,
                value,
            }),
            Self::Plugin { .. } => None,
        }
    }
}

impl PushState {
    /// Mint a token for one inline response. The VAPID private key signs it with a
    /// domain tag, so a token is useless outside this endpoint.
    pub fn sign_action(&self, payload: &ActionPayload) -> Option<String> {
        let bytes = serde_json::to_vec(payload).ok()?;
        let encoded = base64_url_encode(&bytes);
        Some(format!(
            "{encoded}.{}",
            action_signature(&self.action_key, &encoded)
        ))
    }

    /// The payload of a token this daemon minted, if it is unexpired and untampered.
    pub fn verify_action(&self, token: &str) -> Option<ActionPayload> {
        let (encoded, signature) = token.split_once('.')?;
        if !crate::util::constant_time_eq(&action_signature(&self.action_key, encoded), signature) {
            return None;
        }
        let payload: ActionPayload =
            serde_json::from_slice(&base64_url_decode(encoded).ok()?).ok()?;
        let exp = match &payload {
            ActionPayload::Approval { exp, .. }
            | ActionPayload::Answer { exp, .. }
            | ActionPayload::Plugin { exp, .. } => *exp,
        };
        (exp >= Timestamp::now().as_unix_secs()).then_some(payload)
    }

    pub fn init(app_dir: &Path) -> anyhow::Result<Self> {
        let vapid = VapidKeypair::load_or_generate(&app_dir.join("push.vapid.json"))?;
        let action_key = load_or_generate_action_key(&app_dir.join("push.action.key.json"))?;
        let store = SubscriptionStore::load_or_empty(app_dir.join(SUBSCRIPTIONS_FILE));
        Ok(Self {
            vapid,
            expo: Default::default(),
            action_key,
            store,
            subject: VAPID_SUBJECT.to_string(),
            send_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(SEND_CONCURRENCY)),
            phone_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(SEND_CONCURRENCY)),
            auto_stops: Default::default(),
            shown: Default::default(),
            silent: Default::default(),
            plugin_prompts: Default::default(),
        })
    }

    fn send_slots(&self, sub: &Subscription) -> std::sync::Arc<tokio::sync::Semaphore> {
        match super::push_expo::token(&sub.endpoint) {
            Some(_) => self.phone_semaphore.clone(),
            None => self.send_semaphore.clone(),
        }
    }

    /// Marks the stop the idle stop is saving for `session_id`. The session's next status change
    /// takes the mark.
    /// Records the `seq` of a plugin notification or clear for `tag`. An answer to any earlier
    /// notification of that tag is then stale.
    pub(super) async fn note_plugin_prompt(&self, tag: &str, seq: i64) {
        let mut prompts = self.plugin_prompts.lock().await;
        let prompt = prompts.entry(tag.to_string()).or_default();
        if seq >= prompt.latest {
            prompt.latest = seq;
            prompt.answered = None;
        }
    }

    pub(super) fn expect_auto_stop(&self, session_id: &str) {
        let mut marks = self.auto_stops.lock().unwrap_or_else(|e| e.into_inner());
        marks.insert(session_id.to_string());
    }

    pub(super) fn take_auto_stop(&self, session_id: &str) -> bool {
        let mut marks = self.auto_stops.lock().unwrap_or_else(|e| e.into_inner());
        marks.remove(session_id)
    }

    /// Notes that `subs` are about to get a notification. False when a clear that covers its
    /// `seq` came first, so it must not be sent.
    pub(super) fn note_shown(&self, tag: &str, seq: i64, subs: &[Subscription]) -> bool {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let tag = shown.entry(tag.to_string()).or_default();
        if tag.cleared.is_some_and(|cleared| seq <= cleared) {
            return false;
        }
        // One without an origin gets no notification (`build_push_url`).
        for sub in subs.iter().filter(|sub| !sub.origin.is_empty()) {
            tag.add(&sub.endpoint, seq);
        }
        true
    }

    /// The devices whose notification of `tag` a clear with this `seq` withdraws, now forgotten.
    pub(super) fn take_shown(&self, tag: &str, seq: i64) -> HashMap<String, i64> {
        let now = Timestamp::now().as_millis();
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        shown
            .retain(|_, tag| !tag.devices.is_empty() || tag.cleared_at > now - CLEAR_REMEMBERED_MS);
        let tag = shown.entry(tag.to_string()).or_default();
        tag.cleared = tag.cleared.max(Some(seq));
        tag.cleared_at = now;
        let withdrawn = tag.devices.extract_if(|_, sent| *sent <= seq);
        withdrawn.collect()
    }

    /// Whether `message` may still go to the phone app at `endpoint`, and then notes it. False when
    /// a clear withdrew it or a newer one with its tag came first.
    fn note_for_app<T: Serialize>(&self, endpoint: &str, message: &T) -> bool {
        let message = serde_json::to_value(message).unwrap_or_default();
        let (Some(tag), Some(seq)) = (message["tag"].as_str(), message["seq"].as_i64()) else {
            return true;
        };
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let tag = shown.entry(tag.to_string()).or_default();
        if tag.cleared.is_some_and(|cleared| seq <= cleared)
            || tag
                .devices
                .get(endpoint)
                .is_some_and(|latest| seq < *latest)
        {
            return false;
        }
        tag.add(endpoint, seq);
        true
    }

    /// Remembers a device again whose clear failed, so a later one reaches it.
    fn put_back_shown(&self, tag: &str, endpoint: &str, seq: i64) {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        shown.entry(tag.to_string()).or_default().add(endpoint, seq);
    }

    /// Counts a push that shows nothing. False, and not counted, when `limited` and the device
    /// had its `MAX_WITHDRAWALS`.
    pub(super) fn count_silent(&self, endpoint: &str, limited: bool) -> bool {
        let now = Timestamp::now().as_millis();
        let mut silent = self.silent.lock().unwrap_or_else(|e| e.into_inner());
        silent.retain(|_, sent| {
            sent.retain(|at| *at > now - WITHDRAWALS_MS);
            !sent.is_empty()
        });
        let sent = silent.entry(endpoint.to_string()).or_default();
        if limited && sent.len() >= MAX_WITHDRAWALS {
            return false;
        }
        sent.push(now);
        true
    }

    /// Takes back the count of a push that did not arrive.
    fn uncount_silent(&self, endpoint: &str) {
        let mut silent = self.silent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sent) = silent.get_mut(endpoint) {
            sent.pop();
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn action_signature(key: &[u8; 32], encoded: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(b"aoe-push-action-v1.");
    mac.update(encoded.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn base64_url_encode(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64_url_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    URL_SAFE_NO_PAD.decode(s)
}

// ── Consumer task ───────────────────────────────────────────────────────────

/// Push-notification event types that the consumer can fire. Each
/// has its own server-wide default (in WebConfig) and a per-session
/// override (in Instance). The dwell requirement also varies by kind:
/// Waiting uses a longer dwell since Claude often pauses briefly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotificationEvent {
    Waiting,
    Idle,
    Error,
}

impl NotificationEvent {
    pub(crate) fn for_status(status: Status) -> Option<Self> {
        match status {
            Status::Waiting => Some(Self::Waiting),
            Status::Idle => Some(Self::Idle),
            Status::Error => Some(Self::Error),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Error => "error",
        }
    }

    pub(crate) fn dwell_ms(self) -> u64 {
        match self {
            Self::Waiting => DWELL_WAITING_MS,
            _ => DWELL_TERMINAL_MS,
        }
    }
}

/// Per-session timing state the consumer maintains to apply the dwell
/// requirement and the post-send cooldown per event type.
#[derive(Default)]
struct DwellState {
    /// When the session most recently entered Waiting. None if not
    /// currently waiting.
    waiting_since: Option<std::time::Instant>,
    /// When the session most recently entered Idle.
    idle_since: Option<std::time::Instant>,
    /// When the session most recently entered Error.
    error_since: Option<std::time::Instant>,
    /// Set while a Retry's `Starting` follows an `Error`: that error's `error_since`, `None`
    /// once it notified. A return to Error resumes it rather than arming a new one.
    error_before_start: Option<Option<std::time::Instant>>,
    /// The `since` of the candidate last put back, so a stale one is put back only once: a lagged
    /// receiver may never see the change that would settle it.
    put_back_since: Option<std::time::Instant>,
    /// Last time a push fired for this session (any event type). Used
    /// for a shared per-session cooldown: rapid-fire events like
    /// Error → brief Running → Error don't double-buzz.
    last_notified: Option<std::time::Instant>,
    /// The status notification last sent, with its `seq`, until it is withdrawn.
    shown: Option<(NotificationEvent, i64)>,
    /// Cached title for the payload body.
    title: String,
}

/// Max concurrent push sends. Caps the number of parallel outbound
/// HTTP requests the consumer will hold open; above this, sends queue
/// behind the semaphore and are processed in FIFO order.
pub const SEND_CONCURRENCY: usize = 8;

/// Subscriptions to notify when a dashboard device is active: only that device's
/// subscriptions when it has one, else every subscriber.
fn select_subscriptions_for_device(
    subs: Vec<Subscription>,
    active_client: Option<[u8; 32]>,
) -> Vec<Subscription> {
    let Some(client) = active_client else {
        return subs;
    };
    let targeted: Vec<Subscription> = subs
        .iter()
        .filter(|s| s.client == Some(client) && !s.origin.is_empty())
        .cloned()
        .collect();
    if targeted.is_empty() {
        subs
    } else {
        targeted
    }
}

/// Subscriptions to notify for a session push: the foreground dashboard's device
/// when it has a subscription, else every subscriber.
pub async fn subscriptions_for_session(
    state: &super::AppState,
    push: &PushState,
) -> Vec<Subscription> {
    let subs = live_subscriptions(push, &state.login_manager, push.store.snapshot().await).await;
    let active = state.active_web_client_within(std::time::Duration::from_secs(30));
    select_subscriptions_for_device(subs, active)
}

/// Apply status dwell and cooldown before dispatching push notifications.
pub async fn spawn_consumer(state: std::sync::Arc<super::AppState>) {
    if state.push.is_none() {
        return; // feature disabled, nothing to spawn
    }

    let work = state.runtime.work.clone();
    work.spawn("server.push_consumer", async move {
        let client = match super::push_send::build_client() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(target: "push", error = %e, "push: consumer failed to build reqwest client");
                return;
            }
        };
        let mut rx = state.status_tx.subscribe();
        let mut dwell: HashMap<String, DwellState> = HashMap::new();
        // Tracks the last suppression reason so we only log on transitions
        // (active → suppressed, suppressed → active, or reason flip),
        // instead of every 500ms tick while the dashboard is open.
        let mut last_suppress_reason: Option<&'static str> = None;

        // Interleave receiving status changes with polling the dwell map for sessions whose
        // dwell window has elapsed.
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                recv = rx.recv() => {
                    match recv {
                        Ok(change) => {
                            let id = change.instance_id.clone();
                            let auto_stop = state.push.as_ref().is_some_and(|p| p.take_auto_stop(&id));
                            let withdraw = withdrawn_by(&mut dwell, &change, auto_stop);
                            match withdraw {
                                Withdraw::Nothing => {}
                                Withdraw::All => clear_session_pushes(&state, &id),
                                Withdraw::Status(seq) => {
                                    let state = state.clone();
                                    let work = state.runtime.work.clone();
                                    work.spawn("server.push_clear_status", async move {
                                        fire_clear_push(&state, &session_tag(&id), &id, seq).await
                                    });
                                }
                            }
                            handle_status_change(&mut dwell, change)
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(target: "push", lagged = n, "push: consumer lagged, skipped events");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::info!(target: "push", "push: status channel closed, consumer exiting");
                            return;
                        }
                    }
                }
                _ = tick.tick() => {
                    fire_due_pushes(state.clone(), &client, &mut dwell, &mut last_suppress_reason).await;
                }
            }
        }
    });
}

/// The pushes `changes` send when every dwell and cooldown passes before the next change.
#[cfg(test)]
pub(crate) fn pushes_for_test(changes: Vec<StatusChange>) -> usize {
    let mut dwell: HashMap<String, DwellState> = HashMap::new();
    let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    let mut pushes = 0;
    for change in changes {
        handle_status_change(&mut dwell, change);
        pushes += due_events(&mut dwell, &crate::server::state::WebWatch::Nothing, later).len();
        dwell
            .values_mut()
            .for_each(|state| state.last_notified = None);
    }
    pushes
}

/// Tag of a session's status and wakeup notifications: a newer one replaces the older.
fn session_tag(session_id: &str) -> String {
    format!("session-{session_id}")
}

/// Its own tag, so a status notification does not replace the login request.
fn sandbox_login_tag(session_id: &str) -> String {
    format!("sandbox-login-{session_id}")
}

/// Which of a session's notifications a status change withdraws.
#[derive(Debug, PartialEq, Eq)]
enum Withdraw {
    Nothing,
    /// Its status notification, by a clear with this `seq`: above the notification's own, so a
    /// late copy is dropped too, and below that of a wakeup notification that replaced it.
    Status(i64),
    All,
}

fn withdrawn_by(
    dwell: &mut HashMap<String, DwellState>,
    change: &StatusChange,
    auto_stop: bool,
) -> Withdraw {
    if auto_stop && change.new == Status::Stopped {
        return Withdraw::Nothing;
    }
    let shown = dwell
        .get_mut(&change.instance_id)
        .map(|state| &mut state.shown);
    if matches!(change.new, Status::Stopped | Status::Deleting) {
        if let Some(shown) = shown {
            *shown = None;
        }
        return Withdraw::All;
    }
    let Some(shown) = shown else {
        return Withdraw::Nothing;
    };
    match *shown {
        // A Retry can still roll back to this error, which then sends no second notification.
        Some((NotificationEvent::Error, _))
            if matches!(change.new, Status::Error | Status::Starting) =>
        {
            Withdraw::Nothing
        }
        Some((_, seq)) => {
            *shown = None;
            Withdraw::Status(seq + 1)
        }
        None => Withdraw::Nothing,
    }
}

fn handle_status_change(dwell: &mut HashMap<String, DwellState>, change: StatusChange) {
    if change.boot_seed {
        return;
    }
    let resumes_a_stop = change.resumes_a_stop();
    let entry = dwell.entry(change.instance_id.clone()).or_default();
    entry.title = change.instance_title;
    entry.put_back_since = None;
    let now = std::time::Instant::now();
    // Exactly one `*_since` is set at a time.
    let resumed_error = match (change.old, change.new) {
        (Status::Error, Status::Starting) => {
            entry.error_before_start = Some(entry.error_since);
            None
        }
        // Only a rollback resumes the earlier error's dwell; any other launch failure is new.
        (Status::Starting, Status::Error) => entry
            .error_before_start
            .take()
            .filter(|_| change.restores_prior),
        _ => {
            entry.error_before_start = None;
            None
        }
    };
    entry.waiting_since = None;
    entry.idle_since = None;
    entry.error_since = None;
    match change.new {
        Status::Waiting => entry.waiting_since = Some(now),
        Status::Idle if !resumes_a_stop => entry.idle_since = Some(now),
        Status::Error => entry.error_since = resumed_error.unwrap_or(Some(now)),
        _ => {}
    }
    // Drop entries for transitions into Stopped/Deleting so the map doesn't grow forever in
    // long-running servers that create and destroy many sessions. An idle stop keeps the entry
    // of the notification it leaves up.
    if matches!(change.new, Status::Stopped | Status::Deleting) && entry.shown.is_none() {
        dwell.remove(&change.instance_id);
    }
}

/// Title and body prefix of a status push; `agent` is the session's agent display name.
fn status_push_text(event: NotificationEvent, agent: Option<&str>) -> (String, &'static str) {
    match event {
        NotificationEvent::Waiting => (
            format!("{} is waiting", agent.unwrap_or("Agent")),
            "Waiting for input",
        ),
        NotificationEvent::Idle => ("Session finished".to_string(), "Agent is idle"),
        NotificationEvent::Error => ("Session error".to_string(), "Agent errored"),
    }
}

/// Resolve whether a given event type should fire for a given instance,
/// combining server-wide defaults with per-session overrides.
fn should_fire(
    event: NotificationEvent,
    web: &crate::session::config::WebConfig,
    instance: Option<&crate::session::Instance>,
) -> bool {
    let (global, override_val) = match event {
        NotificationEvent::Waiting => (
            web.notify_on_waiting,
            instance.and_then(|i| i.notify_on_waiting),
        ),
        NotificationEvent::Idle => (web.notify_on_idle, instance.and_then(|i| i.notify_on_idle)),
        NotificationEvent::Error => (
            web.notify_on_error,
            instance.and_then(|i| i.notify_on_error),
        ),
    };
    override_val.unwrap_or(global)
}

/// A status event can sit in the dwell map while a concurrent user action
/// trashes its session. The status poller also sees a deliberately torn-down
/// tmux pane briefly. Check the current row before delivery so neither race
/// can turn a trashed session into a false "errored" notification.
fn notification_matches_live_instance(
    event: NotificationEvent,
    instance: &crate::session::Instance,
) -> bool {
    if instance.is_trashed() {
        return false;
    }
    matches!(
        (event, instance.status),
        (NotificationEvent::Waiting, Status::Waiting)
            | (NotificationEvent::Idle, Status::Idle)
            | (NotificationEvent::Error, Status::Error)
    )
}

/// A notification whose dwell elapsed, with what selecting it consumed.
struct Due {
    id: String,
    title: String,
    event: NotificationEvent,
    since: std::time::Instant,
    last_notified: Option<std::time::Instant>,
}

/// Puts back what `due` consumed: the cooldown it started, as nothing was sent, and its dwell
/// once, as if never selected.
fn put_back(dwell: &mut HashMap<String, DwellState>, due: Due) {
    let Some(state) = dwell.get_mut(&due.id) else {
        return;
    };
    state.last_notified = due.last_notified;
    if state.put_back_since.replace(due.since) == Some(due.since) {
        return;
    }
    match due.event {
        NotificationEvent::Waiting => state.waiting_since = Some(due.since),
        NotificationEvent::Idle => state.idle_since = Some(due.since),
        NotificationEvent::Error => state.error_since = Some(due.since),
    }
}

/// The notifications whose dwell has elapsed at `now`, with those sessions disarmed. A session
/// a foreground window already shows (`web_watch`) is skipped with its dwell still armed, so it
/// fires once no window covers it.
fn due_events(
    dwell: &mut HashMap<String, DwellState>,
    web_watch: &super::state::WebWatch,
    now: std::time::Instant,
) -> Vec<Due> {
    let mut to_fire = Vec::new();
    for (id, state) in dwell.iter_mut() {
        if web_watch.covers(id) {
            continue;
        }
        // Cooldown gates ALL event types for this session.
        if let Some(last) = state.last_notified {
            if now.duration_since(last).as_millis() < COOLDOWN_MS as u128 {
                continue;
            }
        }

        // Evaluate each event in priority order.
        let checks = [
            (NotificationEvent::Waiting, state.waiting_since),
            (NotificationEvent::Error, state.error_since),
            (NotificationEvent::Idle, state.idle_since),
        ];
        for (event, since_opt) in checks {
            let Some(since) = since_opt else { continue };
            if now.duration_since(since).as_millis() < event.dwell_ms() as u128 {
                continue;
            }
            to_fire.push(Due {
                id: id.clone(),
                title: state.title.clone(),
                event,
                since,
                last_notified: state.last_notified.replace(now),
            });
            state.waiting_since = None;
            state.idle_since = None;
            state.error_since = None;
            break;
        }
    }
    to_fire
}

async fn fire_due_pushes(
    app_state: std::sync::Arc<super::AppState>,
    client: &reqwest::Client,
    dwell: &mut HashMap<String, DwellState>,
    last_suppress_reason: &mut Option<&'static str>,
) {
    let Some(push) = app_state.push.as_ref() else {
        return; // feature disabled, nothing to do
    };
    let push = push.clone();

    // Suppress pushes when the user is actively using aoe (TUI or web dashboard).
    // Focus-mode windows only cover their own session; the others still fire.
    let web_watch = app_state.web_watch_within(std::time::Duration::from_secs(30));
    let suppress_reason = if crate::session::is_tui_active(std::time::Duration::from_secs(30)) {
        Some("TUI is active")
    } else if web_watch == super::state::WebWatch::Everything {
        Some("web dashboard is active")
    } else {
        None
    };
    // Only log on transitions.
    if suppress_reason != *last_suppress_reason {
        match (*last_suppress_reason, suppress_reason) {
            (None, Some(reason)) => {
                tracing::debug!(target: "push", "push: suppressed, {}", reason)
            }
            (Some(_), Some(reason)) => {
                tracing::debug!(target: "push", "push: suppression reason changed to {}", reason)
            }
            (Some(prev), None) => {
                tracing::debug!(target: "push", "push: resumed (was suppressed: {})", prev)
            }
            (None, None) => {}
        }
        *last_suppress_reason = suppress_reason;
    }
    if suppress_reason.is_some() {
        return;
    }

    let to_fire = due_events(dwell, &web_watch, std::time::Instant::now());
    if to_fire.is_empty() {
        return;
    }

    // Comparable with clear seqs so a delayed clear cannot close a newer alert
    // and a delayed status push cannot resurrect a cleared one. Before the snapshot, so the clear
    // of a session archived or trashed after it covers this.
    let seq = crate::time::Timestamp::now().as_millis();

    // Snapshot instances once; fire_due_pushes holds no locks across
    // the tokio::spawn boundary below.
    let instances = app_state.instances.read().await.clone();
    let profiles = app_state.canonical_metadata.read().await.profiles.clone();
    let web_config = app_state.web_config.clone();

    // An archive or delete of a stopped session brings no status change that would drop its entry.
    let listed: std::collections::HashSet<&str> = instances
        .iter()
        .filter(|i| !i.is_archived() && !i.is_trashed())
        .map(|i| i.id.as_str())
        .collect();
    dwell.retain(|id, _| listed.contains(id.as_str()));

    for due in to_fire {
        let (instance_id, instance_title, event) = (due.id.clone(), due.title.clone(), due.event);
        // A session that vanished while its timer ran would get a link to a 404.
        let Some(instance) = instances
            .iter()
            .find(|i| i.id == instance_id && !i.is_archived())
        else {
            continue;
        };
        if !notification_matches_live_instance(event, instance) {
            // The row moved on before its change reached this consumer, such as a Retry's
            // Starting over an Error: the candidate stays pending so that change decides it.
            if !instance.is_trashed() {
                put_back(dwell, due);
            }
            continue;
        }
        if !should_fire(event, &web_config, Some(instance))
            || super::state::hidden_in(instance, &profiles)
        {
            continue;
        }

        // Acp approval and question pushes are dispatched from
        // `acp_event_listener` with their own tags after the configured response
        // window, and bypass the TUI/web active-session suppression.
        if event == NotificationEvent::Waiting
            && (!app_state
                .acp_event_store
                .unresolved_approval_nonces(&instance_id)
                .is_empty()
                || !app_state
                    .acp_event_store
                    .unresolved_elicitation_nonces(&instance_id)
                    .is_empty())
        {
            continue;
        }

        let (title, body_prefix) = status_push_text(event, agent_display_name(instance).as_deref());
        let body = if instance_title.is_empty() {
            body_prefix.to_string()
        } else {
            format!("{}: {}", body_prefix, instance_title)
        };
        let path = format!("/session/{}", instance_id);
        let tag = session_tag(&instance_id);
        if let Some(state) = dwell.get_mut(&instance_id) {
            state.shown = Some((event, seq));
        }
        let work = app_state.runtime.work.clone();
        let inner_work = work.clone();
        let app_state = app_state.clone();
        let push = push.clone();
        let client = client.clone();
        work.spawn("server.push_due", async move {
            let subs = subscriptions_for_session(&app_state, &push).await;
            if subs.is_empty() || !push.note_shown(&tag, seq, &subs) {
                return;
            }
            tracing::info!(
                target: "push",
                session = %instance_id,
                event = ?event,
                subs = subs.len(),
                "status push fired"
            );
            for sub in subs {
                let Some(url) = build_push_url(&sub, &path) else {
                    continue;
                };
                let permit_sem = push.send_slots(&sub);
                let client = client.clone();
                let push = push.clone();
                let payload_clone = serde_json::json!({
                    "title": title.clone(),
                    "body": body.clone(),
                    "url": url,
                    "tag": tag.clone(),
                    "session_id": instance_id.clone(),
                    "seq": seq,
                });
                let login = app_state.login_manager.clone();
                inner_work.spawn("server.push_send", async move {
                    let Ok(_permit) = permit_sem.acquire_owned().await else {
                        return;
                    };
                    deliver(&push, &login, &client, &sub, &payload_clone, PUSH_TTL_SECS).await;
                });
            }
        });
    }
}

/// Fire a one-shot push notification when a structured view session's pending
/// `ScheduleWakeup` actually triggers. Called from the structured view event
/// listener when a `UserPromptSent` arrives while a `WakeupScheduled`
/// is the most recent un-fired wakeup for the session. Bypasses the
/// dwell/cooldown machinery the status-change consumer uses because
/// the wake fire is already a discrete event, not a sticky state.
///
/// Respects the same active-use suppression as `fire_due_pushes` (TUI
/// open within the last 30s OR a web window showing this session active
/// within 30s),
/// and the server-wide `web.notify_on_wake_fire` opt-out. See #1091.
pub async fn fire_wake_fired_push(
    state: std::sync::Arc<super::AppState>,
    session_id: &str,
    session_title: &str,
    reason: Option<&str>,
) {
    let Some(push) = state.push.as_ref().cloned() else {
        return;
    };
    let web_config = state.web_config.clone();
    if !web_config.notifications_enabled
        || !web_config.notify_on_wake_fire
        || state.session_hidden(session_id).await
    {
        return;
    }
    if crate::session::is_tui_active(std::time::Duration::from_secs(30)) {
        tracing::debug!(
            target: "push.wake_fired",
            session = %session_id,
            "suppressed: TUI is active"
        );
        return;
    }
    if state
        .web_watch_within(std::time::Duration::from_secs(30))
        .covers(session_id)
    {
        tracing::debug!(
            target: "push.wake_fired",
            session = %session_id,
            "suppressed: web dashboard is active"
        );
        return;
    }

    // Before the wait, so a clear made meanwhile covers it.
    let seq = wake_seq();
    let subs = subscriptions_for_session(&state, &push).await;
    if subs.is_empty() {
        return;
    }
    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                target: "push.wake_fired",
                "failed to build reqwest client: {e}"
            );
            return;
        }
    };

    if !push.note_shown(&session_tag(session_id), seq, &subs) {
        return;
    }
    let path = format!("/session/{}", session_id);

    for sub in subs {
        let Some(url) = build_push_url(&sub, &path) else {
            continue;
        };
        let client = client.clone();
        let push = push.clone();
        let permit_sem = push.send_slots(&sub);
        let payload = wake_fired_payload(session_id, session_title, reason, &url, seq);
        let login = state.login_manager.clone();
        state.runtime.work.spawn("server.wake_push", async move {
            let Ok(_permit) = permit_sem.acquire_owned().await else {
                return;
            };
            deliver(&push, &login, &client, &sub, &payload, PUSH_TTL_SECS).await;
        });
    }
}

/// Keeps a wakeup notification when the status notification it replaces is withdrawn as the session
/// wakes: above that clear, which is one above a notification sent up to this very millisecond.
fn wake_seq() -> i64 {
    Timestamp::now().as_millis() + 2
}

fn wake_fired_payload(
    session_id: &str,
    session_title: &str,
    reason: Option<&str>,
    url: &str,
    seq: i64,
) -> serde_json::Value {
    let body_suffix = if session_title.is_empty() {
        String::new()
    } else {
        format!(": {}", session_title)
    };
    let body = match reason {
        Some(r) if !r.is_empty() => format!("Agent resumed{}: {}", body_suffix, r),
        _ => format!("Agent resumed{}", body_suffix),
    };
    serde_json::json!({
        "title": "Scheduled wakeup fired",
        "body": body,
        "url": url,
        "tag": session_tag(session_id),
        "session_id": session_id,
        "seq": seq,
    })
}

/// Pushes each "sandbox login required" notice (at most one per episode). `notices` is
/// subscribed before the startup producers run, so no hold's notice is missed.
pub(crate) async fn spawn_login_required_consumer(
    state: std::sync::Arc<super::AppState>,
    notices: tokio::sync::mpsc::UnboundedReceiver<super::sandbox_login::LoginRequiredNotice>,
) {
    if state.push.is_none() {
        return;
    }
    let work = state.runtime.work.clone();
    work.spawn("server.sandbox_login_push_consumer", async move {
        let shutdown = state.shutdown.clone();
        super::sandbox_login::forward_notices(notices, &shutdown, |notice| {
            let state = state.clone();
            async move { fire_sandbox_login_push(state, &notice.session_id, &notice.tool).await }
        })
        .await;
    });
}

/// What the "sandbox login required" push shows and where it leads.
#[derive(Debug, PartialEq, Eq)]
struct SandboxLoginPush {
    title: &'static str,
    body: String,
    path: String,
    tag: String,
}

impl SandboxLoginPush {
    /// Names the agent and the session; the session by its id when it has no title (or is gone).
    fn new(session_id: &str, tool: &str, session_title: Option<&str>) -> Self {
        let name = session_title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(session_id);
        Self {
            title: "Sandbox login required",
            body: format!("Log in {tool} to continue: {name}"),
            path: format!("/session/{session_id}"),
            tag: sandbox_login_tag(session_id),
        }
    }

    /// `seq` orders it against the clears of its tag, in whichever order they arrive.
    fn payload(&self, session_id: &str, url: &str, seq: i64) -> serde_json::Value {
        serde_json::json!({
            "title": self.title,
            "body": self.body,
            "url": url,
            "tag": self.tag,
            "session_id": session_id,
            "seq": seq,
        })
    }
}

/// Fire the one push of a login-needed episode for the unattended session `session_id`.
pub async fn fire_sandbox_login_push(
    state: std::sync::Arc<super::AppState>,
    session_id: &str,
    tool: &str,
) {
    let seq = Timestamp::now().as_millis();
    let Some(push) = state.push.as_ref().cloned() else {
        return;
    };
    // The login may exist by the time the notice is handled.
    if !state.session_service.sandbox_login.is_held(session_id) {
        return;
    }
    if !state.web_config.notifications_enabled || state.session_hidden(session_id).await {
        return;
    }
    if crate::session::is_tui_active(std::time::Duration::from_secs(30)) {
        tracing::debug!(target: "push.sandbox_login", session = %session_id, "suppressed: TUI is active");
        return;
    }
    if state
        .web_watch_within(std::time::Duration::from_secs(30))
        .covers(session_id)
    {
        tracing::debug!(target: "push.sandbox_login", session = %session_id, "suppressed: web dashboard is active");
        return;
    }
    let subs = subscriptions_for_session(&state, &push).await;
    if subs.is_empty() {
        return;
    }
    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(target: "push.sandbox_login", "failed to build reqwest client: {e}");
            return;
        }
    };
    let title = state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == session_id)
        .map(|i| i.title.clone());
    let content = SandboxLoginPush::new(session_id, tool, title.as_deref());
    if !push.note_shown(&content.tag, seq, &subs) {
        return;
    }

    for sub in subs {
        let Some(url) = build_push_url(&sub, &content.path) else {
            continue;
        };
        let client = client.clone();
        let push = push.clone();
        let permit_sem = push.send_slots(&sub);
        let payload = content.payload(session_id, &url, seq);
        let login = state.login_manager.clone();
        state
            .runtime
            .work
            .spawn("server.sandbox_login_push", async move {
                let Ok(_permit) = permit_sem.acquire_owned().await else {
                    return;
                };
                deliver(&push, &login, &client, &sub, &payload, PUSH_TTL_SECS).await;
            });
    }
}

/// Drop subscriptions whose login is gone before any sender can use them. An unbound row is
/// stale on a passphrase daemon, and a binding is stale when its session is no longer live.
/// Without a passphrase no login sessions are loaded, so bindings are ignored. When the login
/// store could not be read at start, a bound row is skipped, and kept until a sign-in replaces
/// that store or a later start can read it. Retired rows end with their login in the same way.
pub(crate) async fn live_subscriptions(
    push: &PushState,
    login: &super::login::LoginManager,
    subs: Vec<Subscription>,
) -> Vec<Subscription> {
    if !login.is_enabled() {
        return subs;
    }
    let mut live = Vec::with_capacity(subs.len());
    for sub in subs {
        let (is_live, stale) = match sub.login.as_deref() {
            Some(bound) => {
                let is_live = login.binding_live(bound).await;
                (is_live, !is_live && login.knows_every_login())
            }
            None => (false, true),
        };
        if is_live {
            live.push(sub);
        } else if stale {
            match push.store.gc_stale(&sub.endpoint, sub.generation).await {
                Ok(true) => {
                    tracing::info!(target: "push", "dropped a subscription without a live login")
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(target: "push", error = %error, "prune stale subscription")
                }
            }
        }
    }
    let mut ended = Vec::new();
    for bound in push.store.retired_logins() {
        let is_live = match &bound {
            Some(bound) => login.binding_live(bound).await || !login.knows_every_login(),
            None => false,
        };
        if !is_live {
            ended.push(bound);
        }
    }
    if !ended.is_empty() {
        if let Err(error) = push.store.drop_logins(&ended).await {
            tracing::warn!(target: "push", error = %error, "prune retired subscriptions");
        }
    }
    live
}

/// Whether the recipient observed before a queue wait is still the stored row and, on a
/// passphrase daemon, still belongs to a live login.
pub(crate) async fn subscription_is_current(
    push: &PushState,
    login: &super::login::LoginManager,
    observed: &Subscription,
) -> bool {
    // Held through the login check, so the row cannot be removed while that waits.
    let rows = push.store.subs.read().await;
    let Some(current) = rows.get(&observed.endpoint) else {
        return false;
    };
    if current.generation != observed.generation
        || current.login != observed.login
        || current.registration != observed.registration
    {
        return false;
    }
    !login.is_enabled()
        || match current.login.as_deref() {
            Some(bound) => login.binding_live(bound).await,
            None => false,
        }
}

/// Build an absolute URL for a push payload by joining the
/// subscription's recorded origin with a leading-slash path. Returns
/// `None` for legacy subscriptions with no origin recorded (predate
/// #1188): the caller should skip those entries and rely on the
/// re-subscribe affordance in the UI to refresh the entry.
///
/// One info log per call site fires once we hit an empty-origin
/// subscription so the operator can see why pushes are being dropped.
pub fn build_push_url(sub: &Subscription, path: &str) -> Option<String> {
    if sub.origin.is_empty() {
        tracing::info!(
            target: "push",
            "skipping push: subscription has no origin, ask user to re-subscribe (#1188)"
        );
        return None;
    }
    let origin = sub.origin.trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{}", path)
    };
    Some(format!("{origin}{path}"))
}

/// Withdraw, in the background, every notification sent until now of a session that stopped, or was
/// archived, trashed or deleted.
pub fn clear_session_pushes(state: &std::sync::Arc<super::AppState>, session_id: &str) {
    // Above a wakeup made up to this very millisecond.
    let seq = wake_seq() + 1;
    let (state, id) = (state.clone(), session_id.to_string());
    let work = state.runtime.work.clone();
    work.spawn("server.push_clear_session", async move {
        let (status, login) = (session_tag(&id), sandbox_login_tag(&id));
        tokio::join!(
            fire_clear_push(&state, &status, &id, seq),
            fire_clear_push(&state, &login, &id, seq),
        );
    });
}

/// Withdraw the login request, sent up to `seq`, of a session that no longer waits for the login.
pub async fn clear_sandbox_login_push(
    state: &std::sync::Arc<super::AppState>,
    session_id: &str,
    seq: i64,
) {
    fire_clear_push(state, &sandbox_login_tag(session_id), session_id, seq).await;
}

/// Send a clear (retract) push for `tag` to the devices that got a notification of it up to `seq`,
/// Apple's left out. Browsers limit pushes that show nothing, so no other device gets one, and a
/// device that had its `MAX_WITHDRAWALS` keeps the notification.
async fn fire_clear_push(
    state: &std::sync::Arc<super::AppState>,
    tag: &str,
    session_id: &str,
    seq: i64,
) {
    let Some(push) = state.push.as_ref().cloned() else {
        return;
    };
    if !state.push_enabled {
        return;
    }
    let shown = push.take_shown(tag, seq);
    if shown.is_empty() {
        return;
    }
    let mut subs = push.store.snapshot().await;
    subs.retain(|sub| shown.contains_key(&sub.endpoint) && accepts_silent_push(sub));
    let subs = live_subscriptions(&push, &state.login_manager, subs).await;
    if subs.is_empty() {
        return;
    }
    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(_) => return,
    };
    for sub in subs {
        let permit = push.send_semaphore.clone().acquire_owned().await;
        let Ok(permit) = permit else {
            return;
        };
        // Before the send, since several clears run side by side.
        if !push.count_silent(&sub.endpoint, true) {
            continue;
        }
        let payload = serde_json::json!({
            "kind": "clear",
            "tag": tag,
            "seq": seq,
            "session_id": session_id,
            "toast": false,
        });
        let outcome = deliver(
            &push,
            &state.login_manager,
            &client,
            &sub,
            &payload,
            PUSH_TTL_SECS,
        )
        .await;
        if outcome != super::push_send::SendOutcome::Delivered {
            push.uncount_silent(&sub.endpoint);
        }
        if outcome == super::push_send::SendOutcome::Failed {
            push.put_back_shown(tag, &sub.endpoint, shown[&sub.endpoint]);
        }
        drop(permit);
    }
}

/// Apple's push service (Safari and iOS home screen apps). WebKit revokes a subscription
/// after a few pushes that show no notification, so silent retract pushes must skip it.
pub fn is_apple_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h == "push.apple.com" || h.ends_with(".push.apple.com"))
        })
        .unwrap_or(false)
}

/// Whether a push that the service worker handles without showing anything may go to
/// this subscription. Everything sent through Expo shows at least its neutral text.
pub fn accepts_silent_push(sub: &Subscription) -> bool {
    super::push_expo::token(&sub.endpoint).is_none() && !is_apple_endpoint(&sub.endpoint)
}

/// Send one push. When Expo can't take one for the phone app, try once more, with every check
/// again.
pub async fn deliver<T: Serialize>(
    push: &PushState,
    login: &super::login::LoginManager,
    client: &reqwest::Client,
    sub: &Subscription,
    payload: &T,
    ttl_secs: u32,
) -> super::push_send::SendOutcome {
    let may = std::future::ready(true);
    deliver_while(push, login, client, sub, payload, ttl_secs, may).await
}

/// Like `deliver`, for a message that something else can hold back too: `still_may` is asked
/// before the second try.
pub async fn deliver_while<T: Serialize>(
    push: &PushState,
    login: &super::login::LoginManager,
    client: &reqwest::Client,
    sub: &Subscription,
    payload: &T,
    ttl_secs: u32,
    still_may: impl std::future::Future<Output = bool>,
) -> super::push_send::SendOutcome {
    let to_app = super::push_expo::token(&sub.endpoint).is_some();
    // The app gets no clears and shows what comes last, so an outdated message would stay there.
    if to_app && !push.note_for_app(&sub.endpoint, payload) {
        return super::push_send::SendOutcome::Failed;
    }
    let outcome = deliver_once(push, login, client, sub, payload, ttl_secs).await;
    if outcome != super::push_send::SendOutcome::Failed || !to_app {
        return outcome;
    }
    if !push.expo.may_retry().await
        || !still_may.await
        || !push.note_for_app(&sub.endpoint, payload)
    {
        return outcome;
    }
    deliver_once(push, login, client, sub, payload, ttl_secs).await
}

/// Send each device its message, side by side: one whose push service is slow holds up no other.
/// `silent` messages show nothing, so each that arrives is counted.
pub async fn deliver_all<T: Serialize>(
    push: &PushState,
    login: &super::login::LoginManager,
    client: &reqwest::Client,
    messages: Vec<(Subscription, T)>,
    ttl_secs: u32,
    silent: bool,
) {
    use futures_util::StreamExt;
    futures_util::stream::iter(messages)
        .for_each_concurrent(SEND_CONCURRENCY, |(sub, payload)| async move {
            let outcome = deliver(push, login, client, &sub, &payload, ttl_secs).await;
            if silent && outcome == super::push_send::SendOutcome::Delivered {
                push.count_silent(&sub.endpoint, false);
            }
        })
        .await;
}

/// Send one push, record its outcome, and drop the subscription when the push service
/// says it can never be delivered. Skips a device removed or signed out since the caller read
/// the list.
async fn deliver_once<T: Serialize>(
    push: &PushState,
    login: &super::login::LoginManager,
    client: &reqwest::Client,
    sub: &Subscription,
    payload: &T,
    ttl_secs: u32,
) -> super::push_send::SendOutcome {
    if !subscription_is_current(push, login, sub).await {
        return super::push_send::SendOutcome::Gone;
    }
    let outcome = super::push_send::send_one(client, push, sub, payload, ttl_secs).await;
    tracing::debug!(target: "push", status = outcome.as_str(), "push delivered");
    if outcome.is_dead() {
        let store = &push.store;
        match store.retire(&sub.endpoint, sub.generation, outcome).await {
            Ok(true) => tracing::info!(target: "push", "dead push subscription removed"),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(target: "push", "Failed to GC stale push subscription: {e}")
            }
        }
    } else {
        push.store.record_delivery(sub, outcome).await;
    }
    outcome
}

pub fn sha256_token(token: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

// ── HTTP handlers ───────────────────────────────────────────────────────────

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use std::sync::Arc;

use super::auth::AuthenticatedTokenHash;
use super::AppState;

/// Body accepted by POST /api/push/subscribe. Mirrors the browser's
/// `PushSubscription.toJSON()` output.
#[derive(Deserialize)]
pub struct SubscribeBody {
    pub endpoint: String,
    pub keys: SubscribeKeys,
}

#[derive(Deserialize)]
pub struct SubscribeKeys {
    pub p256dh: String,
    pub auth: String,
}

#[derive(Deserialize)]
pub struct EndpointBody {
    pub endpoint: String,
}

#[derive(Deserialize)]
pub struct UnsubscribeBody {
    pub endpoint: String,
    /// The device's own. They let it go also when its row belongs to an earlier login or token.
    pub keys: Option<SubscribeKeys>,
}

/// Body accepted by POST /api/push/action: the signed capability carried by one
/// notification button, with the typed text for a text-input action.
#[derive(Deserialize)]
pub struct ActionBody {
    pub token: String,
    #[serde(default)]
    pub text: Option<String>,
}

/// Most characters a plugin notification's text reply may carry.
const MAX_PLUGIN_REPLY_CHARS: usize = 2000;
/// The worker notification a plugin gets when a device answers one of its notifications.
const PLUGIN_NOTIFICATION_ACTION_METHOD: &str = "plugin.notify.action";

#[derive(Serialize)]
pub struct TestResult {
    pub delivered: u32,
    pub failed: u32,
    pub gone: u32,
    /// The failure outcome, e.g. `key-mismatch`, when nothing was delivered.
    pub reason: Option<&'static str>,
}

/// Names the subscription that `/api/push/status` is asked about.
const ENDPOINT_HEADER: &str = "x-aoe-push-endpoint";

#[derive(Deserialize)]
pub struct StatusQuery {
    /// The phone app asks this way when it removes a server.
    pub endpoint: Option<String>,
}

/// GET /api/push/status Tells the client whether the feature is enabled server-wide, the
/// VAPID public key, and, given an endpoint, what the server knows about that subscription.
pub async fn get_status(
    State(state): State<Arc<AppState>>,
    auth: Option<Extension<AuthenticatedTokenHash>>,
    session: Option<Extension<super::auth::AuthenticatedBrowserSession>>,
    device: Option<Extension<super::auth::AuthenticatedDeviceClient>>,
    axum::extract::Query(query): axum::extract::Query<StatusQuery>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    let Some(push) = state.push.as_ref() else {
        return Json(serde_json::json!({ "enabled": state.push_enabled }));
    };
    let named = headers.get(ENDPOINT_HEADER).and_then(|v| v.to_str().ok());
    let endpoint = named.or(query.endpoint.as_deref());
    let endpoint = endpoint.filter(|e| !e.is_empty());
    let owner = auth.map(|a| a.0 .0);
    let login = login_id(&session);
    let client = device.map(|Extension(device)| device.0);
    if let (Some(endpoint), Some(owner), Some(client)) =
        (endpoint, owner.filter(|_| !state.read_only), client)
    {
        if let Err(error) = push
            .store
            .bind_client(endpoint, &owner, login, client)
            .await
        {
            tracing::warn!(target: "push", %error, "could not persist push subscription device binding");
        }
    }
    let mut body = serde_json::json!({
        "enabled": state.push_enabled,
        "public_key": push.vapid.public_b64url,
        // A passphrase daemon only accepts notification buttons from a device bound to the
        // login that registered it, so the dashboard re-registers a row that is not.
        "login_required": state.login_manager.is_enabled(),
    });
    if let Some(endpoint) = endpoint {
        body["subscription"] =
            subscription_status(push, endpoint, owner, login, &state.login_manager).await;
    }
    Json(body)
}

/// The caller's login id, `None` without a passphrase.
fn login_id(session: &Option<Extension<super::auth::AuthenticatedBrowserSession>>) -> Option<&str> {
    session
        .as_ref()
        .map(|Extension(session)| session.0.as_str())
}

async fn subscription_status(
    push: &PushState,
    endpoint: &str,
    owner: Option<[u8; 32]>,
    current_login: Option<&str>,
    login: &super::login::LoginManager,
) -> serde_json::Value {
    let sub = push.store.get(endpoint).await;
    let owned = sub
        .as_ref()
        .is_some_and(|s| owner.is_some_and(|token| s.belongs_to(&token, current_login)));
    let delivery = push.store.delivery(endpoint).unwrap_or_default();
    // A binding whose login expired without a logout is dead, and one bound to a different
    // live login belongs to an earlier browser sign-in. Report both as needing registration so
    // the dashboard rebinds the row to the login it holds now. Without a passphrase there is
    // nothing to rebind to, so a stored binding is not stale.
    let session_bound = !push.store.has_unsaved_changes_for(endpoint)
        && (!login.is_enabled()
            || match sub.as_ref().and_then(|s| s.login.as_deref()) {
                Some(bound) => {
                    current_login.is_some_and(|id| login_binding(id) == bound)
                        && login.binding_live(bound).await
                }
                None => false,
            });
    serde_json::json!({
        "registered": push.store.is_registered(endpoint).await,
        // Another key than the device's own means that it can't read its messages.
        "p256dh": sub.as_ref().filter(|_| owned).map(|s| &s.p256dh),
        "session_bound": session_bound,
        "owned": owned,
        "last_success_at": delivery.last_success_at,
        "last_failure_at": delivery.last_failure_at,
        "last_failure": delivery.last_failure,
    })
}

/// GET /api/push/vapid-public-key
/// Returns the base64url-encoded raw public key for the browser's
/// `pushManager.subscribe({ applicationServerKey })` call.
pub async fn get_vapid_public_key(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let push = state.push.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(
        serde_json::json!({ "public_key": push.vapid.public_b64url }),
    ))
}

/// POST /api/push/subscribe
/// Stores a browser subscription, binding it to the requesting token's
/// hash. Idempotent: re-subscribing the same endpoint updates the stored
/// keys/user-agent. A changed owner, login or key bumps the generation
/// counter, so a send or a 410 for the old row does not reach the new one.
/// An address that its push service gave up is refused with 410 until the device made new keys.
pub async fn subscribe(
    State(state): State<Arc<AppState>>,
    peer: super::peer::ConnectionPeer,
    auth: Option<Extension<AuthenticatedTokenHash>>,
    session: Option<Extension<super::auth::AuthenticatedBrowserSession>>,
    device: Option<Extension<super::auth::AuthenticatedDeviceClient>>,
    headers: HeaderMap,
    body: Result<Json<SubscribeBody>, axum::extract::rejection::JsonRejection>,
) -> Result<StatusCode, axum::response::Response> {
    use axum::response::IntoResponse;
    let (Some(Extension(auth)), super::peer::ConnectionPeer::Tcp(peer)) = (auth, peer) else {
        return Err((
            StatusCode::CONFLICT,
            "Push subscriptions require browser ownership",
        )
            .into_response());
    };
    if state.read_only {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let Json(body) = body.map_err(|rej| rej.into_response())?;
    let push = state
        .push
        .as_ref()
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    // Minimal shape validation so we don't store garbage.
    if body.endpoint.is_empty() || body.keys.p256dh.is_empty() || body.keys.auth.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    // The endpoint path is a capability; only its host may be logged.
    let endpoint_host =
        push_service(&body.endpoint).ok_or_else(|| StatusCode::BAD_REQUEST.into_response())?;

    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let client = device.map(|Extension(device)| device.0).unwrap_or(auth.0);

    let externally_secure = state.ingress(peer, &headers).externally_secure;
    let origin = extract_request_origin(&headers, externally_secure).unwrap_or_default();

    let _gate = state.push_login_gate.lock().await;
    let login_session = session.map(|Extension(session)| session.0);
    if let Some(login_session) = login_session.as_deref() {
        if state.login_manager.is_enabled()
            && !state.login_manager.session_live(login_session).await
        {
            return Err(StatusCode::UNAUTHORIZED.into_response());
        }
    }
    // Mint a fresh registration id; `upsert` reuses the existing one only when that row is
    // still present and unchanged under the store's write guard, so a concurrent unsubscribe
    // cannot revive a retired identity.
    let sub = Subscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
        owner_token_hash: auth.0,
        user_agent,
        created_at: Timestamp::now(),
        generation: 0,
        origin,
        login: login_session.as_deref().map(login_binding),
        registration: new_registration_id(),
        client: Some(client),
    };
    let stored = push
        .store
        .upsert(sub)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    if !stored {
        return Err(StatusCode::GONE.into_response());
    }
    tracing::info!(target: "push", origin = %endpoint_host, "push subscription added");
    Ok(StatusCode::NO_CONTENT)
}

/// The host that takes messages for `endpoint`, or `None` when it may not be stored.
///
/// The daemon POSTs to whatever is stored here, so an unvalidated endpoint
/// turns this route into a request forwarder into anything the daemon can
/// reach. A push service is always https, and never a literal loopback,
/// private or link-local address: same address rules as callbacks, which
/// `callback::validate_callback_url` already encodes. The phone app's address names no host.
fn push_service(endpoint: &str) -> Option<String> {
    if super::push_expo::token(endpoint).is_some() {
        return Some("expo".to_string());
    }
    let url = reqwest::Url::parse(endpoint).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str().unwrap_or_default();
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    if ip
        .parse()
        .is_ok_and(crate::server::callback::is_forbidden_target)
    {
        return None;
    }
    Some(host.to_string())
}

/// Extract the client's origin (scheme + host + optional port) from the request headers.
/// Without an `Origin` header the scheme is `https` only when a trusted proxy asserted it.
pub fn extract_request_origin(headers: &HeaderMap, externally_secure: bool) -> Option<String> {
    let origin_header = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && *s != "null");
    if let Some(s) = origin_header {
        return Some(s.trim_end_matches('/').to_string());
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())?;
    let scheme = if externally_secure { "https" } else { "http" };
    Some(format!("{scheme}://{host}"))
}

/// POST /api/push/unsubscribe
/// Removes a subscription by endpoint. Requires owner match or the device's keys: a stranger's
/// attempts return 403 (intentionally visible: helps debug "why isn't
/// my disable working" without leaking whether the endpoint exists). A read-only
/// daemon takes it too: it only ends messages to the caller's own device.
pub async fn unsubscribe(
    State(state): State<Arc<AppState>>,
    auth: Option<Extension<AuthenticatedTokenHash>>,
    session: Option<Extension<super::auth::AuthenticatedBrowserSession>>,
    body: Result<Json<UnsubscribeBody>, axum::extract::rejection::JsonRejection>,
) -> Result<StatusCode, axum::response::Response> {
    use axum::response::IntoResponse;
    let Some(Extension(auth)) = auth else {
        return Err((
            StatusCode::CONFLICT,
            "Push subscriptions require browser ownership",
        )
            .into_response());
    };
    let Json(body) = body.map_err(|rej| rej.into_response())?;
    let push = state
        .push
        .as_ref()
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if body.endpoint.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }
    let login = login_id(&session);
    let removed = push
        .store
        .remove_if_owner(&body.endpoint, &auth.0, login, body.keys.as_ref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    tracing::info!(target: "push", removed, "push subscription removed");
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        // Either the endpoint doesn't exist or belongs to another owner.
        // Return 403 rather than 204 so clients know the call did nothing.
        Err(StatusCode::FORBIDDEN.into_response())
    }
}

/// POST /api/push/test
/// Fires a single notification to the given endpoint (which MUST belong
/// to the caller). Used by the "Send test notification" button. No
/// fire-to-all fallback: that would let any authenticated caller spam
/// every subscriber.
pub async fn test(
    State(state): State<Arc<AppState>>,
    auth: Option<Extension<AuthenticatedTokenHash>>,
    session: Option<Extension<super::auth::AuthenticatedBrowserSession>>,
    body: Result<Json<EndpointBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<TestResult>, axum::response::Response> {
    use axum::response::IntoResponse;
    let Some(Extension(auth)) = auth else {
        return Err((
            StatusCode::CONFLICT,
            "Push subscriptions require browser ownership",
        )
            .into_response());
    };
    if state.read_only {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let Json(body) = body.map_err(|rej| rej.into_response())?;
    let push = state
        .push
        .as_ref()
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    if body.endpoint.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    // Confirm ownership before doing anything.
    let login = login_id(&session);
    let row = push.store.get(&body.endpoint).await;
    let Some(subscription) = row.filter(|s| s.belongs_to(&auth.0, login)) else {
        return Err(StatusCode::FORBIDDEN.into_response());
    };

    // Ordinary pushes go only to live rows bound to a current login. Do not report a
    // delivered test for a row that every other send would skip.
    let live = live_subscriptions(push, &state.login_manager, vec![subscription.clone()]).await;
    let eligible = !live.is_empty()
        && subscription_is_current(push, &state.login_manager, &subscription).await;
    if !eligible {
        return Ok(Json(TestResult {
            delivered: 0,
            failed: 0,
            gone: 0,
            reason: Some("ineligible"),
        }));
    }

    let client = match super::push_send::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: "push", error = %e, "push: failed to build reqwest client");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    };

    let Some(url) = build_push_url(&subscription, "/") else {
        // Stale subscription with no recorded origin.
        tracing::info!(
            target: "push",
            endpoint = %super::push_send::endpoint_origin(&subscription.endpoint).unwrap_or_default(),
            "test push skipped: subscription has no origin, ask user to re-subscribe (#1188)"
        );
        return Err(StatusCode::CONFLICT.into_response());
    };
    let title = match super::push_expo::token(&subscription.endpoint) {
        Some(_) => super::push_expo::APP_NAME,
        None => "Agent of Empires",
    };
    let payload = super::push_send::PushPayload {
        kind: None,
        title: title.to_string(),
        body: "Test notification. If you see this on your lock screen, push is working."
            .to_string(),
        url,
        tag: "aoe-test".to_string(),
        session_id: String::new(),
    };

    tokio::time::sleep(std::time::Duration::from_millis(TEST_DELAY_MS)).await;
    if !subscription_is_current(push, &state.login_manager, &subscription).await {
        return Ok(Json(TestResult {
            delivered: 0,
            failed: 0,
            gone: 0,
            reason: Some("ineligible"),
        }));
    }

    let outcome = deliver(
        push,
        &state.login_manager,
        &client,
        &subscription,
        &payload,
        PUSH_TTL_SECS,
    )
    .await;
    use super::push_send::SendOutcome;
    let delivered = outcome == SendOutcome::Delivered;
    Ok(Json(TestResult {
        delivered: u32::from(delivered),
        failed: u32::from(matches!(
            outcome,
            SendOutcome::TooLarge | SendOutcome::Rejected | SendOutcome::Failed
        )),
        gone: u32::from(outcome.is_dead()),
        reason: (!delivered).then(|| outcome.as_str()),
    }))
}

/// POST /api/push/action
/// Resolves one approval or question answer from a notification button. The token is
/// the credential: it is signed by this daemon and names exactly one pending nonce.
pub async fn action(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ActionBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Ok(Json(body)) = body else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(push) = state.push.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if state.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(payload) = push.verify_action(&body.token) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // A revoked device keeps the notifications it was shown, so the capability is only as
    // good as the subscription it was minted for and the session that subscription belongs to.
    let Some(subscription) = push.store.for_device(payload.device()).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // The button belongs to the login that minted it: a re-registered endpoint can carry a
    // different one, and the old capability must not answer for the new login. The token names
    // that login by binding, so the cookie value never leaves the daemon.
    if payload.login() != subscription.login.as_deref() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // A capability also belongs to the token that authorized its subscription: a replacement
    // token that reuses the same endpoint must not revive a button minted under the retired one.
    let bound_owner = owner_binding(&subscription.owner_token_hash);
    if payload.owner() != Some(bound_owner.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let bound_registration = registration_binding(&subscription.registration);
    if payload.registration() != bound_registration {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // A passphrase daemon accepts a button only from a device bound to a live login, whatever the
    // access token is by now. A row stored before that binding existed is unbound, not exempt,
    // until it re-registers. Without a passphrase the token must still be accepted.
    let may_act = if state.login_manager.is_enabled() {
        match subscription.login.as_deref() {
            Some(bound) => state.login_manager.binding_live(bound).await,
            None => false,
        }
    } else if state.token_manager.is_no_auth().await {
        subscription.owner_token_hash == [0u8; 32]
    } else {
        state
            .token_manager
            .accepted_tokens()
            .await
            .iter()
            .any(|token| sha256_token(token) == subscription.owner_token_hash)
    };
    if !may_act {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if matches!(payload, ActionPayload::Plugin { .. }) {
        return resolve_plugin_action(&state, push, body.text.as_deref(), &payload).await;
    }
    let session = payload
        .session()
        .expect("approval and answer tokens carry a session")
        .to_string();
    let outcome = match payload
        .into_request()
        .expect("approval and answer tokens map to a request")
    {
        ActionRequest::Permission {
            nonce,
            decision,
            option_id,
        } => {
            state
                .acp_supervisor
                .resolve_permission(
                    &session,
                    crate::acp::approvals::Nonce(nonce),
                    decision.into(),
                    option_id,
                )
                .await
        }
        ActionRequest::Answer {
            nonce,
            field,
            value,
        } => {
            let answers = std::collections::BTreeMap::from([(
                field,
                crate::acp::elicitations::AnswerValue::Text(value),
            )]);
            state
                .acp_supervisor
                .resolve_elicitation(
                    &session,
                    crate::acp::approvals::Nonce(nonce),
                    crate::acp::elicitations::ElicitationResolution::Accept { answers },
                )
                .await
        }
    };
    match outcome {
        Ok(()) => {
            tracing::info!(target: "push.action", session = %session, "notification action resolved");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(crate::acp::supervisor::SupervisorError::Acp(
            crate::acp::acp_client::AcpError::UnknownNonce,
        )) => (
            StatusCode::NOT_FOUND,
            crate::daemon::ApiErrorCode::PendingTargetGone.header(),
            "request is no longer pending",
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(target: "push.action", session = %session, error = %error, "notification action failed");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// Forward one verified plugin notification response to the plugin's worker. The worker acts on
/// the method it knows and ignores the rest; a failure opens the notification's link instead.
async fn resolve_plugin_action(
    state: &std::sync::Arc<AppState>,
    push: &PushState,
    text: Option<&str>,
    payload: &ActionPayload,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let ActionPayload::Plugin {
        plugin,
        tag,
        action,
        seq,
        input,
        ..
    } = payload
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if state.cityhall_mode {
        return StatusCode::FORBIDDEN.into_response();
    }
    let reply = if *input {
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            return (StatusCode::BAD_REQUEST, "a text reply is required").into_response();
        };
        if text.chars().count() > MAX_PLUGIN_REPLY_CHARS {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "a text reply is at most 2000 characters",
            )
                .into_response();
        }
        Some(text.to_string())
    } else {
        None
    };
    let Some(host) = state.plugin_host.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let may_notify = crate::plugin::registry().get(plugin).is_some_and(|p| {
        p.active()
            && p.manifest
                .capabilities
                .iter()
                .any(|c| c.as_str() == crate::plugin::host_api::CAP_NOTIFICATIONS)
    });
    if !may_notify {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut params = serde_json::json!({ "tag": tag, "action": action });
    if let Some(text) = reply {
        params["text"] = serde_json::Value::String(text);
    }
    let mut prompts = push.plugin_prompts.lock().await;
    let prompt = prompts.get_mut(&format!("plugin:{plugin}:{tag}"));
    if prompt
        .as_ref()
        .is_some_and(|p| *seq < p.latest || p.answered == Some(*seq))
    {
        return (
            StatusCode::CONFLICT,
            "this notification was replaced or already answered",
        )
            .into_response();
    }
    if host
        .notify_worker(plugin, PLUGIN_NOTIFICATION_ACTION_METHOD, params)
        .await
    {
        if let Some(prompt) = prompt {
            prompt.answered = Some(*seq);
        }
        tracing::info!(
            target: "push.action",
            plugin = %plugin,
            action = %action,
            "plugin notification action resolved"
        );
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Test-only: how many "errored" pushes `changes` send when the consumer ticks after each one,
/// every tick past both the dwell and the cooldown.
#[cfg(test)]
pub(crate) fn errors_pushed(changes: impl IntoIterator<Item = StatusChange>) -> usize {
    let watch = super::state::WebWatch::Nothing;
    let start = std::time::Instant::now();
    let mut dwell = HashMap::new();
    let mut pushed = 0;
    for (tick, change) in (1u32..).zip(changes) {
        handle_status_change(&mut dwell, change);
        let now = start + std::time::Duration::from_secs(3600) * tick;
        pushed += due_events(&mut dwell, &watch, now)
            .iter()
            .filter(|due| due.event == NotificationEvent::Error)
            .count();
    }
    pushed
}

/// The wrapper's base agent name, so `work-claude` reads as Claude.
fn agent_display_name(instance: &crate::session::Instance) -> Option<String> {
    let tool = crate::tmux::status_rules::detection_tool(
        &instance.source_profile,
        &instance.tool,
        &instance.detect_as,
    );
    let alias = crate::tmux::status_rules::effective_detect_as(
        &instance.source_profile,
        &instance.tool,
        &instance.detect_as,
    );
    crate::agents::labels_for(&tool)
        .or_else(|| crate::agents::labels_for(&alias))
        .map(|(name, _)| name)
}

#[cfg(test)]
mod tests {
    fn push_state() -> (tempfile::TempDir, PushState) {
        let dir = tempfile::tempdir().unwrap();
        let state = PushState::init(dir.path()).unwrap();
        (dir, state)
    }

    const TEST_REGISTRATION: &str = "reg-1";

    fn approval_payload(device: &str) -> ActionPayload {
        ActionPayload::Approval {
            session: "s-1".into(),
            nonce: "n-1".into(),
            device: device.into(),
            decision: ApprovalDecisionWire::Allow,
            option_id: Some("opt".into()),
            login: None,
            owner: Some(owner_binding(&[0u8; 32])),
            registration: registration_binding(TEST_REGISTRATION),
            exp: Timestamp::now().as_unix_secs() + 60,
        }
    }

    fn payload_minted_for(payload: ActionPayload, login: Option<&str>) -> ActionPayload {
        let login = login.map(login_binding);
        match payload {
            ActionPayload::Approval {
                session,
                nonce,
                device,
                decision,
                option_id,
                owner,
                registration,
                exp,
                ..
            } => ActionPayload::Approval {
                session,
                nonce,
                device,
                decision,
                option_id,
                login,
                owner,
                registration,
                exp,
            },
            ActionPayload::Answer {
                session,
                nonce,
                device,
                field,
                value,
                owner,
                registration,
                exp,
                ..
            } => ActionPayload::Answer {
                session,
                nonce,
                device,
                field,
                value,
                login,
                owner,
                registration,
                exp,
            },
            ActionPayload::Plugin {
                plugin,
                tag,
                action,
                seq,
                input,
                device,
                owner,
                registration,
                exp,
                ..
            } => ActionPayload::Plugin {
                plugin,
                tag,
                action,
                seq,
                input,
                device,
                login,
                owner,
                registration,
                exp,
            },
        }
    }

    fn answer_payload(device: &str, exp: i64) -> ActionPayload {
        ActionPayload::Answer {
            session: "s-1".into(),
            nonce: "n-2".into(),
            device: device.into(),
            field: "question_0".into(),
            value: "Yes".into(),
            login: None,
            owner: Some(owner_binding(&[0u8; 32])),
            registration: registration_binding(TEST_REGISTRATION),
            exp,
        }
    }

    fn plugin_payload(device: &str, action: &str, seq: i64, input: bool) -> ActionPayload {
        ActionPayload::Plugin {
            plugin: "acme.desks".into(),
            tag: "c-1".into(),
            action: action.into(),
            seq,
            input,
            device: device.into(),
            login: None,
            owner: Some(owner_binding(&[0u8; 32])),
            registration: registration_binding(TEST_REGISTRATION),
            exp: Timestamp::now().as_unix_secs() + 60,
        }
    }

    fn subscription(endpoint: &str, login: Option<&str>) -> Subscription {
        Subscription {
            endpoint: endpoint.to_string(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [0u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example.test".into(),
            login: login.map(login_binding),
            registration: TEST_REGISTRATION.into(),
            client: None,
        }
    }

    #[test]
    fn action_tokens_round_trip_and_reject_tampering_or_expiry() {
        let (_dir, state) = push_state();
        let approval = approval_payload("d-1");
        let token = state.sign_action(&approval).unwrap();
        assert_eq!(state.verify_action(&token), Some(approval));

        // Editing the payload and keeping the original signature must fail: the signature
        // covers every claim, not just its own bytes.
        let (encoded, signature) = token.split_once('.').unwrap();
        let mut bytes = base64_url_decode(encoded).unwrap();
        let at = bytes
            .iter()
            .position(|b| *b == b'd')
            .expect("payload names the device");
        bytes[at] = b'e';
        let edited = format!("{}.{signature}", base64_url_encode(&bytes));
        assert_eq!(state.verify_action(&edited), None);

        let mut wrong_signature = token.clone();
        wrong_signature.replace_range(
            token.len() - 1..,
            if token.ends_with('a') { "b" } else { "a" },
        );
        assert_eq!(state.verify_action(&wrong_signature), None);

        let expired = state
            .sign_action(&answer_payload("d-1", Timestamp::now().as_unix_secs() - 1))
            .unwrap();
        assert_eq!(state.verify_action(&expired), None);

        let plugin = plugin_payload("d-1", "reply", 7, true);
        let token = state.sign_action(&plugin).unwrap();
        assert_eq!(state.verify_action(&token), Some(plugin));
        assert_eq!(
            state
                .verify_action(&token)
                .and_then(ActionPayload::into_request),
            None,
            "a plugin action is not an agent request"
        );
    }

    #[test]
    fn an_unexpired_answer_token_keeps_its_field_and_value() {
        let (_dir, state) = push_state();
        let answer = answer_payload("d-1", Timestamp::now().as_unix_secs() + 60);
        let token = state.sign_action(&answer).unwrap();
        assert_eq!(
            state
                .verify_action(&token)
                .and_then(ActionPayload::into_request),
            Some(ActionRequest::Answer {
                nonce: "n-2".into(),
                field: "question_0".into(),
                value: "Yes".into(),
            })
        );
    }

    #[test]
    fn an_approval_token_carries_the_option_it_signs() {
        let (_dir, state) = push_state();
        let token = state.sign_action(&approval_payload("d-1")).unwrap();
        assert_eq!(
            state
                .verify_action(&token)
                .and_then(ActionPayload::into_request),
            Some(ActionRequest::Permission {
                nonce: "n-1".into(),
                decision: ApprovalDecisionWire::Allow,
                option_id: Some("opt".into()),
            })
        );
    }

    #[tokio::test]
    async fn dropping_login_sessions_drops_only_their_subscriptions() {
        let (_dir, state) = push_state();
        state
            .store
            .upsert(subscription("https://p/a", Some("s-a")))
            .await
            .unwrap();
        state
            .store
            .upsert(subscription("https://p/b", Some("s-b")))
            .await
            .unwrap();
        state
            .store
            .upsert(subscription("https://p/c", None))
            .await
            .unwrap();

        assert_eq!(
            state
                .store
                .drop_login_sessions(&["s-a".into()])
                .await
                .unwrap(),
            1
        );
        let left: Vec<String> = state
            .store
            .snapshot()
            .await
            .into_iter()
            .map(|s| s.endpoint)
            .collect();
        assert_eq!(left.len(), 2);
        assert!(state
            .store
            .for_device(&device_id("https://p/a"))
            .await
            .is_none());
        assert!(state
            .store
            .for_device(&device_id("https://p/b"))
            .await
            .is_some());

        // Sign out everywhere names the sessions it cleared, and keeps an unbound row: a
        // login that registered while it ran must not lose its subscription.
        assert_eq!(
            state
                .store
                .drop_login_sessions(&["s-b".into()])
                .await
                .unwrap(),
            1
        );
        let left = state.store.snapshot().await;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].endpoint, "https://p/c");
    }

    fn action_state(
        dir: &std::path::Path,
        configure: impl FnOnce(&mut crate::server::state::AppState),
    ) -> Arc<crate::server::state::AppState> {
        let push = PushState::init(dir).unwrap();
        crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
            state.push = Some(Arc::new(push));
            state.push_enabled = true;
            configure(state);
        })
    }

    async fn post_action(state: Arc<crate::server::state::AppState>, token: &str) -> StatusCode {
        post_action_reply(state, token, None).await
    }

    async fn post_action_reply(
        state: Arc<crate::server::state::AppState>,
        token: &str,
        text: Option<&str>,
    ) -> StatusCode {
        use axum::response::IntoResponse;
        action(
            State(state),
            Ok(Json(ActionBody {
                token: token.to_string(),
                text: text.map(str::to_string),
            })),
        )
        .await
        .into_response()
        .status()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn subscribe_refuses_a_session_that_logout_already_ended() {
        use axum::response::IntoResponse;
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| {
            state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        });
        let result = subscribe(
            State(state.clone()),
            super::super::peer::ConnectionPeer::Tcp("127.0.0.1:1".parse().unwrap()),
            Some(Extension(AuthenticatedTokenHash([0u8; 32]))),
            Some(Extension(super::super::auth::AuthenticatedBrowserSession(
                "gone-session".into(),
            ))),
            None,
            HeaderMap::new(),
            Ok(Json(SubscribeBody {
                endpoint: "https://example.com/push".into(),
                keys: SubscribeKeys {
                    p256dh: "pk".into(),
                    auth: "auth".into(),
                },
            })),
        )
        .await;
        assert_eq!(
            result.unwrap_err().into_response().status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(state
            .push
            .clone()
            .unwrap()
            .store
            .snapshot()
            .await
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn subscribing_never_writes_the_login_id() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| {
            state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        });
        let logins = &state.login_manager;
        let id = logins.create_session(&[1; 32], "203.0.113.7", "UA").await;
        let status = subscribe(
            State(state.clone()),
            super::super::peer::ConnectionPeer::Tcp("127.0.0.1:1".parse().unwrap()),
            Some(Extension(AuthenticatedTokenHash([0u8; 32]))),
            Some(Extension(super::super::auth::AuthenticatedBrowserSession(
                id.clone(),
            ))),
            None,
            HeaderMap::new(),
            Ok(Json(SubscribeBody {
                endpoint: "https://example.com/push".into(),
                keys: SubscribeKeys {
                    p256dh: "pk".into(),
                    auth: "auth".into(),
                },
            })),
        )
        .await;
        assert_eq!(status.ok(), Some(StatusCode::NO_CONTENT));
        let file = std::fs::read_to_string(dir.path().join(SUBSCRIPTIONS_FILE)).unwrap();
        assert!(file.contains(&login_binding(&id)));
        assert!(!file.contains(&id));
    }

    /// The row of a main build that stored no binding, after its migration.
    #[tokio::test]
    async fn a_row_without_a_binding_is_removed_by_the_next_push() {
        let (_dir, push) = push_state();
        let login = crate::server::login::LoginManager::new(Some("pass"));
        let old = subscription("https://p/a", None);
        push.store.upsert(old).await.unwrap();
        let subs = push.store.snapshot().await;
        assert!(live_subscriptions(&push, &login, subs).await.is_empty());
        assert!(push.store.snapshot().await.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_token_this_daemon_did_not_mint() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        assert_eq!(
            post_action(state, "not-a-token").await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_read_only_daemon() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| state.read_only = true);
        assert_eq!(
            post_action(state, "not-a-token").await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_read_only_daemon_lets_go_of_the_callers_own_device_only() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt as _;
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| state.read_only = true);
        let app = crate::server::test_support::build_router_for_test(state.clone());
        let ask = |request: axum::http::request::Builder, body: String| {
            let peer = crate::server::peer::ConnectionPeer::Tcp(([127, 0, 0, 1], 12345).into());
            let request = request
                .header("host", "127.0.0.1")
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(peer));
            app.clone().oneshot(request.body(Body::from(body)).unwrap())
        };
        let mut theirs = subscription("https://p/theirs", None);
        theirs.owner_token_hash = [1; 32];
        let mine = subscription("https://p/mine", None);
        // Signed up with an earlier token, which its keys make up for.
        let mut earlier = subscription("https://p/earlier", None);
        earlier.owner_token_hash = [1; 32];
        let keys = serde_json::json!({ "p256dh": earlier.p256dh, "auth": earlier.auth });
        let others = serde_json::json!({ "p256dh": earlier.p256dh, "auth": "other" });
        for (sub, keys, answer, left) in [
            (mine, None, StatusCode::NO_CONTENT, false),
            (earlier, Some(keys), StatusCode::NO_CONTENT, false),
            (theirs, Some(others), StatusCode::FORBIDDEN, true),
        ] {
            let push = state.push.as_ref().unwrap();
            push.store.upsert(sub.clone()).await.unwrap();
            let body = serde_json::json!({ "endpoint": sub.endpoint, "keys": keys }).to_string();
            let removed = ask(Request::post("/api/push/unsubscribe"), body).await;
            assert_eq!(removed.unwrap().status(), answer, "{}", sub.endpoint);

            let status = Request::get("/api/push/status").header(ENDPOINT_HEADER, &sub.endpoint);
            let status = ask(status, String::new()).await.unwrap().into_body();
            let status = axum::body::to_bytes(status, usize::MAX).await.unwrap();
            let status: serde_json::Value = serde_json::from_slice(&status).unwrap();
            assert_eq!(status["subscription"]["registered"], left);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_needs_a_stored_device_to_redeem_a_token() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        let push = state.push.clone().unwrap();
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();
        let token = push
            .sign_action(&approval_payload(&device_id("https://p/a")))
            .unwrap();

        // Subscribed and unauthenticated: the request reaches the supervisor, which has no
        // worker for this session.
        assert_eq!(
            post_action(state.clone(), &token).await,
            StatusCode::BAD_GATEWAY
        );

        // A device that unsubscribed can no longer redeem the token it was shown, even
        // though the token itself still verifies.
        assert!(push
            .store
            .remove_if_owner("https://p/a", &[0u8; 32], None, None)
            .await
            .unwrap());
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_token_minted_for_another_device() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        let push = state.push.clone().unwrap();
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();
        let token = push
            .sign_action(&approval_payload(&device_id("https://p/other")))
            .unwrap();
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_device_whose_login_session_was_revoked() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| {
            state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        });
        let push = state.push.clone().unwrap();
        push.store
            .upsert(subscription("https://p/a", Some("gone-session")))
            .await
            .unwrap();
        let token = push
            .sign_action(&payload_minted_for(
                approval_payload(&device_id("https://p/a")),
                Some("gone-session"),
            ))
            .unwrap();
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_capability_from_a_retired_token() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        let push = state.push.clone().unwrap();
        let mut replaced = subscription("https://p/a", None);
        replaced.owner_token_hash = [2u8; 32];
        push.store.upsert(replaced).await.unwrap();
        let mut payload = approval_payload(&device_id("https://p/a"));
        if let ActionPayload::Approval { owner, .. } = &mut payload {
            *owner = Some(owner_binding(&[1u8; 32]));
        }
        let token = push.sign_action(&payload).unwrap();
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_token_minted_before_the_endpoint_was_re_registered() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let login = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        let state = action_state(dir.path(), |state| state.login_manager = login.clone());
        let live = login
            .create_session(&[0xAB; 32], "203.0.113.7", "agent")
            .await;
        let push = state.push.clone().unwrap();
        // The endpoint now belongs to this login; the device still holds a button minted for
        // a login that logged out, and its session has been replaced rather than seen dead.
        push.store
            .upsert(subscription("https://p/a", Some(&live)))
            .await
            .unwrap();
        let device = device_id("https://p/a");
        let stale = push
            .sign_action(&payload_minted_for(approval_payload(&device), Some("gone")))
            .unwrap();
        assert_eq!(
            post_action(state.clone(), &stale).await,
            StatusCode::UNAUTHORIZED
        );

        // Minted for the row's own login, the same action reaches the supervisor.
        let current = push
            .sign_action(&payload_minted_for(approval_payload(&device), Some(&live)))
            .unwrap();
        assert_eq!(post_action(state, &current).await, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_button_from_before_an_unsubscribe_and_re_register() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        let push = state.push.clone().unwrap();
        let device = device_id("https://p/a");
        let old = subscription("https://p/a", None);
        push.store.upsert(old.clone()).await.unwrap();
        let token = push
            .sign_action(&payload_minted_for(approval_payload(&device), None))
            .unwrap();
        assert!(push
            .store
            .remove_if_owner("https://p/a", &[0u8; 32], None, None)
            .await
            .unwrap());

        // Re-registered under the same login and token: the old button must not resolve.
        let mut new = subscription("https://p/a", None);
        new.registration = "reg-2".into();
        push.store.upsert(new).await.unwrap();
        assert_eq!(
            post_action(state.clone(), &token).await,
            StatusCode::UNAUTHORIZED
        );

        // A button minted for the new registration still reaches the supervisor.
        let mut current = approval_payload(&device);
        if let ActionPayload::Approval { registration, .. } = &mut current {
            *registration = registration_binding("reg-2");
        }
        let token = push.sign_action(&current).unwrap();
        assert_eq!(post_action(state, &token).await, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_needs_a_current_or_grace_token_for_the_subscription_owner() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let old_token = "retired-after-grace";
        let state = action_state(dir.path(), |state| {
            state.token_manager = Arc::new(crate::server::token::TokenManager::new(
                Some(old_token.into()),
                std::time::Duration::from_secs(3600),
            ));
        });
        let push = state.push.clone().unwrap();
        let owner = sha256_token(old_token);
        let mut sub = subscription("https://p/a", None);
        sub.owner_token_hash = owner;
        push.store.upsert(sub).await.unwrap();
        let mut payload = approval_payload(&device_id("https://p/a"));
        if let ActionPayload::Approval { owner: claim, .. } = &mut payload {
            *claim = Some(owner_binding(&owner));
        }
        let token = push.sign_action(&payload).unwrap();

        assert_eq!(
            post_action(state.clone(), &token).await,
            StatusCode::BAD_GATEWAY
        );
        state.token_manager.rotate().await.unwrap();
        assert_eq!(
            post_action(state.clone(), &token).await,
            StatusCode::BAD_GATEWAY,
            "the rotation grace token remains authorized"
        );
        state.token_manager.clear_previous().await;
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_login_keeps_its_device_after_the_token_changed() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let login = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        let day = std::time::Duration::from_secs(86_400);
        let tokens = crate::server::token::TokenManager::new(Some("new-token".into()), day);
        let state = action_state(dir.path(), |state| {
            state.login_manager = login.clone();
            state.token_manager = Arc::new(tokens);
        });
        let own = login.create_session(&[1; 32], "203.0.113.7", "own").await;
        let other = login.create_session(&[2; 32], "203.0.113.8", "other").await;
        let push = state.push.clone().unwrap();
        // The payload and the row carry the zero hash, which is not the current token's.
        let endpoint = "https://p/a";
        let row = subscription(endpoint, Some(&own));
        push.store.upsert(row).await.unwrap();
        let button = payload_minted_for(approval_payload(&device_id(endpoint)), Some(&own));
        let button = push.sign_action(&button).unwrap();
        let status = post_action(state.clone(), &button).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "reaches the supervisor");

        let hash = sha256_token("new-token");
        for (session, owned, off) in [
            (&other, false, StatusCode::FORBIDDEN),
            (&own, true, StatusCode::NO_CONTENT),
        ] {
            let status = subscription_status(&push, endpoint, Some(hash), Some(session), &login);
            assert_eq!(status.await["owned"], owned);
            let caller = super::super::auth::AuthenticatedBrowserSession(session.clone());
            let body = UnsubscribeBody {
                endpoint: endpoint.into(),
                keys: None,
            };
            let auth = Some(Extension(AuthenticatedTokenHash(hash)));
            let caller = Some(Extension(caller));
            let result = unsubscribe(State(state.clone()), auth, caller, Ok(Json(body))).await;
            assert_eq!(result.unwrap_or_else(|refused| refused.status()), off);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_subscription_with_no_login_binding() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |state| {
            state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pass")));
        });
        let push = state.push.clone().unwrap();
        // Every row stored before subscriptions recorded their login session looks like this.
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();
        let token = push
            .sign_action(&approval_payload(&device_id("https://p/a")))
            .unwrap();
        assert_eq!(post_action(state, &token).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn delivery_rechecks_login_and_generation_after_the_recipient_snapshot() {
        let (_dir, push) = push_state();
        let login = crate::server::login::LoginManager::new(Some("pass"));
        let first = login
            .create_session(&[0xAB; 32], "203.0.113.7", "one")
            .await;
        push.store
            .upsert(subscription("https://p/a", Some(&first)))
            .await
            .unwrap();
        let observed = push.store.get("https://p/a").await.unwrap();
        assert!(subscription_is_current(&push, &login, &observed).await);

        // The recipient was live when the sender took its snapshot, but signed out before the
        // send slot became available. The row remains here to isolate the liveness check.
        login.invalidate_session(&first).await;
        assert!(!subscription_is_current(&push, &login, &observed).await);

        // A replacement at the same endpoint has its own generation; neither an old snapshot
        // nor its cleanup may authorize or remove that replacement.
        let second = login
            .create_session(&[0xCD; 32], "203.0.113.8", "two")
            .await;
        push.store
            .upsert(subscription("https://p/a", Some(&second)))
            .await
            .unwrap();
        assert!(!subscription_is_current(&push, &login, &observed).await);
        let replacement = push.store.get("https://p/a").await.unwrap();
        assert!(subscription_is_current(&push, &login, &replacement).await);
    }

    #[tokio::test]
    async fn an_unreadable_login_store_mutes_a_subscription_but_keeps_it() {
        let (dir, push) = push_state();
        push.store
            .upsert(subscription("https://p/a", Some("login")))
            .await
            .unwrap();
        // Private, or the store refuses the file before it reads it, and never replaces it.
        crate::util::secure_store::write_private(
            &dir.path().join("login_sessions.toml"),
            b"not a store",
        )
        .unwrap();
        for _start in 0..2 {
            let login =
                crate::server::login::LoginManager::with_persistence(Some("example"), dir.path());
            let subs = push.store.snapshot().await;
            assert!(live_subscriptions(&push, &login, subs).await.is_empty());
            assert_eq!(push.store.snapshot().await.len(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_sign_in_that_replaces_the_unread_store_ends_the_logins_it_held() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, push) = push_state();
        push.store
            .upsert(subscription("https://p/a", Some("login")))
            .await
            .unwrap();
        let file = dir.path().join("login_sessions.toml");
        std::fs::write(&file, "not a store").unwrap();
        // The store writes over a private file only.
        let set_mode = |mode| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o644);
        let login =
            crate::server::login::LoginManager::with_persistence(Some("example"), dir.path());
        for (mode, kept) in [(0o644, 1), (0o600, 0)] {
            set_mode(mode);
            login.create_session(&[1; 32], "203.0.113.7", "UA").await;
            let subs = push.store.snapshot().await;
            assert!(live_subscriptions(&push, &login, subs).await.is_empty());
            assert_eq!(push.store.snapshot().await.len(), kept, "mode {mode:o}");
        }
    }

    #[tokio::test]
    async fn a_binding_whose_login_is_gone_is_only_stale_where_logins_gate_push() {
        let (_dir, push) = push_state();
        push.store
            .upsert(subscription("https://p/a", Some("expired-session")))
            .await
            .unwrap();

        // The row is bound to a login that is not live, so the next push would prune it and
        // the dashboard has to register again first.
        let gated = crate::server::login::LoginManager::new(Some("pass"));
        let status = subscription_status(&push, "https://p/a", None, None, &gated).await;
        assert_eq!(status["session_bound"], false);

        // A live binding to another login is not this browser's binding.
        let live = gated
            .create_session(&[0xAB; 32], "203.0.113.7", "agent")
            .await;
        push.store
            .upsert(subscription("https://p/a", Some(&live)))
            .await
            .unwrap();
        let status = subscription_status(&push, "https://p/a", None, Some("other"), &gated).await;
        assert_eq!(status["session_bound"], false);
        let status = subscription_status(&push, "https://p/a", None, Some(&live), &gated).await;
        assert_eq!(status["session_bound"], true);

        // Without a passphrase there is nothing to rebind to, and the row still gets pushes.
        let open = crate::server::login::LoginManager::new(None);
        let status = subscription_status(&push, "https://p/a", None, None, &open).await;
        assert_eq!(status["session_bound"], true);
    }

    #[tokio::test]
    async fn status_reports_a_failed_rebind_as_unsaved_until_a_retry_saves_it() {
        let (dir, push) = push_state();
        let login = crate::server::login::LoginManager::new(Some("pass"));
        let session = login
            .create_session(&[0xAB; 32], "203.0.113.7", "agent")
            .await;
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();

        // A directory where the temporary file belongs makes the write fail after the new
        // binding is installed in memory. Health must not tell the browser that write saved.
        std::fs::create_dir(dir.path().join("push.subscriptions.json.tmp")).unwrap();
        assert!(push
            .store
            .upsert(subscription("https://p/a", Some(&session)))
            .await
            .is_err());
        let status = subscription_status(
            &push,
            "https://p/a",
            Some([0u8; 32]),
            Some(&session),
            &login,
        )
        .await;
        assert_eq!(status["registered"], true);
        assert_eq!(status["session_bound"], false);

        std::fs::remove_dir(dir.path().join("push.subscriptions.json.tmp")).unwrap();
        let retry = push.store.get("https://p/a").await.unwrap();
        push.store.upsert(retry).await.unwrap();
        let status = subscription_status(
            &push,
            "https://p/a",
            Some([0u8; 32]),
            Some(&session),
            &login,
        )
        .await;
        assert_eq!(status["session_bound"], true);
    }

    #[tokio::test]
    async fn an_unrelated_save_does_not_mark_a_healthy_device_unsaved() {
        let (dir, raw_push) = push_state();
        let push = std::sync::Arc::new(raw_push);
        let login = crate::server::login::LoginManager::new(Some("pass"));
        let session = login
            .create_session(&[0xAB; 32], "203.0.113.7", "agent")
            .await;
        push.store
            .upsert(subscription("https://p/a", Some(&session)))
            .await
            .unwrap();
        push.store
            .upsert(subscription("https://p/b", Some(&session)))
            .await
            .unwrap();

        // Fail device A's write so it is the one saving (and ends unsaved) while device B is
        // not involved. A directory at the temp path makes the write fail after A's mutation is
        // installed in memory.
        std::fs::create_dir(dir.path().join("push.subscriptions.json.tmp")).unwrap();
        let push2 = push.clone();
        let session2 = session.clone();
        let handle = tokio::spawn(async move {
            push2
                .store
                .upsert(subscription("https://p/a", Some(&session2)))
                .await
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("A's save should finish")
            .expect("A's save task should not panic");
        assert!(result.is_err(), "A's save should fail");
        std::fs::remove_dir(dir.path().join("push.subscriptions.json.tmp")).unwrap();

        // Device A is unsaved because its write failed.
        let status_a = subscription_status(
            &push,
            "https://p/a",
            Some([0u8; 32]),
            Some(&session),
            &login,
        )
        .await;
        assert_eq!(status_a["session_bound"], false);

        // Device B is not the one saving, so it must still report as saved/bound.
        let status_b = subscription_status(
            &push,
            "https://p/b",
            Some([0u8; 32]),
            Some(&session),
            &login,
        )
        .await;
        assert_eq!(status_b["session_bound"], true);

        let _ = dir;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_answers_a_bound_row_after_the_passphrase_is_dropped() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let state = action_state(dir.path(), |_| {});
        let push = state.push.clone().unwrap();
        // A row an earlier passphrase run bound must keep working, not refuse its buttons.
        push.store
            .upsert(subscription(
                "https://p/a",
                Some("session-from-an-earlier-run"),
            ))
            .await
            .unwrap();
        let token = push
            .sign_action(&payload_minted_for(
                approval_payload(&device_id("https://p/a")),
                Some("session-from-an-earlier-run"),
            ))
            .unwrap();
        // Reaches the supervisor, which has no worker for this session.
        assert_eq!(post_action(state, &token).await, StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn waiting_push_title_names_the_session_agent() {
        for tool in ["claude", "codex", "opencode"] {
            let name = crate::agents::labels_for(tool).unwrap().0;
            assert_eq!(
                status_push_text(NotificationEvent::Waiting, Some(&name)).0,
                format!("{name} is waiting")
            );
        }
        assert_eq!(
            status_push_text(NotificationEvent::Waiting, Some("Zeta")).0,
            "Zeta is waiting"
        );
        assert_eq!(
            status_push_text(NotificationEvent::Waiting, None).0,
            "Agent is waiting"
        );
        assert_eq!(
            status_push_text(NotificationEvent::Idle, Some("Codex")).0,
            "Session finished"
        );
        assert!(crate::agents::labels_for("not-an-agent").is_none());

        let mut wrapper = crate::session::Instance::new("w", "/tmp/push-title");
        wrapper.tool = "work-claude".to_string();
        wrapper.detect_as = "claude".to_string();
        let claude = crate::agents::labels_for("claude").unwrap().0;
        assert_eq!(agent_display_name(&wrapper), Some(claude));
        wrapper.detect_as.clear();
        wrapper.tool = "codex".to_string();
        assert_eq!(agent_display_name(&wrapper).as_deref(), Some("Codex"));
        wrapper.tool = "unknown-wrapper".to_string();
        assert_eq!(agent_display_name(&wrapper), None);
    }

    #[test]
    fn publish_status_change_carries_the_profile_and_skips_a_no_op() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(4);
        let mut inst = crate::session::Instance::new("t", "/tmp/p");
        inst.source_profile = "work".to_string();
        inst.status = Status::Running;
        let old = inst.status;

        publish_status_change(&tx, &inst, old);
        assert!(
            rx.try_recv().is_err(),
            "an unmoved status publishes nothing"
        );

        inst.status = Status::Stopped;
        publish_status_change(&tx, &inst, old);
        let change = rx.try_recv().expect("the move is published");
        assert_eq!(change.instance_id, inst.id);
        assert_eq!(change.effective_profile, "work");
        assert_eq!((change.old, change.new), (Status::Running, Status::Stopped));
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn write_private_file_replaces_a_readable_temp_file_with_a_private_one() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("store.json.tmp");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut opened = std::fs::File::open(&target).unwrap();

        write_private_file(&target, "sensitive").unwrap();

        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "sensitive");
        // The old inode stays unchanged, so a process that opened the readable temp file sees
        // no new bytes.
        let mut old = String::new();
        opened.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
    }

    #[test]
    fn vapid_keypair_is_generated_once_and_reloaded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.vapid.json");
        let first = VapidKeypair::load_or_generate(&path).unwrap();
        assert!(first.public_b64url.len() > 80);
        assert!(first.private_pem.contains("BEGIN PRIVATE KEY"));
        let second = VapidKeypair::load_or_generate(&path).unwrap();
        assert_eq!(first.public_b64url, second.public_b64url);
        assert_eq!(first.private_pem, second.private_pem);
    }

    #[test]
    fn fallible_subscription_loading_only_accepts_a_missing_file_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subscriptions.json");
        assert!(SubscriptionStore::load(path.clone()).is_ok());

        std::fs::write(&path, "not JSON").unwrap();
        assert!(SubscriptionStore::load(path.clone()).is_err());

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(SubscriptionStore::load(path).is_err());
    }

    /// A GC only removes the generation it observed failing, not one that
    /// replaced it.
    #[tokio::test]
    async fn subscription_generation_gates_stale_gc() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path);

        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "http://localhost:8080".into(),
            login: None,
            registration: String::new(),
            client: None,
        };
        store.upsert(sub.clone()).await.unwrap();
        store.upsert(sub.clone()).await.unwrap();
        let all = store.snapshot().await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].generation, 1);

        assert!(!store.gc_stale(&sub.endpoint, 0).await.unwrap());
        assert_eq!(store.snapshot().await.len(), 1);
        assert!(store.gc_stale(&sub.endpoint, 1).await.unwrap());
        assert_eq!(store.snapshot().await.len(), 0);

        // A row reinserted after removal gets a fresh generation, so a GC observing the old
        // row cannot delete the replacement.
        store.upsert(sub.clone()).await.unwrap();
        let all = store.snapshot().await;
        assert_eq!(all[0].generation, 2);
        assert!(!store.gc_stale(&sub.endpoint, 1).await.unwrap());
        assert_eq!(store.snapshot().await.len(), 1);
    }

    /// Only a retired address waits for Re-subscribe, which makes new keys. A device missing for
    /// another reason, such as a login that ended, signs up again by itself.
    #[tokio::test]
    async fn a_retired_address_stays_so_after_a_restart_until_it_has_new_keys() {
        use super::super::push_send::SendOutcome;
        let dir = tempfile::tempdir().unwrap();
        let start = || SubscriptionStore::load(dir.path().join(SUBSCRIPTIONS_FILE)).unwrap();
        let reason = |store: &SubscriptionStore, at: &str| store.delivery(at)?.last_failure;
        let (gone, other_key, ended) = ("https://p/gone", "https://p/key", "https://p/ended");
        let store = start();
        for (endpoint, outcome) in [
            (gone, Some(SendOutcome::Gone)),
            (other_key, Some(SendOutcome::KeyMismatch)),
            (ended, None),
        ] {
            store.upsert(subscription(endpoint, None)).await.unwrap();
            let row = store.get(endpoint).await.unwrap();
            let removed = match outcome {
                Some(outcome) => store.retire(endpoint, row.generation, outcome).await,
                None => store.gc_stale(endpoint, row.generation).await,
            };
            assert!(removed.unwrap());
        }

        let store = start();
        assert!(store.snapshot().await.is_empty());
        assert_eq!(reason(&store, gone), Some("gone"));
        assert_eq!(reason(&store, other_key), Some("key-mismatch"));
        assert_eq!(reason(&store, ended), None);

        assert!(!store.upsert(subscription(gone, None)).await.unwrap());
        assert!(store.upsert(subscription(ended, None)).await.unwrap());
        let mut renewed = subscription(gone, None);
        renewed.auth = "new-auth".into();
        assert!(store.upsert(renewed).await.unwrap());
        let store = start();
        assert_eq!(reason(&store, gone), None);
        assert_eq!(store.snapshot().await.len(), 2);
    }

    #[tokio::test]
    async fn a_retired_address_is_forgotten_with_its_login_and_when_turned_off() {
        let endpoint = "https://p/a";
        for case in ["signed out", "login expired", "turned off"] {
            let (dir, push) = push_state();
            let logins = crate::server::login::LoginManager::new(Some("pass"));
            let login = logins.create_session(&[1; 32], "203.0.113.7", "UA").await;
            let row = subscription(endpoint, Some(&login));
            push.store.upsert(row).await.unwrap();
            let row = push.store.get(endpoint).await.unwrap();
            let gone = super::super::push_send::SendOutcome::Gone;
            let retired = push.store.retire(endpoint, row.generation, gone).await;
            assert!(retired.unwrap());
            live_subscriptions(&push, &logins, Vec::new()).await;
            assert!(push.store.delivery(endpoint).is_some(), "still signed in");

            match case {
                "signed out" => {
                    let dropped = push.store.drop_login_sessions(&[login]).await;
                    assert_eq!(dropped.unwrap(), 1);
                }
                "login expired" => {
                    logins.invalidate_session(&login).await;
                    live_subscriptions(&push, &logins, Vec::new()).await;
                }
                _ => {
                    let off = push.store.remove_if_owner(endpoint, &[1; 32], None, None);
                    assert!(off.await.unwrap());
                }
            }
            let file = std::fs::read_to_string(dir.path().join(SUBSCRIPTIONS_FILE)).unwrap();
            assert_eq!(file, "[]", "{case}");
        }
    }

    /// The row and its mark are one save: a restart finds the row either live or retired. An older
    /// aoe can read the file too, which no longer says what device it was.
    #[tokio::test]
    async fn an_interrupted_save_leaves_a_row_live_or_retired() {
        use super::super::push_send::SendOutcome;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SUBSCRIPTIONS_FILE);
        let store = SubscriptionStore::load(path.clone()).unwrap();
        let endpoint = "https://p/a";
        let mut row = subscription(endpoint, Some("login"));
        row.client = Some([1; 32]);
        store.upsert(row).await.unwrap();
        let row = store.get(endpoint).await.unwrap();

        // The save can't finish, since something is in the way of its first file.
        let unfinished = path.with_extension("json.tmp");
        std::fs::create_dir(&unfinished).unwrap();
        let retired = store.retire(endpoint, row.generation, SendOutcome::Gone);
        assert!(retired.await.is_err());
        let restarted = SubscriptionStore::load(path.clone()).unwrap();
        assert!(restarted.get(endpoint).await.is_some());
        assert_eq!(restarted.delivery(endpoint), None);

        std::fs::remove_dir(&unfinished).unwrap();
        let again = store.retire(endpoint, row.generation, SendOutcome::Gone);
        assert!(!again.await.unwrap(), "already gone from memory");
        let restarted = SubscriptionStore::load(path.clone()).unwrap();
        assert!(restarted.get(endpoint).await.is_none());
        assert!(restarted.delivery(endpoint).is_some());
        let raw = std::fs::read_to_string(&path).unwrap();
        let left = serde_json::from_str::<Vec<Subscription>>(&raw)
            .unwrap()
            .remove(0);
        assert_eq!((left.user_agent.as_str(), left.client), ("", None));
    }

    #[tokio::test]
    async fn a_removal_that_was_not_saved_is_saved_by_the_next_try() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path.clone());
        store
            .upsert(Subscription {
                endpoint: "https://push.example/abc".into(),
                p256dh: "pk".into(),
                auth: "auth".into(),
                owner_token_hash: [1u8; 32],
                user_agent: "UA".into(),
                created_at: Timestamp::now(),
                generation: 0,
                origin: "http://localhost:8080".into(),
                login: None,
                registration: String::new(),
                client: None,
            })
            .await
            .unwrap();
        assert!(!store.has_unsaved_changes());

        // Make the store path a directory so the next write fails.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let remove = || store.remove_if_owner("https://push.example/abc", &[1u8; 32], None, None);
        assert!(remove().await.is_err());
        assert!(store.has_unsaved_changes());
        assert!(store.is_registered("https://push.example/abc").await);

        // The row is already gone from memory, but a restart would bring it back.
        std::fs::remove_dir(&path).unwrap();
        assert!(!remove().await.unwrap());
        assert!(!store.has_unsaved_changes());
        assert!(!store.is_registered("https://push.example/abc").await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
    }

    #[tokio::test]
    async fn no_op_cleanup_retry_persists_a_deletion_whose_write_was_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path.clone());
        store
            .upsert(subscription("https://p/a", Some("gone-session")))
            .await
            .unwrap();
        assert!(!store.has_unsaved_changes());

        // A cleanup drops the row in memory, then its queued write never runs: the writer
        // that held the lock clears the store-wide flag before the cleanup can write.
        {
            let mut guard = store.subs.write().await;
            guard.remove("https://p/a");
            store.mark_dirty(&["https://p/a".to_string()]);
        }
        store.pending_persist.store(false, Ordering::SeqCst);

        // A retry for a session no longer in memory drops nothing, yet the deletion is
        // still unsaved and must reach disk.
        assert_eq!(
            store
                .drop_login_sessions(&["unrelated".to_string()])
                .await
                .unwrap(),
            0
        );
        let on_disk: Vec<Subscription> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(on_disk.is_empty());
    }

    #[test]
    fn session_pushes_target_the_active_dashboard_device_and_fall_back() {
        let sub = |endpoint: &str, client: Option<[u8; 32]>| Subscription {
            endpoint: endpoint.into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example".into(),
            login: None,
            registration: "reg-1".into(),
            client,
        };
        let all = || {
            vec![
                sub("https://p/desktop", Some([1u8; 32])),
                sub("https://p/phone", Some([2u8; 32])),
                sub("https://p/legacy", None),
            ]
        };
        let endpoints = |subs: Vec<Subscription>| {
            let mut names: Vec<String> = subs.into_iter().map(|s| s.endpoint).collect();
            names.sort();
            names
        };

        assert_eq!(
            endpoints(select_subscriptions_for_device(all(), Some([1u8; 32]))),
            ["https://p/desktop"],
            "only the active dashboard device is notified"
        );
        assert_eq!(
            endpoints(select_subscriptions_for_device(all(), Some([3u8; 32]))).len(),
            3,
            "an active device without a subscription notifies every subscriber"
        );
        assert_eq!(
            endpoints(select_subscriptions_for_device(all(), None)).len(),
            3,
            "no active dashboard device notifies every subscriber"
        );

        let mut with_originless_match = all();
        let mut originless = sub("https://p/originless", Some([4u8; 32]));
        originless.origin.clear();
        with_originless_match.push(originless);
        assert_eq!(
            endpoints(select_subscriptions_for_device(
                with_originless_match,
                Some([4u8; 32])
            ))
            .len(),
            4,
            "a subscription without an origin cannot select itself alone"
        );
    }

    #[test]
    fn silent_pushes_skip_apple_and_the_app() {
        let cases = [
            ("https://web.push.apple.com/QGuQyavXutnMH8r", false),
            ("https://api.push.apple.com/3/device/abc", false),
            ("https://fcm.googleapis.com/fcm/send/abc", true),
            ("https://updates.push.services.mozilla.com/wpush/v2/x", true),
            ("https://wns2-bn3p.notify.windows.com/w/?token=x", true),
            ("https://push.apple.com.evil.example/x", true),
            ("https://notpush.apple.com/x", true),
            ("not a url", true),
            ("expo:ExponentPushToken[example]", false),
        ];
        for (endpoint, silent_ok) in cases {
            let sub = Subscription {
                endpoint: endpoint.into(),
                p256dh: "pk".into(),
                auth: "auth".into(),
                owner_token_hash: [1u8; 32],
                user_agent: "UA".into(),
                created_at: Timestamp::now(),
                generation: 0,
                origin: String::new(),
                login: None,
                registration: String::new(),
                client: None,
            };
            assert_eq!(accepts_silent_push(&sub), silent_ok, "{endpoint}");
        }
    }

    /// A later success does not erase the last failure, so the client can compare the
    /// two timestamps; a failure keeps the most recent reason. Too large a message is neither.
    #[tokio::test]
    async fn delivery_record_tracks_latest_success_and_failure() {
        use super::super::push_send::SendOutcome;
        let tmp = tempfile::tempdir().unwrap();
        let store = SubscriptionStore::load_or_empty(tmp.path().join("s.json"));
        let ep = "https://push.example/abc";
        store.upsert(subscription(ep, None)).await.unwrap();
        let sub = store.get(ep).await.unwrap();
        assert_eq!(store.delivery(ep), None);

        store.record_delivery(&sub, SendOutcome::Failed).await;
        store.record_delivery(&sub, SendOutcome::KeyMismatch).await;
        store.record_delivery(&sub, SendOutcome::TooLarge).await;
        let rec = store.delivery(ep).unwrap();
        assert_eq!(rec.last_failure, Some("key-mismatch"));
        assert!(rec.last_success_at.is_none() && rec.last_failure_at.is_some());

        store.record_delivery(&sub, SendOutcome::Delivered).await;
        let after = store.delivery(ep).unwrap();
        assert!(after.last_success_at >= rec.last_failure_at);
        assert_eq!(after.last_failure, Some("key-mismatch"));
    }

    #[tokio::test]
    async fn only_a_retired_subscription_leaves_a_delivery_record() {
        use crate::server::push_send::SendOutcome;
        let tmp = tempfile::tempdir().unwrap();
        let push = PushState::init(tmp.path()).unwrap();
        let store = &push.store;
        let sub = |endpoint: &str| Subscription {
            endpoint: endpoint.into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "http://localhost:8080".into(),
            login: None,
            registration: String::new(),
            client: None,
        };
        for endpoint in ["https://p/unsub", "https://p/dead"] {
            store.upsert(sub(endpoint)).await.unwrap();
            let row = store.get(endpoint).await.unwrap();
            store.record_delivery(&row, SendOutcome::Failed).await;
        }

        let dead_generation = store.get("https://p/dead").await.unwrap().generation;
        assert!(store
            .remove_if_owner("https://p/unsub", &[1u8; 32], None, None)
            .await
            .unwrap());
        assert!(store
            .retire("https://p/dead", dead_generation, SendOutcome::Gone)
            .await
            .unwrap());

        // A send that waited while its device was removed; the key is no key, so it can't go out.
        let client = super::super::push_send::build_client().unwrap();
        let login = crate::server::login::LoginManager::new(None);
        let late = deliver(&push, &login, &client, &sub("https://p/unsub"), &"x", 60).await;
        assert_eq!(late, SendOutcome::Gone);

        assert_eq!(store.delivery("https://p/unsub"), None);
        assert!(store.delivery("https://p/dead").is_some());
    }

    #[tokio::test]
    async fn remove_if_owner_blocks_cross_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path);

        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "http://localhost:8080".into(),
            login: None,
            registration: String::new(),
            client: None,
        };
        store.upsert(sub).await.unwrap();

        // Different owner must not succeed.
        let removed = store
            .remove_if_owner("https://push.example/abc", &[2u8; 32], None, None)
            .await
            .unwrap();
        assert!(!removed);
        assert_eq!(store.snapshot().await.len(), 1);

        // Correct owner succeeds.
        let removed = store
            .remove_if_owner("https://push.example/abc", &[1u8; 32], None, None)
            .await
            .unwrap();
        assert!(removed);
        assert_eq!(store.snapshot().await.len(), 0);
    }

    #[test]
    fn build_push_url_joins_origin_and_path() {
        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "http://localhost:42041".into(),
            login: None,
            registration: String::new(),
            client: None,
        };
        assert_eq!(
            build_push_url(&sub, "/session/abc").as_deref(),
            Some("http://localhost:42041/session/abc")
        );
    }

    #[test]
    fn build_push_url_trims_origin_trailing_slash() {
        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example.com/".into(),
            login: None,
            registration: String::new(),
            client: None,
        };
        assert_eq!(
            build_push_url(&sub, "/").as_deref(),
            Some("https://aoe.example.com/")
        );
    }

    #[test]
    fn build_push_url_none_for_empty_origin() {
        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: String::new(),
            login: None,
            registration: String::new(),
            client: None,
        };
        assert_eq!(build_push_url(&sub, "/session/abc"), None);
    }

    #[test]
    fn dwell_starts_on_enter_waiting_and_clears_on_exit() {
        let mut dwell: HashMap<String, DwellState> = HashMap::new();
        let id = "sess-1".to_string();

        // Enter Waiting: dwell starts.
        handle_status_change(
            &mut dwell,
            StatusChange {
                instance_id: id.clone(),
                instance_title: "my session".to_string(),
                effective_profile: "default".into(),
                old: Status::Running,
                new: Status::Waiting,
                at: Timestamp::now(),
                publication_fence: PublicationFence::capture(),
                restores_prior: false,
                boot_seed: false,
            },
        );
        assert!(dwell.get(&id).unwrap().waiting_since.is_some());
        assert_eq!(dwell.get(&id).unwrap().title, "my session");

        // Leave Waiting: dwell clears (but entry still exists so
        // last_notified survives for cooldown checking).
        handle_status_change(
            &mut dwell,
            StatusChange {
                instance_id: id.clone(),
                instance_title: "my session".to_string(),
                effective_profile: "default".into(),
                old: Status::Waiting,
                new: Status::Running,
                at: Timestamp::now(),
                publication_fence: PublicationFence::capture(),
                restores_prior: false,
                boot_seed: false,
            },
        );
        assert!(dwell.get(&id).unwrap().waiting_since.is_none());
    }

    #[test]
    fn a_status_notification_is_withdrawn_when_the_session_leaves_that_status() {
        use NotificationEvent::{Error, Idle, Waiting};
        let change = |old, new| StatusChange {
            instance_id: "s".into(),
            instance_title: String::new(),
            effective_profile: "default".into(),
            old,
            new,
            at: Timestamp::now(),
            publication_fence: PublicationFence::capture(),
            restores_prior: false,
            boot_seed: false,
        };
        let cases = [
            (Waiting, Status::Running, false, Withdraw::Status(8)),
            (Idle, Status::Running, false, Withdraw::Status(8)),
            (Error, Status::Running, false, Withdraw::Status(8)),
            (Error, Status::Starting, false, Withdraw::Nothing),
            (Error, Status::Error, false, Withdraw::Nothing),
            (Idle, Status::Stopped, false, Withdraw::All),
            (Idle, Status::Stopped, true, Withdraw::Nothing),
        ];
        for (event, new, auto_stop, want) in cases {
            let shown = DwellState {
                shown: Some((event, 7)),
                ..DwellState::default()
            };
            let mut dwell = HashMap::from([("s".to_string(), shown)]);
            let got = withdrawn_by(&mut dwell, &change(Status::Unknown, new), auto_stop);
            assert_eq!(got, want, "{event:?} to {new:?}, auto_stop={auto_stop}");
            // What stayed is withdrawn once the session runs again, and nothing is twice.
            handle_status_change(&mut dwell, change(Status::Unknown, new));
            let again = withdrawn_by(&mut dwell, &change(new, Status::Running), false);
            let want = match want {
                Withdraw::Nothing => Withdraw::Status(8),
                _ => Withdraw::Nothing,
            };
            assert_eq!(again, want, "{event:?} to {new:?}, then running");
        }
    }

    /// A state whose push service is a local server that tells which device each push was for:
    /// `phone`, whose dashboard is in front, or `laptop`. It refuses pushes while the flag is set.
    async fn state_with_two_devices(
        rows: Vec<crate::session::Instance>,
    ) -> (
        Arc<AppState>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        Arc<AtomicBool>,
    ) {
        use p256::elliptic_curve::sec1::ToSec1Point;
        let (tx, sent) = tokio::sync::mpsc::unbounded_channel();
        let down = Arc::new(AtomicBool::new(false));
        let refuses = down.clone();
        let service = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            tx.send(uri.path().trim_start_matches('/').to_string())
                .unwrap();
            if refuses.load(Ordering::SeqCst) {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CREATED
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, service).await });

        let push = PushState::init(&crate::session::get_app_dir().unwrap()).unwrap();
        let key = p256::SecretKey::from_slice(&[7; 32]).unwrap().public_key();
        for (device, client) in [("phone", [1; 32]), ("laptop", [2; 32])] {
            let mut sub = subscription(&format!("http://{addr}/{device}"), None);
            sub.p256dh = base64_url_encode(key.to_sec1_point(false).as_bytes());
            sub.auth = base64_url_encode(&[9; 16]);
            sub.client = Some(client);
            push.store.upsert(sub).await.unwrap();
        }
        let state = crate::server::test_support::build_test_app_state_configured(rows, |s| {
            s.push = Some(Arc::new(push));
            s.push_enabled = true;
        });
        let window = crate::server::state::WebPresenceKey {
            client: [1; 32],
            window: "w".into(),
        };
        state.set_web_presence(window, true, Some("another session".into()));
        (state, sent, down)
    }

    /// The devices that got a push since the last call, once every send has ended.
    async fn devices_sent(
        state: &Arc<AppState>,
        sent: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Vec<String> {
        crate::server::test_support::drain_runtime_work_for_test(state).await;
        std::iter::from_fn(|| sent.try_recv().ok()).collect()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_status_notification_is_remembered_and_withdrawn_only_where_it_was_sent() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("s", "/tmp");
        row.status = Status::Waiting;
        let id = row.id.clone();
        let mut archived = crate::session::Instance::new("a", "/tmp");
        archived.archived_at = Some(Timestamp::now());
        let mut trashed = crate::session::Instance::new("t", "/tmp");
        trashed.trash();
        let gone = [archived.id.clone(), trashed.id.clone()];
        let (state, mut sent, down) = state_with_two_devices(vec![row, archived, trashed]).await;
        let entered = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(60));
        let waiting = DwellState {
            waiting_since: entered,
            ..DwellState::default()
        };
        let mut dwell = HashMap::from([(id.clone(), waiting)]);
        for id in gone {
            let shown = Some((NotificationEvent::Idle, 7));
            let stopped = DwellState {
                shown,
                ..DwellState::default()
            };
            dwell.insert(id, stopped);
        }
        let client = super::super::push_send::build_client().unwrap();
        fire_due_pushes(state.clone(), &client, &mut dwell, &mut None).await;
        let shown = dwell[&id].shown.map(|(event, _)| event);
        assert_eq!(shown, Some(NotificationEvent::Waiting));
        assert_eq!(dwell.len(), 1, "archived and trashed ones are forgotten");
        assert_eq!(devices_sent(&state, &mut sent).await, ["phone"]);

        // A clear that failed is sent again by the next one, one that arrived is not.
        for (refused, want) in [
            (true, vec!["phone"]),
            (false, vec!["phone"]),
            (false, vec![]),
        ] {
            down.store(refused, Ordering::SeqCst);
            clear_session_pushes(&state, &id);
            assert_eq!(devices_sent(&state, &mut sent).await, want);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_device_gets_at_most_five_withdrawals_a_day() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, mut sent, down) = state_with_two_devices(vec![]).await;
        let push = state.push.clone().unwrap();
        let subs = push.store.snapshot().await;
        use super::super::acp_ws::{
            trigger_access_request_clear_push as answer, trigger_access_request_push as ask,
        };
        for id in [1, 2] {
            ask(&state, &id.to_string(), "Asks", id).await;
        }
        answer(&state, "1", 1).await;
        assert_eq!(devices_sent(&state, &mut sent).await.len(), 6);

        // The answered approval counts, a refused withdrawal does not.
        let cases = [
            ("phone", true, true),
            ("phone", false, true),
            ("phone", false, true),
            ("phone", false, true),
            ("phone", false, true),
            ("phone", false, false),
            ("laptop", false, true),
        ];
        for (n, (device, refused, goes_out)) in cases.into_iter().enumerate() {
            let session = n.to_string();
            let sub = subs.iter().find(|sub| sub.endpoint.ends_with(device));
            let sub = std::slice::from_ref(sub.unwrap());
            assert!(push.note_shown(&session_tag(&session), 1, sub));
            down.store(refused, Ordering::SeqCst);
            clear_session_pushes(&state, &session);
            let want = if goes_out { vec![device] } else { vec![] };
            assert_eq!(devices_sent(&state, &mut sent).await, want, "{n}");
        }
        answer(&state, "2", 2).await;
        let both = devices_sent(&state, &mut sent).await;
        assert_eq!(both.len(), 2, "an approval is never held back");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_is_withdrawn_only_where_its_notification_went() {
        use super::super::acp_ws::{
            trigger_access_request_clear_push as answer, trigger_access_request_push as ask,
            trigger_approval_clear_push,
        };
        let _home = crate::session::test_support::isolate_app_dir();
        let (state, mut sent, _) = state_with_two_devices(vec![]).await;
        let push = state.push.clone().unwrap();
        let subs = push.store.snapshot().await;

        // Answered in the dashboard before any notification: nothing to withdraw or to count.
        for n in 0..MAX_WITHDRAWALS {
            trigger_approval_clear_push(&state, "s", &n.to_string(), 9).await;
        }
        assert!(devices_sent(&state, &mut sent).await.is_empty());
        for (session, id) in [("s", 1), ("other", 2)] {
            assert!(push.note_shown(&session_tag(session), 1, &subs[..1]));
            clear_session_pushes(&state, session);
            assert_eq!(devices_sent(&state, &mut sent).await.len(), 1, "{session}");

            ask(&state, session, "Asks", id).await;
            answer(&state, session, id).await;
            assert_eq!(devices_sent(&state, &mut sent).await.len(), 4, "{session}");
        }

        // A request answered while its notification is on its way sends none, also after the
        // clear of another kind.
        answer(&state, "s", 3).await;
        clear_session_pushes(&state, "other");
        assert!(devices_sent(&state, &mut sent).await.is_empty());
        ask(&state, "s", "Asks", 3).await;
        assert!(devices_sent(&state, &mut sent).await.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_trashed_session_takes_its_notifications_along() {
        use axum::response::IntoResponse;
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("s", "/tmp");
        row.source_profile = "default".into();
        row.status = Status::Stopped;
        let id = row.id.clone();
        let (state, mut sent, _) = state_with_two_devices(vec![row]).await;
        crate::server::test_support::seed_native_rows_for_test(&state).await;

        // The login came before its notice was handled.
        fire_sandbox_login_push(state.clone(), &id, "claude").await;
        assert!(devices_sent(&state, &mut sent).await.is_empty());
        let blocked = crate::session::SandboxLoginRequired {
            tool: "claude".into(),
            credential: "/tmp/login".into(),
            profile: None,
            command: None,
        };
        let origin = crate::server::sandbox_login::LaunchOrigin::Unattended;
        let login = &state.session_service.sandbox_login;
        login.hold(&id, origin, &blocked);
        fire_sandbox_login_push(state.clone(), &id, "claude").await;
        fire_wake_fired_push(state.clone(), &id, "s", None).await;
        assert_eq!(devices_sent(&state, &mut sent).await, ["phone", "phone"]);

        let response =
            crate::server::api::trash_session(State(state.clone()), axum::extract::Path(id), None);
        assert_eq!(response.await.into_response().status(), StatusCode::OK);
        assert_eq!(devices_sent(&state, &mut sent).await, ["phone", "phone"]);
    }

    /// The worker closes a notification without a `seq` on every clear of its tag.
    #[test]
    fn a_wakeup_outlives_the_clear_of_the_status_notification_it_replaces() {
        let (_dir, push) = push_state();
        let (tag, phone) = (session_tag("s"), [subscription("https://p/a", None)]);
        let status = Timestamp::now().as_millis();
        let wake = wake_seq();
        assert!(push.note_shown(&tag, wake, &phone));
        // The status sender can be the later one to note its older notification.
        assert!(push.note_shown(&tag, status, &phone));
        assert!(push.take_shown(&tag, status + 1).is_empty());
        let payload = wake_fired_payload("s", "", None, "https://aoe.example.test/", wake);
        assert_eq!(payload["tag"], tag);
        assert_eq!(payload["seq"], wake);

        // A stop withdraws it, also when the sender notes it after the clear.
        assert_eq!(push.take_shown(&tag, wake + 1).len(), 1);
        assert!(!push.note_shown(&tag, wake, &phone));
    }

    #[test]
    fn a_status_notification_does_not_replace_a_login_request() {
        let login = SandboxLoginPush::new("s", "claude", None);
        assert_ne!(login.tag, session_tag("s"));
        // Without a `seq`, a late clear closes a newer request.
        assert_eq!(login.payload("s", "https://aoe.example.test/", 7)["seq"], 7);
    }

    /// #5671: a Retry's rollback to Error resumes the earlier error instead of arming a second
    /// "errored" push. Any other launch failure, such as a Terminal launch or a Retry's new worker
    /// failing, is new and notifies again once the cooldown has passed.
    #[test]
    fn only_a_retry_rollback_resumes_the_earlier_error() {
        let change = |old, new, restores_prior| StatusChange {
            instance_id: "sess-5671".into(),
            instance_title: "retry".into(),
            effective_profile: "default".into(),
            old,
            new,
            at: Timestamp::now(),
            publication_fence: PublicationFence::capture(),
            restores_prior,
            boot_seed: false,
        };
        let watch = crate::server::state::WebWatch::Nothing;
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        // (statuses before the launch, whether the error already notified and its cooldown has
        // passed, whether a tick selected it but the live row was already Starting, whether the
        // Error is a rollback, notifications due)
        let cases = [
            (vec![Status::Running, Status::Error], true, false, true, 0),
            (vec![Status::Running, Status::Error], false, false, true, 1),
            (vec![Status::Running, Status::Error], false, true, true, 1),
            (vec![Status::Running, Status::Error], true, false, false, 1),
        ];
        for (before, notified, skipped, rollback, want) in cases {
            let mut dwell: HashMap<String, DwellState> = HashMap::new();
            for pair in before.windows(2) {
                handle_status_change(&mut dwell, change(pair[0], pair[1], false));
            }
            if notified {
                assert_eq!(due_events(&mut dwell, &watch, later).len(), 1, "{before:?}");
                dwell.get_mut("sess-5671").unwrap().last_notified = None;
            }
            if skipped {
                let due = due_events(&mut dwell, &watch, later);
                assert_eq!(due.len(), 1, "{before:?}");
                due.into_iter().for_each(|due| put_back(&mut dwell, due));
            }
            let prior = *before.last().unwrap();
            handle_status_change(&mut dwell, change(prior, Status::Starting, false));
            handle_status_change(
                &mut dwell,
                change(Status::Starting, Status::Error, rollback),
            );
            let due = due_events(&mut dwell, &watch, later);
            assert_eq!(
                due.len(),
                want,
                "{before:?} notified={notified} skipped={skipped} rollback={rollback}"
            );
        }
    }

    #[test]
    fn a_boot_seed_arms_no_push() {
        let watch = crate::server::state::WebWatch::Nothing;
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        for new in [Status::Idle, Status::Waiting, Status::Error] {
            let mut dwell: HashMap<String, DwellState> = HashMap::new();
            handle_status_change(
                &mut dwell,
                StatusChange {
                    instance_id: "sess-seed".into(),
                    instance_title: "seed".into(),
                    effective_profile: "default".into(),
                    old: Status::Running,
                    new,
                    at: Timestamp::now(),
                    publication_fence: PublicationFence::capture(),
                    restores_prior: false,
                    boot_seed: true,
                },
            );
            assert!(due_events(&mut dwell, &watch, later).is_empty(), "{new:?}");
        }
    }

    #[test]
    fn due_events_hold_sessions_a_window_shows_until_it_stops_showing_them() {
        use crate::server::state::WebWatch;
        let now = std::time::Instant::now();
        let elapsed = now - std::time::Duration::from_millis(DWELL_WAITING_MS + 1);
        let waiting = |title: &str| DwellState {
            waiting_since: Some(elapsed),
            title: title.to_string(),
            ..DwellState::default()
        };
        let mut dwell = HashMap::from([
            ("focused".to_string(), waiting("f")),
            ("other".to_string(), waiting("o")),
        ]);
        let ids = |fired: Vec<Due>| {
            let mut ids: Vec<String> = fired.into_iter().map(|due| due.id).collect();
            ids.sort();
            ids
        };

        let focus_window =
            WebWatch::Sessions(std::collections::HashSet::from(["focused".to_string()]));
        assert_eq!(
            ids(due_events(&mut dwell, &focus_window, now)),
            ["other"],
            "a focus window must not hold back other sessions"
        );
        assert!(
            dwell["focused"].waiting_since.is_some(),
            "held dwell stays armed"
        );
        assert!(
            dwell["other"].waiting_since.is_none(),
            "fired dwell is disarmed"
        );

        assert_eq!(
            ids(due_events(&mut dwell, &WebWatch::Nothing, now)),
            ["focused"],
            "the held session fires once no window shows it"
        );
        assert!(due_events(&mut dwell, &WebWatch::Nothing, now).is_empty());
    }

    #[test]
    fn should_fire_respects_per_session_override() {
        use crate::session::config::WebConfig;
        use crate::session::Instance;

        let web = WebConfig {
            notifications_enabled: true,
            notify_on_waiting: true,
            notify_on_idle: false, // globally off
            notify_on_error: true,
            notify_on_wake_fire: true,
            ..WebConfig::default()
        };

        // No instance (session not in state): fall back to web defaults.
        assert!(should_fire(NotificationEvent::Waiting, &web, None));
        assert!(!should_fire(NotificationEvent::Idle, &web, None));
        assert!(should_fire(NotificationEvent::Error, &web, None));

        // Instance with no overrides: inherits web defaults.
        let mut inst = Instance::new("t", "/tmp");
        assert!(should_fire(NotificationEvent::Waiting, &web, Some(&inst)));
        assert!(!should_fire(NotificationEvent::Idle, &web, Some(&inst)));
        assert!(should_fire(NotificationEvent::Error, &web, Some(&inst)));

        // Session opts INTO idle despite global default off; this is
        // the "I want to babysit this one long session" case.
        inst.notify_on_idle = Some(true);
        assert!(should_fire(NotificationEvent::Idle, &web, Some(&inst)));

        // Session opts OUT of waiting despite global on; this is the
        // "stop spamming me about this noisy session" case.
        inst.notify_on_waiting = Some(false);
        assert!(!should_fire(NotificationEvent::Waiting, &web, Some(&inst)));

        // Error unaffected: per-event-type overrides don't cross-pollute.
        assert!(should_fire(NotificationEvent::Error, &web, Some(&inst)));
    }

    #[test]
    fn notification_delivery_requires_a_current_live_matching_status() {
        use crate::session::Instance;

        let mut inst = Instance::new("t", "/tmp");
        inst.status = Status::Waiting;
        assert!(notification_matches_live_instance(
            NotificationEvent::Waiting,
            &inst
        ));
        assert!(!notification_matches_live_instance(
            NotificationEvent::Error,
            &inst
        ));

        // Trash deliberately stops the pane.
        inst.trash();
        assert!(!notification_matches_live_instance(
            NotificationEvent::Waiting,
            &inst
        ));
    }

    fn push_test_state(dir: &Path) -> Arc<AppState> {
        let push = Arc::new(PushState::init(dir).unwrap());
        crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
            state.push = Some(push);
            state.read_only = false;
        })
    }

    async fn subscribe_as_first_owner(state: &Arc<AppState>, endpoint: &str) -> StatusCode {
        let body = SubscribeBody {
            endpoint: endpoint.into(),
            keys: SubscribeKeys {
                p256dh: "key".into(),
                auth: "auth".into(),
            },
        };
        let result = subscribe(
            State(state.clone()),
            super::super::peer::ConnectionPeer::Tcp("127.0.0.1:9".parse().unwrap()),
            Some(Extension(AuthenticatedTokenHash([1; 32]))),
            None,
            None,
            HeaderMap::new(),
            Ok(Json(body)),
        )
        .await;
        result.unwrap_or_else(|response| response.status())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn subscribe_takes_only_public_https_and_the_phone_apps_address() {
        let _home = crate::session::test_support::isolate_app_dir();
        let tmp = tempfile::tempdir().unwrap();
        let state = push_test_state(tmp.path());
        for endpoint in [
            "http://push.example/x",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "expo:https://push.example/x",
            "expo:ExponentPushToken[]",
            "expo:ExponentPushToken[a]/x",
        ] {
            let status = subscribe_as_first_owner(&state, endpoint).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint}");
        }
        for endpoint in [
            "https://fcm.googleapis.com/fcm/send/x",
            "expo:ExponentPushToken[example]",
        ] {
            let accepted = subscribe_as_first_owner(&state, endpoint).await;
            assert_eq!(accepted, StatusCode::NO_CONTENT, "{endpoint}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn another_owner_cannot_test_a_subscription() {
        let _home = crate::session::test_support::isolate_app_dir();
        let tmp = tempfile::tempdir().unwrap();
        let state = push_test_state(tmp.path());
        let endpoint = "https://fcm.googleapis.com/fcm/send/x";
        assert_eq!(
            subscribe_as_first_owner(&state, endpoint).await,
            StatusCode::NO_CONTENT
        );
        let stranger = || Some(Extension(AuthenticatedTokenHash([2; 32])));
        let body = || {
            Ok(Json(EndpointBody {
                endpoint: endpoint.into(),
            }))
        };
        let tested = test(State(state.clone()), stranger(), None, body()).await;
        assert_eq!(tested.err().unwrap().status(), StatusCode::FORBIDDEN);
        let push = state.push.as_ref().unwrap();
        assert!(push.store.get(endpoint).await.is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_push_skips_a_row_ordinary_notifications_skip() {
        let _home = crate::session::test_support::isolate_app_dir();
        let tmp = tempfile::tempdir().unwrap();
        let push = Arc::new(PushState::init(tmp.path()).unwrap());
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.push = Some(push.clone());
                state.read_only = false;
                state.login_manager =
                    Arc::new(crate::server::login::LoginManager::new(Some("pass")));
            });
        let endpoint = "https://fcm.googleapis.com/fcm/send/x";
        push.store
            .upsert(subscription(endpoint, None))
            .await
            .unwrap();
        let body = || {
            Ok(Json(EndpointBody {
                endpoint: endpoint.into(),
            }))
        };
        let Ok(Json(result)) = test(
            State(state.clone()),
            Some(Extension(AuthenticatedTokenHash([0; 32]))),
            None,
            body(),
        )
        .await
        else {
            panic!("an unbound row is skipped, not refused");
        };
        assert_eq!(result.delivered, 0);
        assert_eq!(result.reason, Some("ineligible"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vapid_key_and_subscription_store_are_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let vapid = tmp.path().join("push.vapid.json");
        let subs = tmp.path().join("push.subscriptions.json");
        for stale in ["push.vapid.json.tmp", "push.subscriptions.json.tmp"] {
            let stale = tmp.path().join(stale);
            std::fs::write(&stale, "").unwrap();
            std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        VapidKeypair::load_or_generate(&vapid).unwrap();
        let store = SubscriptionStore::load_or_empty(subs.clone());
        let sub = Subscription {
            endpoint: "https://push.example/abc".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1u8; 32],
            user_agent: "UA".into(),
            created_at: Timestamp::now(),
            generation: 0,
            origin: "http://localhost:8080".into(),
            login: None,
            registration: "reg-test".into(),
            client: None,
        };
        store.upsert(sub).await.unwrap();
        for path in [vapid, subs] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
    }

    #[tokio::test]
    async fn a_queued_send_stays_valid_after_an_unchanged_repost_only() {
        let (_dir, push) = push_state();
        let login = crate::server::login::LoginManager::new(None);
        let endpoint = "https://p/a";
        let mut sub = subscription(endpoint, None);
        push.store.upsert(sub.clone()).await.unwrap();
        let queued = push.store.get(endpoint).await.unwrap();

        sub.registration = "fresh-id".into();
        push.store.upsert(sub.clone()).await.unwrap();
        let row = push.store.get(endpoint).await.unwrap();
        assert_eq!(row.registration, TEST_REGISTRATION);
        assert!(subscription_is_current(&push, &login, &queued).await);

        sub.auth = "new-auth".into();
        push.store.upsert(sub).await.unwrap();
        assert!(!subscription_is_current(&push, &login, &queued).await);
        let late = super::super::push_send::SendOutcome::Failed;
        push.store.record_delivery(&queued, late).await;
        assert_eq!(push.store.delivery(endpoint), None, "said of the old row");
        let removed = push.store.gc_stale(endpoint, queued.generation).await;
        assert!(!removed.unwrap(), "a 410 for the old keys");
    }

    #[tokio::test]
    async fn upsert_does_not_revive_registration_after_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path);

        let sub = subscription("https://p/a", None);
        store.upsert(sub.clone()).await.unwrap();

        // Retire the row, as an unsubscribe does.
        assert!(store
            .remove_if_owner("https://p/a", &[0u8; 32], None, None)
            .await
            .unwrap());

        // A later registration must keep its own identity instead of reviving the retired one.
        let mut replacement = sub.clone();
        replacement.registration = "fresh-id".into();
        store.upsert(replacement).await.unwrap();
        assert_eq!(
            store.get("https://p/a").await.unwrap().registration,
            "fresh-id"
        );
    }

    #[tokio::test]
    async fn mark_dirty_does_not_lower_an_existing_newer_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push.subscriptions.json");
        let store = SubscriptionStore::load_or_empty(path);

        // Simulate a newer marker already published for the endpoint, ahead of the counter.
        store
            .endpoint_dirty_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("https://p/a".to_string(), 5);

        // A later mark_dirty allocates a lower revision, but it must not replace the
        // newer marker already present.
        store.mark_dirty(&["https://p/a".to_string()]);
        let rev = store
            .endpoint_dirty_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("https://p/a")
            .copied()
            .unwrap_or(0);
        assert!(rev >= 5, "dirty revision moved backwards: {rev}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_forwards_a_plugin_choice_and_text_reply_to_its_worker() {
        use crate::plugin::worker_requests::WorkerInput;
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        crate::session::test_support::install_agent_plugin(
            "acme.desks",
            "id = \"acme.desks\"\nname = \"Desks\"\nversion = \"1.0.0\"\napi_version = 1\ncapabilities = [\"notifications\"]\n",
        );
        let manifest_hash = crate::plugin::registry()
            .get("acme.desks")
            .unwrap()
            .manifest_hash
            .clone();
        let state = action_state(dir.path(), |state| {
            state.plugin_host = Some(
                crate::plugin::host::PluginHost::new(
                    &crate::session::get_app_dir().unwrap(),
                    "default",
                    None,
                    state.runtime.work.clone(),
                )
                .unwrap(),
            );
        });
        let host = state.plugin_host.clone().unwrap();
        let mut stdin = host
            .register_test_inbound("acme.desks", &manifest_hash)
            .await;
        let push = state.push.clone().unwrap();
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();
        let device = device_id("https://p/a");
        let choice = push
            .sign_action(&plugin_payload(&device, "ship", 7, false))
            .unwrap();
        let reply = push
            .sign_action(&plugin_payload(&device, "reply", 7, true))
            .unwrap();
        async fn recv_frame(
            stdin: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerInput>,
        ) -> serde_json::Value {
            match stdin.recv().await.unwrap() {
                WorkerInput::Reliable(line) => {
                    serde_json::from_str::<serde_json::Value>(&line).unwrap()
                }
                _ => panic!("expected a reliable frame"),
            }
        }

        assert_eq!(
            post_action(state.clone(), &choice).await,
            StatusCode::NO_CONTENT
        );
        let frame = recv_frame(&mut stdin).await;
        assert_eq!(frame["method"], "plugin.notify.action");
        assert_eq!(
            frame["params"],
            serde_json::json!({"tag": "c-1", "action": "ship"})
        );

        let long = "x".repeat(MAX_PLUGIN_REPLY_CHARS + 1);
        for (text, status) in [
            (None, StatusCode::BAD_REQUEST),
            (Some("   "), StatusCode::BAD_REQUEST),
            (Some(long.as_str()), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            assert_eq!(
                post_action_reply(state.clone(), &reply, text).await,
                status,
                "{text:?}"
            );
            assert!(stdin.try_recv().is_err(), "{text:?}");
        }
        assert_eq!(
            post_action_reply(state.clone(), &reply, Some("Approve it")).await,
            StatusCode::NO_CONTENT
        );
        let frame = recv_frame(&mut stdin).await;
        assert_eq!(
            frame["params"],
            serde_json::json!({"tag": "c-1", "action": "reply", "text": "Approve it"})
        );

        crate::plugin::install::set_enabled("acme.desks", false).unwrap();
        assert_eq!(
            post_action(state.clone(), &choice).await,
            StatusCode::NOT_FOUND
        );
        assert!(stdin.try_recv().is_err());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn action_refuses_a_replaced_cleared_or_already_answered_notification() {
        use crate::plugin::worker_requests::WorkerInput;
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        crate::session::test_support::install_agent_plugin(
            "acme.desks",
            "id = \"acme.desks\"\nname = \"Desks\"\nversion = \"1.0.0\"\napi_version = 1\ncapabilities = [\"notifications\"]\n",
        );
        let manifest_hash = crate::plugin::registry()
            .get("acme.desks")
            .unwrap()
            .manifest_hash
            .clone();
        let state = action_state(dir.path(), |state| {
            state.plugin_host = Some(
                crate::plugin::host::PluginHost::new(
                    &crate::session::get_app_dir().unwrap(),
                    "default",
                    None,
                    state.runtime.work.clone(),
                )
                .unwrap(),
            );
        });
        let host = state.plugin_host.clone().unwrap();
        let mut stdin = host
            .register_test_inbound("acme.desks", &manifest_hash)
            .await;
        let push = state.push.clone().unwrap();
        push.store
            .upsert(subscription("https://p/a", None))
            .await
            .unwrap();
        let device = device_id("https://p/a");
        let tag = "plugin:acme.desks:c-1";
        let old = push
            .sign_action(&plugin_payload(&device, "ship", 1, false))
            .unwrap();
        let new = push
            .sign_action(&plugin_payload(&device, "ship", 2, false))
            .unwrap();

        // A newer notification of the same tag replaces the old prompt.
        push.note_plugin_prompt(tag, 1).await;
        push.note_plugin_prompt(tag, 2).await;
        assert_eq!(post_action(state.clone(), &old).await, StatusCode::CONFLICT);
        assert!(stdin.try_recv().is_err());

        // The same answer from another device gets only the first copy.
        assert_eq!(
            post_action(state.clone(), &new).await,
            StatusCode::NO_CONTENT
        );
        assert!(matches!(
            stdin.recv().await.unwrap(),
            WorkerInput::Reliable(_)
        ));
        assert_eq!(post_action(state.clone(), &new).await, StatusCode::CONFLICT);
        assert!(stdin.try_recv().is_err());

        // A clear retires the prompt; a newer notification opens a new one.
        push.note_plugin_prompt(tag, 3).await;
        assert_eq!(post_action(state.clone(), &new).await, StatusCode::CONFLICT);
        push.note_plugin_prompt(tag, 4).await;
        let fresh = push
            .sign_action(&plugin_payload(&device, "ship", 4, false))
            .unwrap();
        assert_eq!(post_action(state, &fresh).await, StatusCode::NO_CONTENT);
    }
}
