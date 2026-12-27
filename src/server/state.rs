//! `AppState`, the shared handle every request and background loop reads,
//! plus the caches hanging off it.

use crate::acp::protocol::AcpBroadcastFrame;
use crate::file_watch::{FileWatchService, SubscriptionHandle};
use crate::server::push::{PushState, StatusChange};
use crate::server::rate_limit::RateLimiter;
use crate::session::Instance;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;

use super::serve_snapshot::{
    FormFactorCounters, ReportedServeSignals, StructuredTelemetryCounters,
};
use super::token::TokenManager;
use crate::server::{login, session_service};

pub(crate) const ACP_CHANNEL_CAPACITY: usize = 256;

type ProfileRetirementLanes =
    std::collections::HashMap<super::reload::ProfileIdentity, std::sync::Weak<RwLock<()>>>;

pub(crate) struct BoundRetirementProfile {
    pub(crate) storage: crate::session::Storage,
    pub(crate) lane: Arc<RwLock<()>>,
}

pub(crate) struct WorkerProfileRetention {
    _profile: tokio::sync::OwnedRwLockReadGuard<()>,
    _aliased_store: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl BoundRetirementProfile {
    pub(crate) fn retain_for_worker(&self, state: &AppState) -> Option<WorkerProfileRetention> {
        let profile = self.lane.clone().try_read_owned().ok()?;
        let aliased_store = if self.storage.has_data_file_aliases() {
            Some(state.aliased_worker_stores.clone().try_read_owned().ok()?)
        } else {
            None
        };
        Some(WorkerProfileRetention {
            _profile: profile,
            _aliased_store: aliased_store,
        })
    }
}

/// Per-profile cleanup defaults with a refresh timestamp. Re-resolved from
/// disk after `CLEANUP_DEFAULTS_TTL`.
pub struct CleanupDefaultsCache {
    pub refreshed_at: std::time::Instant,
    pub entries: std::collections::HashMap<String, crate::daemon::CleanupDefaults>,
}

pub const CLEANUP_DEFAULTS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// One dashboard window: the hashed browser identity plus the window id the
/// page reports, so two windows of one browser keep separate presence.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WebPresenceKey {
    pub client: [u8; 32],
    pub window: String,
}

/// Last foreground heartbeat of one dashboard window.
#[derive(Clone, Debug)]
pub struct WebPresence {
    pub last_seen_ms: i64,
    /// Set when the window is in focus mode: it only shows this session, so
    /// it only stands in for notifications about this session.
    pub focus_session: Option<String>,
}

/// How long a window entry outlives its last heartbeat before a write prunes it,
/// whatever threshold readers use. Each page load reports under a new window id,
/// so this bounds the map even when nothing reads it (push disabled).
const WEB_PRESENCE_MAX_AGE_MS: i64 = 5 * 60 * 1000;

/// What foregrounded dashboard windows are currently watching.
#[derive(Debug, PartialEq, Eq)]
pub enum WebWatch {
    Nothing,
    /// At least one regular window is foregrounded.
    Everything,
    /// Only focus-mode windows are foregrounded, showing these sessions.
    Sessions(std::collections::HashSet<String>),
}

impl WebWatch {
    /// Returns true when a foregrounded window already shows `session_id`.
    pub fn covers(&self, session_id: &str) -> bool {
        match self {
            WebWatch::Nothing => false,
            WebWatch::Everything => true,
            WebWatch::Sessions(ids) => ids.contains(session_id),
        }
    }
}

/// How long attachment bytes buffered for a queued prompt live before the
/// hourly sweep reclaims them. A
/// queued prompt normally drains within seconds; this only catches bytes
/// stranded by a session that never becomes idle again.
pub(super) const PENDING_ATTACHMENT_TTL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

impl CleanupDefaultsCache {
    pub fn stale(&self) -> bool {
        self.refreshed_at.elapsed() >= CLEANUP_DEFAULTS_TTL
    }
}

/// A cached branch-diff scan (`compute_changed_files`) with its refresh
/// timestamp. The scan is the heavy part of every diff request, and both the
/// file-list endpoint and the per-file endpoint need the identical result, so
/// rapidly clicking through the sidebar would otherwise re-scan the whole tree
/// per file. The TTL is short because the working tree changes as the agent
/// edits; it only dedupes bursts of requests, and `compute_file_contents`
/// always reads the live working tree, so file contents are never served stale.
pub(super) struct ChangedFilesEntry {
    refreshed_at: std::time::Instant,
    scan: Arc<ChangedFiles>,
}

/// A branch-diff scan: the changed files and each one's base blob id. Shared by
/// `Arc` so the per-file endpoint reads it without cloning the id map.
pub struct ChangedFiles {
    pub files: Vec<crate::git::diff::DiffFile>,
    pub base_ids: std::collections::HashMap<std::path::PathBuf, String>,
    /// Working-file content tokens, filled by the first list request on this
    /// entry. They share its lifetime, so a cache hit does no per-file
    /// syscalls and a token flips at most once per TTL after an edit.
    pub content_tokens: std::sync::OnceLock<std::collections::HashMap<std::path::PathBuf, String>>,
}

/// Freshness for the per-file endpoint, which reads the cached list to decide
/// diff vs full-file fallback.
pub const CHANGED_FILES_CONTENTS_TTL: std::time::Duration = std::time::Duration::from_millis(1500);

/// Freshness for the list endpoint, just above the web client's 10 s poll
/// (`web/src/hooks/useDiffFiles.ts`) so a single viewer's polls mostly hit.
pub const CHANGED_FILES_LIST_TTL: std::time::Duration = std::time::Duration::from_secs(11);

/// Per-profile entry tracking a live `FileWatchService` subscription and the
/// `tokio::spawn`ed forwarder that drains its receiver into
/// `AppState::disk_changed`. Stored under `AppState::disk_watch_handles`.
///
/// Teardown drops `SubscriptionHandle` first so the dispatcher
/// deregisters this id and no further events are queued, then aborts
/// `forwarder`. Aborting first would race a buffered `try_send`
/// already in flight before the deregister.
pub(crate) struct DiskWatchEntry {
    /// RAII guard from `subscribe_channel`. Drop unsubscribes and unwatches
    /// the directory if its refcount drops to zero.
    pub(super) handle: SubscriptionHandle,
    /// Abort handle for the forwarder task that drains the per-profile
    /// receiver into `disk_changed`.
    pub(super) forwarder: tokio::task::AbortHandle,
}

/// Whether the caller has applied tmux scrape (and suppression) to
/// `fresh.status`. `status_poll_loop` passes `TmuxApplied`; the watcher
/// consumer passes `DiskOnly`.
#[derive(Copy, Clone, Debug)]
pub(crate) enum StatusSource {
    /// Caller already scraped tmux into `fresh.status` and applied
    /// `recently_restarted` suppression. The helper trusts `fresh.status`
    /// for existing ids.
    TmuxApplied,
    /// `fresh` was loaded from disk only. Prior in-memory `status` and
    /// `idle_entered_at` win for existing ids; new ids surface with disk
    /// values.
    DiskOnly,
}

/// Shared application state accessible by all request handlers.
pub struct AppState {
    /// Selected at launch, follows its rename, and does not follow default changes.
    pub(crate) profile: std::sync::RwLock<String>,
    pub core_only: bool,
    pub read_only: bool,
    /// CityHall client mode, resolved once at launch from `AOE_CITYHALL_MODE`.
    /// When set, the web dashboard is locked down to an end-user client
    /// (composer + structured view only) and the server rejects terminal,
    /// diff, project-management, and advanced-settings endpoints. Enforced
    /// server-side, not only in the UI, mirroring `read_only`. See #7.
    pub cityhall_mode: bool,
    pub instances: Arc<RwLock<Vec<Instance>>>,
    pub(crate) profile_namespace: Arc<RwLock<()>>,
    /// One small lock per profile name a kept write or a rename or delete has named in this
    /// daemon's life; never pruned, so a stale writer and a later same-name profile share one.
    pub(crate) profile_write_fences:
        std::sync::Mutex<std::collections::HashMap<String, Arc<RwLock<()>>>>,
    pub(crate) profile_retirements: std::sync::Mutex<ProfileRetirementLanes>,
    pub(crate) aliased_worker_stores: Arc<RwLock<()>>,
    pub(crate) publication: Arc<RwLock<()>>,
    pub(crate) reload_lane: tokio::sync::Mutex<()>,
    /// Orders sidebar view commits without holding `publication` across the storage write.
    pub(crate) sidebar_view_lane: Arc<tokio::sync::Mutex<()>>,
    /// The web plugin sort marker, kept out of `state.toml` so a Daemon restart drops it.
    pub(crate) web_plugin_sort: std::sync::Mutex<Option<String>>,
    pub(crate) replaced_binary: std::sync::Mutex<super::api::replaced_binary::ReplacedBinary>,
    pub(crate) canonical_metadata: RwLock<super::reload::CanonicalMetadata>,
    pub(crate) canonical_health: RwLock<crate::daemon::RuntimeHealth>,
    pub(crate) canonical_diagnostics: std::sync::RwLock<Vec<crate::daemon::OwnerLoadDiagnostic>>,
    pub(crate) runtime: super::runtime::NativeRuntime,
    // Lock instances before the cache for coherent reads and reload commits.
    pub(crate) runtime_read_cache: std::sync::RwLock<super::reload::RuntimeReadCache>,
    /// Shared session-domain service for HTTP and plugin entry points.
    pub session_service: Arc<session_service::SessionService>,
    pub token_manager: Arc<TokenManager>,
    pub login_manager: Arc<login::LoginManager>,
    /// Signs session-scoped `/mcp` and plugin endpoint credentials (`X-AoE-Session` + HMAC
    /// bearer). `None` when neither `mcp.enabled` nor an installed `mcp.serve` plugin needs it,
    /// or the secret failed to load. Present does not mean `/mcp` is mounted.
    pub mcp_session_secret: Option<Arc<super::session_credential::McpSessionSecret>>,
    /// Always loaded, unlike `mcp_session_secret`; `None` only when loading failed.
    pub mcp_oauth_proxy_secret: Option<Arc<super::session_credential::McpSessionSecret>>,
    pub passkey_manager: Arc<super::passkeys::PasskeyManager>,
    pub rate_limiter: Arc<RateLimiter>,
    pub behind_tunnel: bool,
    /// The `--remote` tunnel is a Cloudflare one, the only provider that sets `cf-connecting-ip`.
    pub trust_cf_header: bool,
    /// Per-bind opt-out of the 426 plaintext-remote gate (`--dangerously-allow-plaintext-remote`).
    pub allow_plaintext_remote: bool,
    /// Coarse auth mode resolved once at launch (`"token"` / `"passphrase"` /
    /// `"none"`). `/api/about` and the opt-in telemetry snapshot both read this
    /// single value rather than re-deriving it; immutable for the daemon's
    /// lifetime. Never the token or passphrase itself, only the mode.
    pub auth_mode: &'static str,
    /// Coarse exposure mode resolved once at launch from the active transport
    /// (`"tunnel"` / `"tailscale"` / `"tailnet"` / `"local"`), fed to the telemetry snapshot.
    /// Never a tunnel name, hostname, or `.ts.net` URL, only the mode.
    pub serve_mode: &'static str,
    /// DNS-rebinding gate: accepted `Host` values, port-stripped,
    /// ASCII-lowercased, IPv6 unbracketed. Resolved once at launch by
    /// `resolve_access_policy` from the bind host, `--allowed-host`, and any
    /// auto-injected tunnel host. `access_policy` rejects an unlisted `Host`
    /// with 403, before auth. See #2735.
    pub allowed_hosts: Vec<String>,
    /// DNS-rebinding gate: accepted `Origin` values (scheme + host [+ port],
    /// ASCII-lowercased). A request whose `Origin` is unlisted is rejected
    /// with 403; a request with no `Origin` (curl, native TUI, non-browser
    /// WS) is exempt. Resolved alongside `allowed_hosts`. See #2735.
    pub allowed_origins: Vec<String>,
    /// Per-instance mutex guarding mutations that must not interleave
    /// (e.g. `ensure_session` decide-and-restart). Entries are created on
    /// first use and live for the lifetime of the process; there are only
    /// as many as the user has sessions.
    pub instance_locks: Arc<RwLock<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Per-`idempotency_key` mutex serializing `POST /api/sessions` create
    /// requests that share a key, so two concurrent retries with the same
    /// key can't both scan-miss the existing-instance check and both create
    /// a session. Unlike `instance_locks` above, entries here are NOT bounded
    /// by the number of sessions: keys are caller-supplied, one per request.
    /// `idempotency_lock` therefore prunes unreferenced entries on its miss
    /// path, so the map tracks in-flight keyed creates rather than every key
    /// the daemon has ever seen. See #3156.
    pub idempotency_locks:
        Arc<RwLock<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// What sessions asked their user to raise or link, one pending request each.
    pub(crate) access_requests: super::access_requests::AccessRequests,
    /// What plugin MCP tools asked sessions' users from inside a tool call.
    pub(crate) plugin_prompts: super::plugin_prompts::PluginPrompts,
    /// Keyed hook progress with immutable creation-origin visibility.
    pub create_progress: super::create_progress::CreateProgressRegistry,
    /// The decision each pane Session's published approval has taken, so a second
    /// answer under the same nonce is refused instead of replacing the reply the
    /// provider is about to read. It persists to `pane_approvals.json` so an accepted
    /// decision survives a restart; the reply file is the primary record.
    pub(crate) pane_approvals: super::api::PaneApprovals,
    /// Disk config resolutions performed by `list_sessions`, one per unique
    /// `(profile, project_path)` per request, accumulated monotonically.
    /// Every cache a request opens reports here, so the shared-cache
    /// invariant (#2603) still fails loudly if an overlay is given its own
    /// cache. Scoped to one `AppState` rather than the process so a
    /// concurrent test cannot leak counts into an assertion.
    pub list_sessions_resolver_misses: std::sync::atomic::AtomicUsize,
    /// Session config `list_sessions` keeps between publishes.
    pub(crate) session_cfg_store: tokio::sync::Mutex<crate::server::api::sessions::SessionCfgStore>,
    /// Session ids with an in-flight smart-rename one-shot, so a burst of rapid
    /// first prompts cannot spawn concurrent title generators for the same
    /// session. Synchronous mutex: critical sections are tiny and never span an
    /// `await`. See `session::smart_rename`.
    pub smart_rename_inflight: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Session ids that have already had a smart-rename one-shot attempt this
    /// process lifetime (success or failure). A failed or unusable first try
    /// leaves the name default, so without this every later prompt would
    /// respawn a one-shot agent; one attempt per session bounds that cost and
    /// clears the `pending` sidebar chip once an attempt has run.
    pub smart_rename_attempted: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Global cap on concurrent smart-rename one-shots so a burst of new
    /// sessions cannot fan out into N host processes each holding a slot for
    /// up to `ONESHOT_TIMEOUT`. Held only across the child spawn + wait. See
    /// `session::smart_rename` and #2348.
    pub smart_rename_semaphore: tokio::sync::Semaphore,
    /// Session ids with an in-flight conversation-summary one-shot, so the
    /// automatic trigger and the on-demand endpoint cannot spawn concurrent
    /// summaries for the same session (which would also race on the
    /// last-summary seq). Synchronous mutex; tiny critical sections. See
    /// `session::conversation_summary` and #2808.
    pub summary_inflight: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Structured sessions a Retry holds at `Starting`, each with the attempt that owns it.
    pub(crate) retry_starting: super::acp_events::RetryStarting,
    /// Identity changes a refused write left off disk, retried each reconciler tick.
    pub(crate) unstored_session_changes: super::acp_events::UnstoredSessionChanges,
    /// Structured sessions whose boot status seed is still deferred.
    pub(crate) boot_seeds: super::acp_events::BootSeeds,
    /// Global cap on concurrent conversation-summary one-shots. Separate from
    /// `smart_rename_semaphore` (permits=2) and sized to 1: a summary runs the
    /// agent over the whole transcript, so it is slower and costlier than a
    /// title call; a dedicated single slot keeps heavy background summaries
    /// from starving the snappy first-prompt rename. See #2808.
    pub summary_semaphore: tokio::sync::Semaphore,
    /// Global cap on concurrent runtime-read connections, so a burst of clients
    /// cannot each hold a connection slot and a cloned row set while they wait
    /// for the one sample in flight. Shared rather than owned because the permit
    /// is handed to the blocking sample itself, which outlives the connection
    /// that was admitted against it.
    pub runtime_read_semaphore: Arc<tokio::sync::Semaphore>,
    /// Suppression set for the startup-recovery cascade.
    pub recently_restarted: crate::session::recovery::RecentlyRestarted,
    /// Invalidates earlier disk snapshots at memory mutation and deferred persistence completion.
    pub mutation_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Ids whose startup-recovery cascade is scheduled but not yet complete.
    /// Phase A seeds it; each Phase B worker drains its id on completion. The
    /// background refresher walks it to keep queued candidates' marks in
    /// `recently_restarted` fresh past `RECENTLY_RESTARTED_TTL`, closing the
    /// race where a candidate waiting on a `STARTUP_RECOVERY_CONCURRENCY`
    /// permit ages out of suppression and trips a phantom `Status::Error`.
    pub recovery_pending: crate::session::recovery::RecoveryPending,
    /// Host and per-agent resource sampler behind the system-health endpoint.
    /// Held across requests because CPU is a delta against the previous
    /// sample: a fresh sampler reports CPU as unknown until its second tick.
    pub(crate) metrics_sampler: tokio::sync::Mutex<crate::process::metrics::MetricsSampler>,
    /// Cached per-profile cleanup defaults for the delete dialog, with a
    /// timestamp so we re-resolve after config changes (see
    /// `CLEANUP_DEFAULTS_TTL`).
    pub cleanup_defaults_cache: RwLock<CleanupDefaultsCache>,
    /// Cached (owner, host-scoped key) per repo path. Remote owners don't
    /// change, so entries live for the lifetime of the process. The key
    /// ("owner@host") keeps same-named owners on different hosts apart;
    /// `remote_owner` stays the plain owner for display.
    pub remote_owner_cache: RwLock<std::collections::HashMap<String, Option<(String, String)>>>,
    /// Short-TTL cache of `compute_changed_files` keyed by `(repo_path,
    /// diff base)`, shared by the file-list and per-file diff endpoints so a
    /// burst of file switches reuses one branch scan. See `ChangedFilesEntry`.
    pub(super) changed_files_cache:
        std::sync::RwLock<std::collections::HashMap<(String, String), ChangedFilesEntry>>,
    /// Broadcasts session status transitions to consumers (currently the
    /// push-notification module). Emitted from `status_poll_loop` after
    /// each tmux scrape when `old != new`. Keep the Sender around even
    /// when no receivers exist so callers can emit without checking.
    pub status_tx: broadcast::Sender<StatusChange>,
    /// Publishes committed and disk-observed session lifecycle changes.
    pub lifecycle: Arc<super::lifecycle_feed::LifecycleFeed>,
    /// Web Push state; absent when web notifications are disabled.
    pub push: Option<Arc<PushState>>,
    /// Orders login sign-out against subscription registration, so a refresh authenticated
    /// before logout cannot store a row after logout removes that login's subscriptions.
    pub(crate) push_login_gate: tokio::sync::Mutex<()>,
    /// Cached value of `web.notifications_enabled` at startup. Changes
    /// to the config flag require a server restart to take effect; this
    /// is a documented limitation of the toggle for v1.
    pub push_enabled: bool,
    /// Snapshot of the resolved WebConfig at startup. Consumed by the
    /// push consumer task to evaluate per-event-type defaults.
    pub web_config: crate::session::config::WebConfig,
    /// Snapshot of the resolved McpConfig at startup.
    pub mcp_config: crate::session::config::McpConfig,
    /// Broadcasts acp events to subscribed WebSocket clients. The
    /// channel carries `(session_id, serialized event JSON)` frames so
    /// clients can filter by session. Empty when no clients are
    /// connected; senders never need to check before emitting.
    pub acp_events_tx: broadcast::Sender<AcpBroadcastFrame>,
    /// How many frames `acp_events_tx` holds for a receiver that is behind.
    pub(crate) acp_events_capacity: usize,
    /// Disk-backed acp event log. The single source of truth for
    /// replay: `ChannelSink::publish` writes here on every event, the
    /// WS-on-connect drain reads from here, the `/acp/replay` REST
    /// endpoint reads from here, and `Supervisor::next_seqs` is seeded
    /// from here at startup so a fresh publish gets `max_seq + 1`
    /// rather than 1.
    pub acp_event_store: Arc<crate::acp::event_store::EventStore>,
    /// Live control-state projection per session, folded at the publish choke
    /// point and shared with `ChannelSink`. Prompt dispatch reads it instead
    /// of replaying the log on every POST; see `crate::acp::control_cache`.
    pub acp_control_cache: Arc<crate::acp::control_cache::ControlStateCache>,
    /// Excludes an exact stop and the orphan sweep for the same runner incarnation.
    pub(crate) acp_worker_retirements: std::sync::Mutex<
        std::collections::HashSet<(String, crate::acp::runner_lifecycle::RunnerIdentity)>,
    >,
    /// Owns the per-session ACP agent subprocesses.
    pub acp_supervisor:
        Arc<crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>>,
    /// The Tier 1 plugin worker host. `None` in test harnesses that do not
    /// stand up a host; `Some` in a live daemon.
    pub plugin_host: Option<Arc<crate::plugin::host::PluginHost>>,
    pub mcp_auth: Arc<crate::server::mcp_auth::LoginManager>,
    pub mcp_callback_base: Option<String>,
    /// The Tunnel's address, while it answers.
    pub(super) remote_serve_url: Option<Arc<super::startup::RemoteServeUrl>>,
    /// Tracks in-flight web plugin install / update / uninstall jobs so the
    /// dashboard can tail their host-side log. In-memory; see
    /// `api::plugins::PluginJobRegistry`.
    pub plugin_jobs: Arc<crate::server::api::plugins::PluginJobRegistry>,
    /// Per-window foreground dashboard presence. Entries are keyed by a hash
    /// of the device-binding secret plus the window's id and expire when the
    /// window stops sending its visibility heartbeat. Push suppression must
    /// not treat ordinary polling or a backgrounded PWA as evidence that
    /// somebody is looking at the dashboard.
    pub web_presence: std::sync::Mutex<std::collections::HashMap<WebPresenceKey, WebPresence>>,
    /// Packed sleep-inhibit reconciler snapshot for read-only status reporting:
    /// bit `SLEEP_INHIBIT_SNAPSHOT_ENABLED` is the
    /// `prevent_sleep_when_active` toggle as the reconciler last read it, bit
    /// `SLEEP_INHIBIT_SNAPSHOT_SLOT_PRESENT` is whether an inhibitor slot is
    /// retained (slot presence, not the gated held state the endpoint reports).
    /// Sole writer is `update_sleep_inhibit`; `/api/about` reads it. Packed into
    /// one byte so the two correlated bits are read torn-free. The slot itself
    /// stays loop-local; only this derived scalar reaches `AppState`.
    /// `backend_available` is read live from the latch, not stored here.
    pub sleep_inhibit_snapshot: std::sync::atomic::AtomicU8,
    /// Allowlisted usage-signal counters: per-signal counts of browser reports
    /// that a surface (web dashboard / acp web UI) was opened, so the next
    /// opt-in telemetry snapshot can carry the `usage_seen` map. Monotonic
    /// counters rather than flags so the snapshot loop can decrement by exactly
    /// what it reported (like the create counter): an open that lands during an
    /// in-flight send is preserved for the next snapshot instead of being cleared
    /// away. The browser never posts to the telemetry backend; it pings the local
    /// daemon (`POST /api/telemetry/seen`), which folds the count in here.
    /// Instrumenting a new surface is one entry in `telemetry::usage_signals`.
    pub telemetry_usage_seen: crate::telemetry::usage_signals::UsageSeenCounters,
    /// Per-form-factor open counts for the web dashboard / acp, layered on
    /// the `usage_seen` registry counts above so the snapshot can report which
    /// client classes (desktop / mobile / PWA) used each surface. The registry
    /// counts the open; a classified open additionally bumps the matching class
    /// here. An unclassified open (older frontend, no `form_factor`) is counted
    /// only by the registry. See `telemetry::form_factor` and #1883.
    pub telemetry_web_clients: FormFactorCounters,
    pub telemetry_structured_clients: FormFactorCounters,
    /// Sessions created since the last opt-in telemetry snapshot. Feeds the
    /// `session_creates_since_last_snapshot` trend counter so short-lived sessions
    /// that start and end between two snapshots are still counted. Decremented (by
    /// the value reported) only after a confirmed send, so a failed send retains
    /// the count for the next snapshot instead of silently dropping it.
    pub telemetry_session_creates: Arc<std::sync::atomic::AtomicU32>,
    /// Aggregate structured-interaction tallies for the next opt-in snapshot
    /// (approvals decision mix, agent/substrate switches, plan-mode, queued
    /// prompts). Same monotonic-counter, decrement-by-reported discipline as
    /// the `telemetry_*_seen` counters, so an interaction that lands during an
    /// in-flight send survives to the next snapshot. In-memory on purpose, like
    /// the `seen` counters: these are coarse opt-in adoption signals, so losing
    /// a partial window on a rare daemon crash is acceptable, and durability
    /// would be a deliberate cross-cutting change for all telemetry counters,
    /// not a per-feature one.
    pub telemetry_structured: StructuredTelemetryCounters,
    /// What the most recent serve snapshot reported, held until its send is
    /// confirmed so the originating signals (the `usage_seen` counts and the
    /// create counter) are cleared only on success. The telemetry loop is the
    /// sole reader/writer, so it never overlaps an in-flight build.
    pub(super) telemetry_last_reported: std::sync::Mutex<Option<ReportedServeSignals>>,
    /// Resolved when the daemon receives SIGINT/SIGTERM/SIGHUP. Long-lived
    /// handlers (acp WS, terminal WS) clone this and `select!` on
    /// `cancelled()` so they exit promptly instead of holding axum's
    /// graceful drain open until the browser tab decides to disconnect.
    /// See #1198.
    pub shutdown: CancellationToken,
    /// Process-wide file-watch primitive. Threaded into `Storage::new` so
    /// in-process writes surface immediately via `notify_local_change`,
    /// and used to register per-profile `subscribe_channel` watches that
    /// fan into `disk_changed`.
    pub(crate) file_watch: Arc<FileWatchService>,
    /// Wakeup signal for `disk_watcher_consumer`. Per-profile forwarder
    /// tasks call `notify_one()` on every received `FileEvent`; the
    /// consumer task awaits `notified()` and reloads `state.instances`.
    /// `notify_waiters` is intentionally NOT used: the consumer does a
    /// single-receiver wait and we want at-least-once wake semantics.
    pub(crate) disk_changed: Arc<tokio::sync::Notify>,
    /// Per-profile disk-watch subscriptions plus their forwarder tasks.
    /// Keyed by profile name. Mutated by `init_disk_watch_subscriptions`
    /// at startup and by the profile create / delete REST handlers.
    pub(crate) disk_watch_handles:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, DiskWatchEntry>>>,
}

/// Whether a hide covers `inst`, its own or a hidden Group's above it, also while archived. A
/// hidden Session plays no sound and sends no push.
pub(crate) fn hidden_in(inst: &Instance, profiles: &[crate::daemon::ProfileSnapshot]) -> bool {
    inst.is_hidden()
        || profiles
            .iter()
            .find(|profile| profile.name == inst.source_profile)
            .is_some_and(|profile| {
                crate::session::hiding_group(&inst.group_path, &profile.groups).is_some()
            })
}

impl AppState {
    pub(crate) async fn bind_profile_for_retirement(
        self: &Arc<Self>,
        profile: String,
    ) -> anyhow::Result<BoundRetirementProfile> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let storage = crate::session::Storage::open(&profile, state.file_watch.clone())?;
            let identity = super::reload::ProfileIdentity::from_storage(&storage)?;
            let mut lanes = state.profile_retirements.lock().unwrap();
            lanes.retain(|_, lane| lane.strong_count() != 0);
            let slot = lanes.entry(identity).or_default();
            let lane = slot.upgrade().unwrap_or_else(|| {
                let lane = Arc::new(RwLock::new(()));
                *slot = Arc::downgrade(&lane);
                lane
            });
            Ok(BoundRetirementProfile { storage, lane })
        })
        .await?
    }

    /// Namespace exclusion must cover profile selection and configuration resolution.
    pub fn served_profile(&self) -> std::sync::RwLockReadGuard<'_, String> {
        self.profile
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `work` on a blocking thread with the served profile, holding the profile namespace
    /// until `work` returns.
    pub(crate) async fn blocking_on_served_profile<R: Send + 'static>(
        &self,
        work: impl FnOnce(&str) -> R + Send + 'static,
    ) -> Result<R, tokio::task::JoinError> {
        let namespace = self.profile_namespace.clone().read_owned().await;
        let profile = self.served_profile().to_string();
        tokio::task::spawn_blocking(move || {
            let _namespace = namespace;
            #[cfg(test)]
            let _pause = served_profile_pause(&profile);
            work(&profile)
        })
        .await
    }

    /// Held shared by a kept-change write that can outlive its caller's guards, and exclusively
    /// by a rename or delete of `profile` once it holds the namespace, so the profile never moves
    /// under such a write. Take the shared side with `try_read` only.
    pub(crate) fn profile_write_fence(&self, profile: &str) -> Arc<RwLock<()>> {
        self.profile_write_fences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(profile.to_owned())
            .or_default()
            .clone()
    }

    pub(crate) fn rename_served_profile(&self, old_name: &str, new_name: &str) {
        let mut profile = self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *profile == old_name {
            new_name.clone_into(&mut *profile);
        }
    }

    /// Invalidates disk reads taken before an in-memory row change, so a reload can't
    /// apply one over it. Bump before releasing `instances.write()` to leave no gap.
    pub(crate) fn note_row_mutation(&self) {
        self.mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) async fn mark_reload_failure(&self, health: crate::daemon::RuntimeHealth) {
        let _publication = self.publication.write().await;
        *self.canonical_health.write().await = health;
        self.canonical_diagnostics
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.runtime.request_publish();
    }

    /// Read-through cache over `compute_changed_files`. Returns a fresh scan
    /// when the cached entry is missing or older than `ttl`;
    /// errors are never cached. Safe to call from `spawn_blocking` (the lock is
    /// a `std::sync::RwLock`, held only across the map lookup/insert).
    pub fn changed_files_cached(
        &self,
        repo_path: &std::path::Path,
        base: crate::git::diff::DiffBase<'_>,
        ttl: std::time::Duration,
    ) -> crate::git::error::Result<Arc<ChangedFiles>> {
        use crate::git::diff::DiffBase;
        let key = (
            repo_path.to_string_lossy().into_owned(),
            match base {
                DiffBase::Branch(branch) => format!("branch:{branch}"),
                DiffBase::Head => "head".to_string(),
            },
        );
        if let Ok(cache) = self.changed_files_cache.read() {
            if let Some(entry) = cache.get(&key) {
                if entry.refreshed_at.elapsed() < ttl {
                    return Ok(Arc::clone(&entry.scan));
                }
            }
        }
        tracing::debug!(target: "server.diff", repo = %key.0, base = %key.1, "changed files scan");
        let (files, base_ids) =
            crate::git::diff::compute_changed_files_with_base_ids(repo_path, base)?;
        let scan = Arc::new(ChangedFiles {
            files,
            base_ids,
            content_tokens: Default::default(),
        });
        if let Ok(mut cache) = self.changed_files_cache.write() {
            // Drop expired entries while we hold the write lock so the map can't
            // grow without bound across stale (repo, base) combinations.
            cache.retain(|_, e| e.refreshed_at.elapsed() < CHANGED_FILES_LIST_TTL);
            cache.insert(
                key,
                ChangedFilesEntry {
                    refreshed_at: std::time::Instant::now(),
                    scan: Arc::clone(&scan),
                },
            );
        }
        Ok(scan)
    }

    /// Get or create the per-instance serialization mutex. The outer
    /// `RwLock` is only held long enough to insert/lookup the `Arc<Mutex>`;
    /// the caller awaits the inner mutex without holding the map lock.
    pub async fn instance_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        instance_lock_in(&self.instance_locks, id).await
    }

    /// Get or create the per-idempotency-key serialization mutex. Same
    /// get-or-create shape as `instance_lock`, but prunes on the miss path:
    /// unlike session ids, idempotency keys are per-request and unbounded, so
    /// without eviction the map would grow for the daemon's lifetime.
    pub async fn idempotency_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        {
            let guard = self.idempotency_locks.read().await;
            if let Some(lock) = guard.get(key) {
                return lock.clone();
            }
        }
        let mut guard = self.idempotency_locks.write().await;
        // Drop keys nobody is using.
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Record whether one dashboard window is currently foregrounded, and the
    /// session it is focused on, if any. Browser identity is derived from its
    /// device-binding secret, never retained in plaintext. Entries silent for
    /// `WEB_PRESENCE_MAX_AGE_MS` are pruned on every write.
    pub fn set_web_presence(
        &self,
        key: WebPresenceKey,
        active: bool,
        focus_session: Option<String>,
    ) {
        let now = crate::util::now_ms() as i64;
        let mut presence = self.web_presence.lock().expect("web_presence poisoned");
        presence.retain(|_, p| now.saturating_sub(p.last_seen_ms) < WEB_PRESENCE_MAX_AGE_MS);
        if active {
            presence.insert(
                key,
                WebPresence {
                    last_seen_ms: now,
                    focus_session,
                },
            );
        } else {
            presence.remove(&key);
        }
    }

    /// The device behind the most recently seen foreground dashboard window within
    /// `threshold`, if any. Background tabs stop reporting and sleeping devices age out.
    pub fn active_web_client_within(&self, threshold: std::time::Duration) -> Option<[u8; 32]> {
        let now = crate::util::now_ms() as i64;
        let max_age = threshold.as_millis() as i64;
        let mut presence = self.web_presence.lock().expect("web_presence poisoned");
        presence.retain(|_, p| now.saturating_sub(p.last_seen_ms) < max_age);
        presence
            .iter()
            .max_by_key(|(key, p)| (p.last_seen_ms, key.client))
            .map(|(key, _)| key.client)
    }

    /// Whether a hide covers the Session `id`, so it stays quiet; false once it is gone.
    pub(crate) async fn session_hidden(&self, id: &str) -> bool {
        // One lock at a time: the instances are read apart from the metadata.
        let found = self
            .instances
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .cloned();
        match found {
            Some(inst) => hidden_in(&inst, &self.canonical_metadata.read().await.profiles),
            None => false,
        }
    }

    /// Returns what dashboard windows that recently reported themselves visible
    /// and focused are watching. Stale entries are swept here, on the only read
    /// path.
    pub fn web_watch_within(&self, threshold: std::time::Duration) -> WebWatch {
        let now = crate::util::now_ms() as i64;
        let max_age = threshold.as_millis() as i64;
        let mut presence = self.web_presence.lock().expect("web_presence poisoned");
        presence.retain(|_, p| now.saturating_sub(p.last_seen_ms) < max_age);
        let mut sessions = std::collections::HashSet::new();
        for p in presence.values() {
            match &p.focus_session {
                Some(id) => {
                    sessions.insert(id.clone());
                }
                None => return WebWatch::Everything,
            }
        }
        if sessions.is_empty() {
            WebWatch::Nothing
        } else {
            WebWatch::Sessions(sessions)
        }
    }
}

/// Get or create the per-instance serialization mutex in `locks`. Free function
/// rather than only an [`AppState`] method so the ACP turn-end unread writers
/// can take the *same* lock a REST handler takes without needing an `AppState`
/// (which has no test constructor). See [`AppState::instance_lock`].
pub(super) async fn instance_lock_in(
    locks: &RwLock<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    id: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    {
        let guard = locks.read().await;
        if let Some(lock) = guard.get(id) {
            return lock.clone();
        }
    }
    let mut guard = locks.write().await;
    guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    guard
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[cfg(test)]
pub(crate) struct ServedProfilePause {
    pub(crate) profile: String,
    pub(crate) stops: tokio::sync::mpsc::UnboundedSender<PauseStop>,
    pub(crate) resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) enum PauseStop {
    Start,
    End,
}

#[cfg(test)]
impl ServedProfilePause {
    fn stop(&self, at: PauseStop) {
        let _ = self.stops.send(at);
        // A disconnected resume is a failing test's cleanup releasing the work.
        let _ = self.resume.recv_timeout(std::time::Duration::from_secs(10));
    }
}

/// Stops blocking work on the named served profile before it runs and again after it returns,
/// both while it holds the namespace.
#[cfg(test)]
pub(crate) static SERVED_PROFILE_PAUSE: std::sync::Mutex<Option<ServedProfilePause>> =
    std::sync::Mutex::new(None);

/// Makes the `End` stop when dropped, after the work.
#[cfg(test)]
pub(crate) struct ServedProfileEnd(ServedProfilePause);

#[cfg(test)]
impl Drop for ServedProfileEnd {
    fn drop(&mut self) {
        self.0.stop(PauseStop::End);
    }
}

#[cfg(test)]
pub(crate) fn served_profile_pause(profile: &str) -> Option<ServedProfileEnd> {
    let pause = SERVED_PROFILE_PAUSE
        .lock()
        .unwrap()
        .take_if(|pause| pause.profile == profile)?;
    pause.stop(PauseStop::Start);
    Some(ServedProfileEnd(pause))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support;

    #[test]
    fn a_session_is_hidden_by_its_own_mark_or_a_hidden_group_of_its_profile() {
        let mut old = crate::session::Group::new("old", "work/old");
        old.hidden_at = Some(crate::time::Timestamp::now());
        let profile = |name: &str| crate::daemon::ProfileSnapshot {
            name: name.into(),
            description: None,
            groups: vec![old.clone()],
            projects: Vec::new(),
        };
        let profiles = [profile("main")];
        for (group, own, source, hidden) in [
            ("work", false, "main", false),
            ("work", true, "main", true),
            ("work/old", false, "main", true),
            ("work/old/deep", false, "main", true),
            ("work/older", false, "main", false),
            ("work/old", false, "other", false),
        ] {
            let mut inst = Instance::new("s", "/tmp/p");
            inst.group_path = group.into();
            inst.source_profile = source.into();
            if own {
                inst.hide();
            }
            assert_eq!(
                hidden_in(&inst, &profiles),
                hidden,
                "{group} own={own} {source}"
            );
        }
    }

    /// `idempotency_locks` must not grow for the daemon's lifetime: keys are
    /// caller-supplied and unbounded, so an entry nobody holds is pruned on
    /// the next miss. A key whose lock is still held must survive. See #3156.
    #[tokio::test]
    async fn idempotency_lock_prunes_unreferenced_keys() {
        let state = test_support::build_test_app_state(vec![]);

        // A key acquired and released leaves nothing behind.
        drop(state.idempotency_lock("released-key").await);
        let _other = state.idempotency_lock("other-key").await;
        assert!(
            !state
                .idempotency_locks
                .read()
                .await
                .contains_key("released-key"),
            "an unreferenced key must be pruned rather than retained forever"
        );

        // A key still held by a live caller must NOT be pruned, or two
        // concurrent same-key creates would stop serializing.
        let held = state.idempotency_lock("held-key").await;
        let _guard = held.lock_owned().await;
        let _third = state.idempotency_lock("third-key").await;
        assert!(
            state
                .idempotency_locks
                .read()
                .await
                .contains_key("held-key"),
            "a key with a live holder must survive pruning"
        );
    }

    #[test]
    fn web_watch_follows_foreground_windows_and_their_focus() {
        let state = test_support::build_test_app_state(vec![]);
        let key = |client: u8, window: &str| WebPresenceKey {
            client: [client; 32],
            window: window.to_string(),
        };
        let watch = || state.web_watch_within(std::time::Duration::from_secs(30));
        assert_eq!(watch(), WebWatch::Nothing);

        state.set_web_presence(key(1, "a"), true, Some("s1".into()));
        state.set_web_presence(key(1, "b"), true, Some("s2".into()));
        let focused = watch();
        assert!(focused.covers("s1") && focused.covers("s2"));
        assert!(
            !focused.covers("s3"),
            "focus windows must not cover other sessions"
        );

        state.set_web_presence(key(2, "a"), true, None);
        assert_eq!(watch(), WebWatch::Everything);

        state.set_web_presence(key(2, "a"), false, None);
        state.set_web_presence(key(1, "a"), false, None);
        assert_eq!(
            watch(),
            WebWatch::Sessions(std::collections::HashSet::from(["s2".to_string()]))
        );

        state
            .web_presence
            .lock()
            .unwrap()
            .get_mut(&key(1, "b"))
            .unwrap()
            .last_seen_ms -= 30_000;
        assert_eq!(watch(), WebWatch::Nothing, "stale windows must expire");
    }

    #[test]
    fn active_web_device_prefers_the_most_recent_foreground_window() {
        let state = test_support::build_test_app_state(vec![]);
        let key = |client: u8, window: &str| WebPresenceKey {
            client: [client; 32],
            window: window.to_string(),
        };
        let threshold = std::time::Duration::from_secs(30);
        assert_eq!(state.active_web_client_within(threshold), None);

        state.set_web_presence(key(1, "a"), true, Some("s1".into()));
        state.set_web_presence(key(2, "a"), true, Some("s2".into()));
        state
            .web_presence
            .lock()
            .unwrap()
            .get_mut(&key(2, "a"))
            .unwrap()
            .last_seen_ms -= 40_000;
        assert_eq!(
            state.active_web_client_within(threshold),
            Some([1; 32]),
            "a stale window must not select a device"
        );
        state.set_web_presence(key(1, "a"), false, None);
        assert_eq!(state.active_web_client_within(threshold), None);
    }
}
