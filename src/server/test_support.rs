//! Test-only constructors that integration tests in `tests/` need to drive
//! `reload_state_instances_from_disk` and the dynamic-profile-rewire helpers
//! without going through the full daemon.

use super::*;
use crate::file_watch::FileWatchService;
use crate::server::push::STATUS_CHANNEL_CAPACITY;
use crate::server::rate_limit::RateLimiter;
use crate::session::Instance;
use crate::session::Storage;
use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(test)]
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, MutexGuard};
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};

#[cfg(test)]
pub(crate) fn run_with_large_stack<F>(test: impl FnOnce() -> F + Send + 'static) -> F::Output
where
    F: Future,
    F::Output: Send + 'static,
{
    // Direct calls to debug-mode daemon handlers share the test runtime's stack.
    std::thread::Builder::new()
        .name(std::thread::current().name().unwrap().to_owned())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test())
        })
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
pub(crate) fn install_blocked_marker_plugin() -> crate::plugin::TestRegistryGuard {
    let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
        r#"
id = "acme.blocked"
name = "Blocked"
version = "1.0.0"
api_version = 36
[[agent_integrations]]
tool = "blocked-helper"
command = "blocked-helper"

[agent_integrations.launch]
ready_markers = ["ask anything"]
blocked_markers = ["reached the concurrent session limit"]
"#,
    )
    .unwrap();
    crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
        manifest,
        enabled: true,
        trust: aoe_plugin_api::TrustLevel::Community,
        validation: crate::plugin::registry::ValidationState::Local,
        source: None,
        dir: None,
        manifest_hash: String::new(),
        granted: true,
    }])
}

/// Excludes environment changes; drop owned roots before this guard.
pub struct RuntimeEnvGuard {
    previous: Option<OsString>,
    previous_home: Option<OsString>,
    _lock: Option<MutexGuard<'static, ()>>,
}

impl RuntimeEnvGuard {
    /// Keep macOS legacy discovery inside the owned fixture too.
    pub fn set(value: &Path) -> Self {
        let mut guard = Self::read_lock();
        guard.bind(value);
        guard
    }

    /// Acquire before selecting an environment-derived temporary parent.
    pub fn read_lock() -> Self {
        let lock = crate::test_env_lock::acquire_env_lock(|| {});
        Self {
            previous: std::env::var_os("XDG_CONFIG_HOME"),
            previous_home: std::env::var_os("HOME"),
            _lock: lock,
        }
    }

    /// Change the fixture root without releasing exclusion or its original restore state.
    pub fn bind(&mut self, value: &Path) {
        std::env::set_var("HOME", value);
        std::env::set_var("XDG_CONFIG_HOME", value);
    }
}

impl Drop for RuntimeEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match &self.previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        crate::test_env_lock::release_env_lock(self._lock.is_some());
    }
}

/// Build a minimal `Arc<AppState>` for helper-equivalence tests. Most
/// fields are seeded with empty / default values; only `instances`,
/// `recently_restarted`, and the file-watch trio are real. Acp
/// fields are stubbed because the helper's acp overlay reads them.
pub fn build_test_app_state(prior: Vec<Instance>) -> Arc<AppState> {
    build_test_app_state_with_policy(prior, Vec::new(), Vec::new(), None)
}

/// Sandboxes the session, in memory and on disk, with a runtime that says its container is gone.
#[cfg(all(test, unix))]
pub(crate) async fn sandbox_without_its_container(
    state: &Arc<AppState>,
    home: &std::path::Path,
    id: &str,
) -> crate::session::test_support::EnvGuard {
    for inst in state.instances.write().await.iter_mut() {
        if inst.id == id {
            let shared = crate::session::test_support::sandbox_needing_login(home, inst);
            crate::session::test_support::write_fake_shared_credential(&shared);
        }
    }
    seed_native_rows_for_test(state).await;
    crate::session::test_support::missing_container_runtime(home).0
}

/// Like [`build_test_app_state`] but with CityHall client mode on, so route
/// tests can assert the mode's 403/400 guards fire (#7).
pub fn build_test_app_state_cityhall(prior: Vec<Instance>) -> Arc<AppState> {
    build_test_app_state_impl(
        prior,
        Vec::new(),
        Vec::new(),
        None,
        true,
        |_| {},
        std::convert::identity,
    )
}

/// Like [`build_test_app_state`] but seeds the DNS-rebinding allowlist and,
/// optionally, a real auth token so tests can exercise `access_policy` and
/// the router layering, including the before-auth ordering (#2735).
pub fn build_test_app_state_with_policy(
    prior: Vec<Instance>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token: Option<String>,
) -> Arc<AppState> {
    build_test_app_state_impl(
        prior,
        allowed_hosts,
        allowed_origins,
        token,
        false,
        |_| {},
        std::convert::identity,
    )
}

pub fn build_test_app_state_with_policy_configured(
    prior: Vec<Instance>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token: Option<String>,
    configure: impl FnOnce(&mut AppState),
) -> Arc<AppState> {
    build_test_app_state_impl(
        prior,
        allowed_hosts,
        allowed_origins,
        token,
        false,
        configure,
        std::convert::identity,
    )
}

pub fn build_test_app_state_configured(
    prior: Vec<Instance>,
    configure: impl FnOnce(&mut AppState),
) -> Arc<AppState> {
    build_test_app_state_impl(
        prior,
        Vec::new(),
        Vec::new(),
        None,
        false,
        configure,
        std::convert::identity,
    )
}

/// A state for ingress tests: optional bearer token and passphrase login, with the
/// plaintext-remote gate and proxy mode set explicitly.
pub fn build_test_app_state_ingress(
    token: Option<String>,
    passphrase: Option<&str>,
    proxy_mode: bool,
    allow_plaintext_remote: bool,
) -> Arc<AppState> {
    build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["localhost".to_string()],
        vec!["http://localhost:8080".to_string()],
        token,
        |state| {
            state.login_manager = Arc::new(login::LoginManager::new(passphrase));
            state.behind_tunnel = proxy_mode;
            state.trust_cf_header = proxy_mode;
            state.allow_plaintext_remote = allow_plaintext_remote;
        },
    )
}

/// Like [`build_test_app_state`] but every worker start goes through
/// `launcher`, so a test decides how a start ends.
#[cfg(test)]
pub(crate) fn build_test_app_state_with_launcher(
    prior: Vec<Instance>,
    launcher: crate::acp::supervisor::Launcher,
) -> Arc<AppState> {
    build_test_app_state_impl(
        prior,
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |s| s.with_launcher(launcher),
    )
}

pub(crate) fn build_test_app_state_impl(
    prior: Vec<Instance>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token: Option<String>,
    cityhall_mode: bool,
    configure: impl FnOnce(&mut AppState),
    customize: impl FnOnce(
        crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
    )
        -> crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
) -> Arc<AppState> {
    build_test_app_state_impl_with_event_store(
        prior,
        allowed_hosts,
        allowed_origins,
        token,
        None,
        |state| {
            state.cityhall_mode = cityhall_mode;
            configure(state);
        },
        customize,
    )
}

pub(crate) fn build_test_app_state_impl_with_event_store(
    prior: Vec<Instance>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token: Option<String>,
    event_store: Option<Arc<crate::acp::event_store::EventStore>>,
    configure: impl FnOnce(&mut AppState),
    customize: impl FnOnce(
        crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
    )
        -> crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
) -> Arc<AppState> {
    build_test_app_state_with_event_capacity(
        prior,
        allowed_hosts,
        allowed_origins,
        token,
        (event_store, 8),
        configure,
        customize,
    )
}

/// The managed SDK host observes complete bounded workloads without changing retention.
pub(crate) fn build_test_app_state_with_event_capacity(
    prior: Vec<Instance>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    token: Option<String>,
    events: (Option<Arc<crate::acp::event_store::EventStore>>, usize),
    configure: impl FnOnce(&mut AppState),
    customize: impl FnOnce(
        crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
    )
        -> crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
) -> Arc<AppState> {
    let (event_store, event_capacity) = events;
    let event_store = event_store.unwrap_or_else(|| {
        Arc::new(crate::acp::event_store::EventStore::temporary_for_test(100).expect("event store"))
    });
    let acp_events_tx = broadcast::channel::<AcpBroadcastFrame>(event_capacity).0;
    let acp_control_cache = Arc::clone(event_store.control_cache());
    let sink = Arc::new(crate::acp::supervisor::ChannelSink::new(
        acp_events_tx.clone(),
        Arc::clone(&event_store),
    ));
    let supervisor = std::sync::Arc::new(
        customize(crate::acp::supervisor::Supervisor::with_capacity(sink, 1))
            .without_adapter_installs()
            .with_native_admission(),
    );
    supervisor.hydrate_seqs(
        event_store
            .all_session_seqs()
            .expect("event publication frontiers"),
    );
    let instances = Arc::new(RwLock::new(prior));
    let instance_locks = Arc::new(RwLock::new(HashMap::new()));
    let idempotency_locks = Arc::new(RwLock::new(HashMap::new()));
    let telemetry_session_creates = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mutation_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let file_watch = FileWatchService::noop();
    let session_service = Arc::new(session_service::SessionService::new(
        Arc::clone(&instances),
        Arc::clone(&instance_locks),
        Arc::clone(&file_watch),
        Arc::clone(&telemetry_session_creates),
        Arc::clone(&mutation_epoch),
        session_service::AcpDeps {
            supervisor: supervisor.clone(),
            event_store: event_store.clone(),
            control_cache: acp_control_cache.clone(),
        },
        tokio_util::sync::CancellationToken::new(),
    ));
    let shutdown = session_service.work.shutdown.clone();
    let mut state = AppState {
        profile: "test".to_owned().into(),
        core_only: false,
        read_only: false,
        cityhall_mode: false,
        instances,
        profile_namespace: Arc::new(RwLock::new(())),
        profile_retirements: Default::default(),
        aliased_worker_stores: Default::default(),
        publication: Arc::new(RwLock::new(())),
        reload_lane: tokio::sync::Mutex::new(()),
        sidebar_view_lane: Arc::new(tokio::sync::Mutex::new(())),
        web_plugin_sort: std::sync::Mutex::new(None),
        replaced_binary: Default::default(),
        canonical_metadata: RwLock::new(super::reload::CanonicalMetadata {
            default_profile: "test".into(),
            ..Default::default()
        }),
        canonical_health: RwLock::new(crate::daemon::RuntimeHealth::Healthy),
        canonical_diagnostics: Default::default(),
        runtime: super::runtime::NativeRuntime::new(
            "test".into(),
            None,
            session_service.work.clone(),
        ),
        runtime_read_cache: Default::default(),
        session_service,
        token_manager: Arc::new(TokenManager::new(token, Duration::from_secs(3600))),
        login_manager: Arc::new(login::LoginManager::new(None)),
        mcp_session_secret: None,
        mcp_oauth_proxy_secret: None,
        passkey_manager: Arc::new(super::passkeys::PasskeyManager::in_memory()),
        rate_limiter: Arc::new(RateLimiter::new()),
        behind_tunnel: false,
        trust_cf_header: false,
        // Handler tests drive requests from arbitrary peers; the 426 gate has its own tests.
        allow_plaintext_remote: true,
        auth_mode: "none",
        serve_mode: "local",
        allowed_hosts,
        allowed_origins,
        instance_locks,
        idempotency_locks,
        access_requests: Default::default(),
        plugin_prompts: Default::default(),
        create_progress: Default::default(),
        pane_approvals: Default::default(),
        list_sessions_resolver_misses: std::sync::atomic::AtomicUsize::new(0),
        session_cfg_store: Default::default(),
        smart_rename_inflight: std::sync::Mutex::new(std::collections::HashSet::new()),
        smart_rename_attempted: std::sync::Mutex::new(std::collections::HashSet::new()),
        smart_rename_semaphore: tokio::sync::Semaphore::new(
            crate::session::smart_rename::MAX_CONCURRENT,
        ),
        summary_inflight: std::sync::Mutex::new(std::collections::HashSet::new()),
        retry_starting: Default::default(),
        boot_seeds: std::sync::Mutex::new(std::collections::HashMap::new()),
        summary_semaphore: tokio::sync::Semaphore::new(
            crate::session::conversation_summary::MAX_CONCURRENT,
        ),
        runtime_read_semaphore: Arc::new(tokio::sync::Semaphore::new(
            crate::server::runtime_ws::RUNTIME_READ_CONCURRENCY,
        )),
        recently_restarted: crate::session::recovery::new_recently_restarted(),
        mutation_epoch: Arc::clone(&mutation_epoch),
        recovery_pending: crate::session::recovery::new_recovery_pending(),
        metrics_sampler: tokio::sync::Mutex::new(Default::default()),
        cleanup_defaults_cache: RwLock::new(CleanupDefaultsCache {
            refreshed_at: std::time::Instant::now(),
            entries: HashMap::new(),
        }),
        changed_files_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
        remote_owner_cache: RwLock::new(HashMap::new()),
        status_tx: broadcast::channel(STATUS_CHANNEL_CAPACITY).0,
        lifecycle: crate::server::lifecycle_feed::LifecycleFeed::new(),
        acp_events_tx,
        acp_event_store: event_store,
        acp_control_cache,
        acp_supervisor: supervisor,
        plugin_host: None,
        mcp_auth: Arc::new(
            crate::server::mcp_auth::LoginManager::new(
                &crate::session::get_app_dir().expect("app dir"),
                None,
            )
            .expect("MCP login manager"),
        ),
        mcp_callback_base: None,
        remote_serve_url: None,
        plugin_jobs: Arc::new(api::plugins::PluginJobRegistry::new()),
        push: None,
        push_login_gate: tokio::sync::Mutex::new(()),
        push_enabled: false,
        web_config: crate::session::config::WebConfig::default(),
        mcp_config: crate::session::config::McpConfig::default(),
        web_presence: std::sync::Mutex::new(HashMap::new()),
        unused: Default::default(),
        sleep_inhibit_snapshot: std::sync::atomic::AtomicU8::new(0),
        telemetry_usage_seen: crate::telemetry::usage_signals::UsageSeenCounters::new(),
        telemetry_web_clients: FormFactorCounters::default(),
        telemetry_structured_clients: FormFactorCounters::default(),
        telemetry_session_creates,
        telemetry_structured: StructuredTelemetryCounters::default(),
        telemetry_last_reported: std::sync::Mutex::new(None),
        acp_worker_retirements: std::sync::Mutex::new(std::collections::HashSet::new()),
        shutdown,
        file_watch,
        disk_changed: Arc::new(tokio::sync::Notify::new()),
        disk_watch_handles: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
    };
    configure(&mut state);
    let state = Arc::new(state);
    state.session_service.bind_native_state(&state);
    state
}

pub async fn refresh_canonical_metadata_for_test(state: &Arc<AppState>) {
    let loaded = super::reload::load_all_profiles(&state.file_watch).expect("load profiles");
    *state.canonical_metadata.write().await = loaded.metadata;
}

/// Accept fixture disk rows and component health through the normal reload commit.
pub async fn accept_runtime_read_cache_for_test(state: &Arc<AppState>) {
    let read_epoch = state
        .mutation_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let (loaded, metadata) = super::reload::load_profiles_for_reload(&state.file_watch);
    super::reload::reload_state_instances_from_disk(
        state,
        loaded,
        Vec::new(),
        super::state::StatusSource::DiskOnly,
        read_epoch,
        metadata,
        Default::default(),
    )
    .await;
}

/// Wait for work the daemon deferred, such as a dropped handoff's lifecycle release, so a
/// following disk read and its epoch describe settled state.
pub async fn drain_runtime_work_for_test(state: &Arc<AppState>) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.runtime.work.drain(),
    )
    .await
    .expect("deferred runtime work did not settle within 10 seconds");
}

pub fn select_retained_for_test(row: &mut Instance) {
    assert!(row.acp_establishment.is_none());
    assert!(row.fork_pending.is_none() && row.import_pending != Some(true));
    let id = row
        .acp_session_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    row.resume_intent = crate::session::ResumeIntent::Use(id);
}

#[cfg(test)]
pub(crate) fn seed_applied_acp_selection_for_test(row: &mut Instance) {
    let sid = row
        .acp_session_id
        .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
    row.resume_intent = crate::session::ResumeIntent::Use(sid.clone());
    row.acp_establishment = Some(crate::acp::establishment::AcpEstablishment::Applied {
        attempt_id: uuid::Uuid::new_v4().to_string().parse().unwrap(),
    });
}

pub async fn drain_session_id_updates_for_test(state: &Arc<AppState>) {
    super::session_identity::drain_session_id_updates_in_state(state).await;
}

pub fn attach_session_id_update_for_test(inst: &mut Instance, sid: &str) {
    let poller = crate::session::poller::SessionPoller::new(
        format!("test-tmux-{}", inst.id),
        inst.tool.clone(),
        inst.active_execution.clone(),
    );
    poller.inject_test_update(&inst.id, sid);
    inst.capture_poller
        .set_handle(Some(Arc::new(std::sync::Mutex::new(poller))));
}

/// The Contract Pack's recording entry point, re-exported because
/// `runtime_ws` itself is crate-private and the recorder is an out-of-process
/// tool: it rewrites committed transcripts, so it lives in `tests/`.
pub use super::runtime_ws::{record_exchange, RecordedExchange, RecordedOwner, RecordingPins};

pub fn seed_instances_on_disk_for_test(profile: &str, insts: Vec<Instance>) {
    let storage = Storage::new_unwatched(profile).expect("storage");
    storage
        .update(move |instances, _groups| {
            *instances = insts;
            Ok(())
        })
        .expect("seed sessions.json");
}

/// Seeds the rows `state` holds into their profiles' stores and refreshes the canonical
/// metadata: a launch opens the stored row, so a row that exists only in memory is a session
/// whose source is unavailable. Rows with no profile run under `default`.
pub async fn seed_native_rows_for_test(state: &Arc<AppState>) {
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().expect("app dir"))
        .expect("purge owners");
    let mut by_profile: std::collections::BTreeMap<String, Vec<Instance>> = Default::default();
    for row in state.instances.read().await.iter() {
        by_profile
            .entry(row.source_profile.clone())
            .or_default()
            .push(row.clone());
    }
    for (profile, rows) in by_profile {
        seed_instances_on_disk_for_test(&profile, rows);
    }
    refresh_canonical_metadata_for_test(state).await;
}

/// [`build_test_app_state`] for rows a launch opens from the store (see
/// [`seed_native_rows_for_test`]); a row with no profile gets `default`.
pub async fn build_native_test_app_state(mut rows: Vec<Instance>) -> Arc<AppState> {
    for row in &mut rows {
        if row.source_profile.is_empty() {
            row.source_profile = "default".to_string();
        }
    }
    let state = build_test_app_state(rows);
    seed_native_rows_for_test(&state).await;
    state
}

/// Make storage for `profile` fail on every write: a plain file where its directory belongs.
pub fn block_profile_storage_for_test(profile: &str) {
    let dir = crate::session::get_app_dir()
        .expect("app dir")
        .join("profiles");
    std::fs::create_dir_all(&dir).expect("profiles dir");
    std::fs::write(dir.join(profile), b"").expect("block profile");
}

pub fn load_instances_from_disk_for_test(profile: &str) -> Vec<Instance> {
    Storage::new_unwatched(profile)
        .expect("storage")
        .load()
        .expect("load sessions.json")
}

pub async fn has_disk_watch_handle(state: &Arc<AppState>, profile: &str) -> bool {
    state.disk_watch_handles.lock().await.contains_key(profile)
}

pub fn build_router_for_test(state: Arc<AppState>) -> axum::Router {
    super::router::build_router(state)
}

pub async fn token_auth_failures_for_test(state: &Arc<AppState>, ip: std::net::IpAddr) -> u32 {
    state
        .rate_limiter
        .failure_count(ip, super::rate_limit::AuthBudget::Token)
        .await
}

#[cfg(target_os = "linux")]
pub fn serve_sandbox_mcp_socket_for_test(
    state: Arc<AppState>,
    dir: &Path,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let socket = super::plugin_mcp_socket::bind_in(dir)?
        .ok_or_else(|| anyhow::anyhow!("another process answers on the socket"))?;
    Ok(tokio::spawn(super::plugin_mcp_socket::serve(state, socket)))
}

pub async fn disk_watch_handle_count(state: &Arc<AppState>) -> usize {
    state.disk_watch_handles.lock().await.len()
}

pub use super::api::system::{create_profile, delete_profile, rename_profile};

pub async fn add_profile_disk_watch(state: &Arc<AppState>, profile: &str) {
    super::add_profile_disk_watch(state, profile).await
}

pub async fn rename_profile_disk_watch(state: &Arc<AppState>, old: &str, new: &str) {
    super::rename_profile_disk_watch(state, old, new).await
}

/// Configure both collaborators before binding the native runtime.
pub fn replace_file_watch(state: &mut AppState, fw: Arc<crate::file_watch::FileWatchService>) {
    Arc::get_mut(&mut state.session_service)
        .expect("configure session service before sharing it")
        .file_watch = fw.clone();
    state.file_watch = fw;
}

/// Read the current `Arc<FileWatchService>` for tests asserting on
/// `subscriber_count`. The Arc clone is cheap.
pub fn file_watch(state: &AppState) -> Arc<crate::file_watch::FileWatchService> {
    state.file_watch.clone()
}

pub async fn reload_disk_snapshot_at_epoch_for_test(
    state: &Arc<AppState>,
    fresh: Vec<Instance>,
    read_epoch: u64,
) {
    let metadata = state.canonical_metadata.read().await.clone();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        super::reload::reload_state_instances_from_disk(
            state,
            fresh.into(),
            Vec::new(),
            super::state::StatusSource::DiskOnly,
            read_epoch,
            Ok(metadata),
            Default::default(),
        ),
    )
    .await
    .expect("disk snapshot reload did not finish within 30 seconds");
}

pub async fn reload_disk_only_for_test(
    state: &Arc<AppState>,
    fresh: Vec<Instance>,
    live_worker_records: Vec<(crate::process::worker_registry::WorkerRecord, String)>,
) {
    let read_epoch = state
        .mutation_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let metadata = state.canonical_metadata.read().await.clone();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        super::reload::reload_state_instances_from_disk(
            state,
            fresh.into(),
            live_worker_records,
            super::state::StatusSource::DiskOnly,
            read_epoch,
            Ok(metadata),
            Default::default(),
        ),
    )
    .await
    .expect("disk-only reload did not finish within 30 seconds");
}

pub async fn reload_tmux_applied_for_test(
    state: &Arc<AppState>,
    fresh: Vec<Instance>,
    live_worker_records: Vec<(crate::process::worker_registry::WorkerRecord, String)>,
) {
    let read_epoch = state
        .mutation_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let metadata = state.canonical_metadata.read().await.clone();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        super::reload::reload_state_instances_from_disk(
            state,
            fresh.into(),
            live_worker_records,
            super::state::StatusSource::TmuxApplied,
            read_epoch,
            Ok(metadata),
            Default::default(),
        ),
    )
    .await
    .expect("Tmux-applied reload did not finish within 30 seconds");
}

/// Install a global `before_session` hook that creates `<label>-ready` in `dir` and blocks
/// until `<label>-release` exists, so a test can commit a peer write inside a launch's hook
/// window. Returns `(ready, release)`.
#[cfg(test)]
pub(crate) fn install_blocking_before_session_hook(
    dir: &std::path::Path,
    label: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let ready = dir.join(format!("{label}-ready"));
    let release = dir.join(format!("{label}-release"));
    let hook = format!(
        ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
        ready.display(),
        release.display()
    );
    crate::session::config::update_config(|global| {
        global.host_hooks.before_session = vec![hook];
    })
    .expect("install before_session hook");
    (ready, release)
}

#[cfg(test)]
pub(crate) use crate::acp::supervisor::test_support::counting_failing_launcher;

/// A launcher that hands back a fake worker that accepts commands, keeping the
/// event senders alive so the drains never see a close.
#[cfg(test)]
pub(crate) fn succeeding_launcher() -> crate::acp::supervisor::Launcher {
    succeeding_launcher_with_senders().0
}

#[cfg(test)]
type WorkerSenders = Arc<std::sync::Mutex<Vec<crate::acp::event_sender::EventSender>>>;

#[cfg(test)]
pub(crate) fn succeeding_launcher_with_senders() -> (crate::acp::supervisor::Launcher, WorkerSenders)
{
    let launched: WorkerSenders = Default::default();
    let senders = Arc::clone(&launched);
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_config, id| {
        let senders = Arc::clone(&senders);
        Box::pin(async move {
            let (client, tx, _cmds) =
                crate::acp::acp_client::AcpClient::fake_for_test_cmd_recording(id);
            senders.lock().unwrap().push(tx);
            Ok(client)
        })
    });
    (launcher, launched)
}
/// Fail writes to this profile's sessions file while retaining readable rows.
#[cfg(test)]
pub(crate) fn fail_session_writes_for_test(profile: &str) -> impl Drop {
    Storage::new_unwatched(profile)
        .expect("storage")
        .fail_writes_for_test()
}

/// Once the blocking hook signals `ready`, archive the stored rows matching `is_target` under
/// their lifecycle lock, as `aoe session archive --no-kill` does, then release the hook.
/// Returns whether the hook ran and a row was archived; the hook is released either way.
#[cfg(test)]
pub(crate) async fn archive_while_hook_waits(
    (ready, release): &(std::path::PathBuf, std::path::PathBuf),
    profile: &str,
    is_target: impl Fn(&Instance) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let storage = Storage::new_unwatched(profile).expect("storage");
    let target = ready
        .exists()
        .then(|| storage.load().expect("load rows"))
        .and_then(|rows| rows.into_iter().find(|row| is_target(row)));
    if let Some(target) = &target {
        let _lock = storage
            .acquire_instance_lifecycle_lock(&target.id)
            .expect("lifecycle lock");
        storage
            .update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == target.id) {
                    row.archive();
                }
                Ok(())
            })
            .expect("archive stored row");
    }
    std::fs::write(release, b"release").expect("release hook");
    target.is_some()
}

/// Serve a fixture router through the real owner-authenticated private listener.
pub async fn serve_owner_router_for_test(
    socket: &std::path::Path,
    router: axum::Router,
) -> tokio::task::JoinHandle<()> {
    let (listener, lease) = super::peer::bind_private(socket)
        .await
        .expect("fixture private listener");
    tokio::spawn(async move {
        let _lease = lease;
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<super::peer::ConnectionPeer>(),
        )
        .await
        .expect("fixture owner server");
    })
}

/// Everything `f` logs through a plain fmt layer, so tests can assert on the rendered line.
#[cfg(test)]
pub fn capture_log(f: impl FnOnce()) -> String {
    use std::io::Write;
    use tracing_subscriber::layer::SubscriberExt as _;
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, src: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(src);
            Ok(src.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let writer = buf.clone();
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(move || Buf(writer.clone()))
        .with_ansi(false);
    tracing::subscriber::with_default(
        tracing_subscriber::registry::Registry::default().with(layer),
        f,
    );
    let out = buf.lock().unwrap().clone();
    String::from_utf8(out).unwrap()
}
#[cfg(test)]
pub(crate) struct ManagedControlSession {
    pub(crate) client: crate::server::managed::ManagedClient,
    pub(crate) native: crate::server::managed::NativePeer,
    pub(crate) state: Arc<super::AppState>,
    pub(crate) sid: String,
    prompts: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
}

#[cfg(test)]
impl ManagedControlSession {
    pub(crate) fn id(&self) -> &str {
        &self.client.id
    }

    pub(crate) fn save_claude_transcript(&self) {
        use crate::session::capture::store;
        let receipt = self
            .client
            .original_request_context()
            .unwrap()
            .receipt
            .unwrap();
        let execution = receipt.store.as_ref().unwrap();
        let path = store::transcript_path(
            store::transcript_layout(&execution.agent).unwrap(),
            &execution.stores[0],
            execution.cwd.to_str().unwrap(),
            &self.sid,
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"{\"type\":\"user\"}\n").unwrap();
    }

    pub(crate) async fn next_prompt(&mut self) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(10), self.prompts.recv())
            .await
            .expect("actual native prompt arrives")
            .expect("native request lane remains open")
    }

    pub(crate) async fn start_prompt(&mut self, text: &str) -> serde_json::Value {
        use super::session_service::{SendTurnRequest, SessionCaller};
        let id = self.client.id.clone();
        let submission = self.state.session_service.prompt_submission(&id).await;
        self.state
            .session_service
            .send_turn(
                &SessionCaller::User,
                &id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                    resume_reservation: None,
                    text,
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                    no_revive: false,
                },
            )
            .await
            .unwrap_or_else(|error| {
                panic!("explicit input rejected by real retained actor: {error}")
            });
        drop(submission);
        let request = self.next_prompt().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if self
                    .state
                    .session_service
                    .fold_control_state(&id)
                    .await
                    .unwrap()
                    .turn_active
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the actual Native input establishes durable active state");
        request
    }

    pub(crate) async fn finish_prompt(
        &mut self,
        request: &serde_json::Value,
        error_kind: Option<&str>,
    ) {
        let response = match error_kind {
            Some(kind) => serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                "error":{"code":-32603,"message":"original request failed","data":{"errorKind":kind}}}),
            None => {
                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}})
            }
        };
        self.native.send(response).await;
        let reason = if error_kind == Some("rate_limit") {
            "rate_limited"
        } else if error_kind.is_some() {
            "prompt_rejected"
        } else {
            "prompt_complete"
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = self
                    .client
                    .next_event()
                    .await
                    .expect("managed drain stays alive");
                if matches!(&event, crate::acp::Event::Stopped { reason: got, .. } if got == reason)
                {
                    break;
                }
                assert!(!matches!(
                    event,
                    crate::acp::Event::AgentStartupError { .. }
                        | crate::acp::Event::AcpConnectionUnavailable { .. }
                ));
            }
        })
        .await
        .expect("the original result reaches its durable terminal");
    }

    pub(crate) async fn park(&mut self, text: &str) {
        let request = self.start_prompt(text).await;
        self.finish_prompt(&request, Some("rate_limit")).await;
        assert!(matches!(
            self.state
                .acp_event_store
                .rate_limit_park(self.id())
                .unwrap(),
            crate::acp::event_store::ControlKnowledge::Known(Some(_))
        ));
    }

    /// Change clock data only, preserving actual Native provenance and durable budget.
    pub(crate) fn make_quota_due(&self) {
        self.state
            .acp_event_store
            .test_conn()
            .execute(
                "UPDATE acp_events SET created_at=?2 WHERE session_id=?1",
                rusqlite::params![
                    self.id(),
                    (crate::time::Timestamp::now() - crate::time::Duration::days(3)).as_millis()
                ],
            )
            .unwrap();
        self.state.acp_event_store.control_cache().forget(self.id());
    }
}

#[cfg(test)]
pub(crate) async fn managed_control_session(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
    agent_key: &str,
    options: Option<serde_json::Value>,
) -> ManagedControlSession {
    managed_control_session_as(scope, label, agent_key, agent_key, options, false, None).await
}

#[cfg(test)]
pub(crate) async fn managed_control_session_without_autonomous(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
) -> ManagedControlSession {
    managed_control_session_with_features(
        scope,
        label,
        "claude",
        "claude",
        None,
        (false, false),
        ManagedStoreFixture::Opaque(None),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn managed_control_session_with_pinned_adapter(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
) -> ManagedControlSession {
    managed_control_session_with_features(
        scope,
        label,
        "claude",
        "claude",
        None,
        (false, true),
        ManagedStoreFixture::Pinned,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn managed_control_session_without_autonomous_with_pinned_adapter(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
) -> ManagedControlSession {
    managed_control_session_with_features(
        scope,
        label,
        "claude",
        "claude",
        None,
        (false, false),
        ManagedStoreFixture::Pinned,
    )
    .await
}

#[cfg(test)]
enum ManagedStoreFixture {
    Opaque(Option<std::path::PathBuf>),
    Pinned,
}

#[cfg(test)]
pub(crate) async fn managed_control_session_as(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
    agent_key: &str,
    tool: &str,
    options: Option<serde_json::Value>,
    steering: bool,
    native_store: Option<std::path::PathBuf>,
) -> ManagedControlSession {
    managed_control_session_with_features(
        scope,
        label,
        agent_key,
        tool,
        options,
        (steering, true),
        ManagedStoreFixture::Opaque(native_store),
    )
    .await
}

#[cfg(test)]
async fn managed_control_session_with_features(
    scope: &mut crate::server::managed::ManagedScope,
    label: &str,
    agent_key: &str,
    tool: &str,
    options: Option<serde_json::Value>,
    (steering, autonomous): (bool, bool),
    store_fixture: ManagedStoreFixture,
) -> ManagedControlSession {
    let project = scope.tempdir();
    let pinned = matches!(&store_fixture, ManagedStoreFixture::Pinned);
    let native_store = match store_fixture {
        ManagedStoreFixture::Opaque(path) => path,
        ManagedStoreFixture::Pinned => None,
    }
    .unwrap_or_else(|| {
        crate::session::get_app_dir()
            .unwrap()
            .join("managed-control-native-store")
    });
    std::fs::create_dir_all(&native_store).unwrap();
    scope.save_environment(&["CLAUDE_CONFIG_DIR"]);
    std::env::set_var("CLAUDE_CONFIG_DIR", &native_store);
    let sid = uuid::Uuid::new_v4().to_string();
    let response_sid = sid.clone();
    let (sent, prompts) = tokio::sync::mpsc::unbounded_channel();
    let mut config_options = options.unwrap_or_else(|| {
        serde_json::json!([{
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": "old-model", "options": [
                {"value": "old-model", "name": "Old model"},
                {"value": "new-model", "name": "New model"},
                {"value": "plan", "name": "Plan"}
            ]
        }])
    });
    let mut modes = serde_json::json!({
        "currentModeId": "old-mode", "availableModes": [
            {"id": "old-mode", "name": "Old mode"},
            {"id": "new-mode", "name": "New mode"},
            {"id": "plan", "name": "Plan"}
        ]
    });
    let respond = move |request: &serde_json::Value| match request["method"].as_str().unwrap() {
        "initialize" => {
            let mut meta = serde_json::json!({"steering":{"supported":steering}});
            if autonomous {
                meta["ompAutonomousTurns"] = serde_json::json!({"version":1});
            }
            Some(serde_json::json!({
                "jsonrpc":"2.0", "id":request["id"],
                "result":{
                    "protocolVersion":1,
                    "agentCapabilities":{"loadSession":true},
                    "_meta":meta
                }
            }))
        }
        "session/new" | "session/load" => {
            let sid = if request["method"] == "session/new" {
                serde_json::Value::String(response_sid.clone())
            } else {
                request["params"]["sessionId"].clone()
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                    "result":{"sessionId":sid,"configOptions":config_options,"modes":modes}}))
        }
        "session/set_mode" => {
            modes["currentModeId"] = request["params"]["modeId"].clone();
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}}))
        }
        "session/set_config_option" => {
            let selected = config_options
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|option| option["id"] == request["params"]["configId"])
                .expect("the actual Native peer accepts only its advertised options");
            selected["currentValue"] = request["params"]["value"].clone();
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                    "result":{"configOptions":config_options}}))
        }
        "session/prompt" => {
            sent.send(request.clone()).unwrap();
            None
        }
        "_session/steering" if steering => Some(serde_json::json!({
            "jsonrpc":"2.0","id":request["id"],"result":{"outcome":"injected"}
        })),
        "session/cancel" => None,
        other => panic!("unexpected Native method: {other}"),
    };
    let (config, native) = if pinned {
        scope.native_peer_with_pinned_adapter(project.path().into(), agent_key, tool, respond)
    } else {
        scope.native_peer(project.path().into(), agent_key, tool, respond)
    };
    let mut client = scope.spawn(config, label).await.unwrap();
    client.ready().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut assigned = false;
        let mut capabilities = false;
        loop {
            let event = client
                .next_event()
                .await
                .expect("actual original assignment");
            assigned |= matches!(&event, crate::acp::Event::AcpSessionAssigned {
                acp_session_id, connection_ready: true, native_subject: Some(_),
            } if acp_session_id == &sid);
            capabilities |= matches!(&event, crate::acp::Event::PromptCapabilities { .. });
            assert!(!matches!(
                event,
                crate::acp::Event::AgentStartupError { .. }
            ));
            if assigned && capabilities {
                break;
            }
        }
    })
    .await
    .unwrap();
    let state = scope.state.clone();
    accept_runtime_read_cache_for_test(&state).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let finalized = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == client.id)
                .is_some_and(|row| row.launch_is_finalized());
            if finalized {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual creation finishes before control fixture use");
    let creation = tokio::time::timeout(
        Duration::from_secs(10),
        state.session_service.prompt_submission(&client.id),
    )
    .await
    .expect("the actual creation releases its submission custody");
    drop(creation);
    let owner = state
        .acp_supervisor
        .current_native_availability(&client.id)
        .await
        .unwrap()
        .owner
        .expect("actual runner birth");
    assert_eq!(Some(owner), client.lease.spawned_runner());
    assert_ne!(owner.pid, std::process::id());
    // Query the proof already owned by the original launcher; do not replace any
    // inspection or SDK probe that an existing caller armed before this helper.
    let proof = scope.original_native_proof(&client.lease);
    assert_eq!(proof.runner, owner);
    assert_ne!(proof.pid, std::process::id());
    assert_eq!(
        crate::process::process_birth_identity(proof.pid)
            .unwrap()
            .as_ref(),
        Some(&proof.birth),
        "readiness belongs to this original Native incarnation",
    );
    ManagedControlSession {
        client,
        native,
        state,
        sid,
        prompts,
    }
}

#[cfg(test)]
impl ManagedControlSession {
    pub(crate) async fn wait_control(
        &self,
        predicate: impl Fn(&crate::acp::state::AcpState) -> bool,
    ) -> crate::acp::state::AcpState {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let control = self
                    .state
                    .session_service
                    .fold_control_state(self.id())
                    .await
                    .unwrap();
                if predicate(&control) {
                    return control;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual Native control reaches the asserted boundary")
    }

    pub(crate) async fn park_window(
        &mut self,
        text: &str,
        kind: &str,
        resets_at: crate::time::Timestamp,
    ) {
        let request = self.start_prompt(text).await;
        self.native
            .send(serde_json::json!({
                "jsonrpc":"2.0", "method":"session/update", "params":{
                    "sessionId":self.sid,
                    "update":{
                        "sessionUpdate":"usage_update", "used":10, "size":100,
                        "cost":{"amount":0.1,"currency":"USD"},
                        "_meta":{"_claude/rateLimit":{
                            "status":"rejected", "rateLimitType":kind,
                            "resetsAt":resets_at.as_unix_secs()
                        }}
                    }
                }
            }))
            .await;
        // The response and usage notification share the same original peer's ordered stream.
        self.finish_prompt(&request, Some("rate_limit")).await;
        let park = match self
            .state
            .acp_event_store
            .rate_limit_park(self.id())
            .unwrap()
        {
            crate::acp::event_store::ControlKnowledge::Known(Some(park)) => park,
            other => panic!("the original result must establish its known park: {other:?}"),
        };
        let info = park
            .info
            .expect("the original rejected quota window is retained");
        assert_eq!(info.kind, kind);
        assert_eq!(
            info.resets_at.unwrap().as_unix_secs(),
            resets_at.as_unix_secs()
        );
    }

    /// Reuse the first-I/O path from supervisor::launch's managed resource fixtures.
    pub(crate) async fn start_background(
        &mut self,
        agent: bool,
        output_file: &std::path::Path,
    ) -> uuid::Uuid {
        use crate::acp::Event;
        let update = if agent {
            serde_json::json!({
                "sessionUpdate":"tool_call_update", "toolCallId":"tool-background",
                "_meta":{"claudeCode":{"toolName":"Agent","toolResponse":{
                    "agentId":"agent", "description":"research", "prompt":"research",
                    "resolvedModel":"model", "outputFile":output_file,
                    "status":"async_launched"
                }}}
            })
        } else {
            serde_json::json!({
                "sessionUpdate":"tool_call_update", "toolCallId":"tool-background",
                "_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{
                    "backgroundTaskId":"task"
                }}}
            })
        };
        let matching = |event: &Event| {
            if agent {
                matches!(event, Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "agent")
            } else {
                matches!(event, Event::BackgroundTaskStarted { task_id, .. } if task_id == "task")
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                self.native
                    .send(serde_json::json!({
                        "jsonrpc":"2.0", "method":"session/update",
                        "params":{"sessionId":self.sid,"update":update}
                    }))
                    .await;
                while !matching(
                    &self
                        .client
                        .next_event()
                        .await
                        .expect("original resource observer"),
                ) {}
                if let Some(allocation) = self
                    .state
                    .acp_event_store
                    .replay_from(self.id(), 0)
                    .unwrap()
                    .iter()
                    .find_map(|stored| {
                        matching(stored.event.as_ref())
                            .then(|| {
                                stored
                                    .metadata
                                    .resource_witness
                                    .as_ref()
                                    .map(|w| w.allocation)
                            })
                            .flatten()
                    })
                {
                    return allocation;
                }
                // A genuinely new observation, never a promoted history row, retries first I/O.
            }
        })
        .await
        .expect("the original resource reaches first I/O and mints its witness")
    }
}

/// DATA-only fixture. Never pass this metadata to a sink, Native gate, resource, or runtime admission.
#[cfg(test)]
pub(crate) fn sql_projection_metadata() -> crate::acp::event_sender::EventMetadata {
    use crate::acp::event_sender::{EventMetadata, EventScope};
    EventMetadata {
        scope: EventScope::OperationCurrent,
        native_origin: Some(crate::acp::state::NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([0_u8; 32]).unwrap()).unwrap(),
            generation: 1,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: None,
        }),
        operation: Some(crate::acp::protocol::AcpOperationMetadata {
            correlation: crate::acp::establishment::NativeOperationCorrelation::new(None),
            outcome: None,
        }),
        ..EventMetadata::history()
    }
}

/// Serve the production router through the kernel-verified owner Unix acceptor.
#[cfg(all(test, unix))]
pub(crate) async fn serve_local_plugin_fixture(
    state: Arc<AppState>,
    path: &std::path::Path,
    submissions: Arc<std::sync::atomic::AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    let app = build_router_for_test(state).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let submissions = submissions.clone();
            async move {
                if request.method() == axum::http::Method::POST
                    && request.uri().path().ends_with("/update/apply")
                {
                    submissions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                next.run(request).await
            }
        },
    ));
    serve_owner_router_for_test(path, app).await
}

/// An instance whose `workspace_info` is a one-repo workspace rooted at `dir`.
#[cfg(test)]
pub(crate) fn workspace_instance(title: &str, dir: &std::path::Path) -> Instance {
    use crate::acp::mcp_rewrite::test_support::{workspace_info, OUTSIDE_MAIN};
    let mut instance = Instance::new(title, &dir.to_string_lossy());
    instance.workspace_info = Some(workspace_info(
        dir,
        &[("alpha", std::path::Path::new(OUTSIDE_MAIN))],
    ));
    instance
}

/// Asserts a spawn carries `expected`'s workspace layout, not just some workspace.
#[cfg(test)]
pub(crate) fn assert_carries_workspace(
    actual: Option<&crate::session::WorkspaceInfo>,
    expected: &Instance,
    site: &str,
) {
    let expected = expected.workspace_info.as_ref().expect("fixture workspace");
    let actual = actual.unwrap_or_else(|| panic!("{site} dropped the workspace_info"));
    assert_eq!(actual.workspace_dir, expected.workspace_dir, "{site}");
    assert_eq!(actual.repos, expected.repos, "{site}");
}

/// A launcher that records each launch's `workspace_info` and fails the launch.
#[cfg(test)]
pub(crate) fn workspace_capturing_launcher() -> (
    crate::acp::supervisor::Launcher,
    Arc<std::sync::Mutex<Vec<Option<crate::session::WorkspaceInfo>>>>,
) {
    capturing_launcher(|config| config.workspace_info.clone())
}

/// A launcher that records `pick` of each launch's config and fails the launch.
#[cfg(test)]
pub(crate) fn capturing_launcher<T: Send + 'static>(
    pick: fn(&crate::acp::acp_client::SpawnConfig) -> T,
) -> (
    crate::acp::supervisor::Launcher,
    Arc<std::sync::Mutex<Vec<T>>>,
) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _id| {
        recorded.lock().unwrap().push(pick(&config));
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(crate::acp::acp_client::AcpError::Spawn(
                "test launcher".into(),
            ))
        })
    });
    (launcher, seen)
}

/// A launcher whose agent rejects `initialize` for want of a login, as the connection task
/// reports it before the handshake completes.
#[cfg(test)]
pub(crate) fn unauthenticated_launcher() -> crate::acp::supervisor::Launcher {
    Arc::new(|_config, _id| {
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(
                crate::acp::acp_client::AcpError::AuthRequired(
                    "Agent connection failed: Authentication required".into(),
                ),
            )
        })
    })
}
