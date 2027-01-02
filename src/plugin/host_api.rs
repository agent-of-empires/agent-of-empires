//! The capability-gated host API a plugin worker calls over the worker

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use aoe_plugin_api::{SuggestionsSpec, UiSlot};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::events::{self, Order, Schema, SeqBound};
use crate::plugin::phone_push::{
    PhonePush, PhonePushes, PushActionSpec, PushReplySpec, PushTarget,
};
use crate::plugin::protocol::codes;
use crate::plugin::suggestions;
use crate::plugin::ui_state::{
    check_notification_text, NotifyTarget, Tone, UiError, UiSnapshot, UiStore,
};
use crate::session::Storage;

/// File name of the plugin database under the app directory.
pub(crate) const EVENTS_DB: &str = "plugin_events.db";

const CAP_WORKER: &str = "runtime.worker";
pub const CAP_SESSION_READ: &str = "session.read";
const CAP_SESSION_WRITE: &str = "session.write";
pub const CAP_NOTIFICATIONS: &str = "notifications";
const CAP_COMPOSER_WRITE: &str = "composer.write";
const CAP_BROWSER_OPEN: &str = "browser_open";

const STORAGE_MAX_KEYS: usize = 64;
const STORAGE_MAX_KEY_BYTES: usize = 256;
const STORAGE_MAX_VALUE_BYTES: usize = 64 * 1024;

pub struct HostApiState {
    events: Mutex<Connection>,
    schema: Schema,
    retention: usize,
    profile: String,
    ui: UiStore,
    settings_revision: std::sync::atomic::AtomicU64,
    /// Providers asked to refresh: when, and the provider's publish count at that moment.
    refreshing: Mutex<HashMap<String, (Instant, u64)>>,
    /// Publishes seen per provider. Counted, not timestamped: a publish in the same second
    /// as a refresh request must still end it.
    publishes: Mutex<HashMap<String, u64>>,
    /// Wakes the auto start sweep; a permit is kept when nothing waits, so publishes coalesce.
    published: tokio::sync::Notify,
    /// Criteria whose switch was just turned on, each for a sweep of that kind
    /// alone. A publish sweeps every kind, so a wake lost to a slow receiver
    /// only delays one kind to the next publish.
    auto_start_wakes: tokio::sync::broadcast::Sender<(String, String)>,
    phone_pushes: PhonePushes,
    /// Where launch failures are recorded; absent in reduced hosts.
    pub(crate) start_errors: Option<std::sync::Arc<crate::acp::control_cache::ControlStateCache>>,
    /// The server's handler for suggestions calls, installed once the state exists.
    suggestions_rpc: OnceLock<std::sync::Arc<dyn crate::plugin::suggestions_rpc::SuggestionsRpc>>,
}

/// A worker that never answers stops counting as refreshing after this long.
const REFRESH_TTL: Duration = Duration::from_secs(120);

/// Switch-ons buffered for the sweep; a batch larger than this only costs one
/// kind a wait until the next publish.
const AUTO_START_WAKES: usize = 32;

impl HostApiState {
    pub fn open(
        db_path: &std::path::Path,
        profile: &str,
        retention: usize,
    ) -> anyhow::Result<Self> {
        let schema = Schema::new("plugin_host")?;
        let conn = events::open(db_path, &schema)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS plugin_storage (
                 plugin_id  TEXT NOT NULL,
                 key        TEXT NOT NULL,
                 value_json TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (plugin_id, key)
             );",
        )
        .context("create plugin_storage table")?;
        suggestions::init(&conn).context("create suggestion tables")?;
        Ok(Self {
            events: Mutex::new(conn),
            schema,
            retention,
            profile: profile.to_string(),
            ui: UiStore::new(),
            settings_revision: std::sync::atomic::AtomicU64::new(0),
            refreshing: Mutex::new(HashMap::new()),
            publishes: Mutex::new(HashMap::new()),
            published: tokio::sync::Notify::new(),
            auto_start_wakes: tokio::sync::broadcast::channel(AUTO_START_WAKES).0,
            phone_pushes: PhonePushes::new(),
            start_errors: None,
            suggestions_rpc: OnceLock::new(),
        })
    }

    pub fn set_suggestions_rpc(
        &self,
        rpc: std::sync::Arc<dyn crate::plugin::suggestions_rpc::SuggestionsRpc>,
    ) {
        assert!(
            self.suggestions_rpc.set(rpc).is_ok(),
            "suggestions RPC is installed once"
        );
    }

    pub(crate) fn suggestions_rpc(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::plugin::suggestions_rpc::SuggestionsRpc>> {
        self.suggestions_rpc.get().cloned()
    }

    /// Why a session in `status` failed to start; only an `Error` session has one.
    pub(crate) fn start_error(
        &self,
        session_id: &str,
        status: crate::session::Status,
    ) -> Option<crate::acp::control_cache::StartError> {
        if status != crate::session::Status::Error {
            return None;
        }
        self.start_errors.as_ref()?.start_error(session_id)
    }

    pub(crate) fn mark_refreshing(&self, provider_id: &str) {
        let seen = self.publish_count(provider_id);
        self.refreshing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(provider_id.to_string(), (Instant::now(), seen));
    }

    pub(crate) fn clear_refreshing(&self, provider_id: &str) {
        self.refreshing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(provider_id);
    }

    fn publish_count(&self, provider_id: &str) -> u64 {
        let publishes = self.publishes.lock().unwrap_or_else(|p| p.into_inner());
        publishes.get(provider_id).copied().unwrap_or(0)
    }

    fn record_publish(&self, provider_id: &str) {
        let mut publishes = self.publishes.lock().unwrap_or_else(|p| p.into_inner());
        *publishes.entry(provider_id.to_string()).or_insert(0) += 1;
        self.published.notify_one();
    }

    pub(crate) fn notify_published(&self) {
        self.published.notify_one();
    }

    /// Wakes the sweep for the criterion whose switch was just turned on, so it
    /// starts what it can before the next publish.
    pub(crate) fn wake_auto_start(&self, provider_id: String, criterion: String) {
        // A stopped sweep has no subscriber to wake.
        _ = self.auto_start_wakes.send((provider_id, criterion));
    }

    pub(crate) fn auto_start_wakes(&self) -> tokio::sync::broadcast::Receiver<(String, String)> {
        self.auto_start_wakes.subscribe()
    }

    pub(crate) fn phone_pushes(&self) -> tokio::sync::broadcast::Receiver<PhonePush> {
        self.phone_pushes.subscribe()
    }

    pub(crate) async fn wait_published(&self) {
        self.published.notified().await;
    }

    /// Providers asked to refresh, within [`REFRESH_TTL`], that have not published since.
    pub(crate) fn refreshing_providers(&self) -> HashSet<String> {
        self.refreshing_providers_at(Instant::now())
    }

    fn refreshing_providers_at(&self, now: Instant) -> HashSet<String> {
        let mut pending = self.refreshing.lock().unwrap_or_else(|p| p.into_inner());
        pending.retain(|_, (at, _)| now.saturating_duration_since(*at) < REFRESH_TTL);
        pending
            .iter()
            .filter(|(id, (_, seen))| self.publish_count(id) == *seen)
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn storage(&self) -> anyhow::Result<Storage> {
        Storage::new_unwatched(&self.profile)
    }

    pub(crate) fn profile(&self) -> &str {
        &self.profile
    }

    /// The profile key suggestions are stored and read under.
    pub fn suggestions_profile(&self) -> String {
        crate::session::config::effective_profile(&self.profile)
    }

    /// Run `f` on the plugin database with the profile key suggestions are
    /// stored and read under. The key is resolved before the shared lock is
    /// taken, and `f` must stay a short query: every worker RPC waits behind it.
    pub fn with_suggestions_db<T>(&self, f: impl FnOnce(&Connection, &str) -> T) -> T {
        let profile = self.suggestions_profile();
        let conn = self.events.lock().unwrap_or_else(|p| p.into_inner());
        f(&conn, &profile)
    }

    /// `with_suggestions_db` for a worker's write: refused, under the same lock
    /// `forget_publication` takes, once the worker's generation is retired, so
    /// an RPC admitted before a restart or uninstall cannot recreate or replace
    /// what the host cleared or the new worker published.
    fn with_suggestions_db_as<T>(
        &self,
        ctx: &PluginRpcContext,
        f: impl FnOnce(&Connection, &str) -> Result<T, DispatchError>,
    ) -> Result<T, DispatchError> {
        self.with_suggestions_db(|conn, profile| {
            if !self.ui.is_current(&ctx.plugin_id, ctx.ui_generation) {
                return Err(DispatchError {
                    code: codes::FAILED_PRECONDITION,
                    message: "plugin worker was replaced or stopped".into(),
                    data: None,
                });
            }
            f(conn, profile)
        })
    }

    pub fn bump_settings_revision(&self) -> u64 {
        self.settings_revision
            .fetch_add(1, std::sync::atomic::Ordering::Release)
            + 1
    }

    pub(super) fn settings_revision(&self) -> u64 {
        self.settings_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn begin_ui_generation(&self, plugin_id: &str) -> u64 {
        self.ui.begin_generation(plugin_id)
    }

    pub fn clear_ui(&self, plugin_id: &str, generation: u64) -> bool {
        self.ui.clear_plugin(plugin_id, generation)
    }

    pub fn ui_snapshot(&self) -> UiSnapshot {
        self.ui.snapshot()
    }

    pub fn ui_revision(&self, plugin_id: &str, session_id: Option<&str>) -> u64 {
        self.ui.revision(plugin_id, session_id)
    }

    /// Publishes session-scoped UI entries as one live worker generation of the plugin would.
    #[cfg(any(test, debug_assertions))]
    pub fn set_ui_entries_for_test(
        &self,
        plugin_id: &str,
        session_id: &str,
        entries: &[(UiSlot, &str, Value)],
    ) {
        let generation = self.ui.begin_generation(plugin_id);
        for (slot, id, payload) in entries {
            self.ui
                .set(plugin_id, generation, *slot, id, Some(session_id), payload)
                .expect("a valid UI entry");
        }
    }

    pub fn notify_host(
        &self,
        plugin_id: &str,
        tone: crate::plugin::ui_state::Tone,
        title: String,
        body: Option<String>,
    ) {
        if let Err(error) = self.ui.notify(plugin_id, tone, title, body, None, None) {
            tracing::debug!(target: "plugin.host", plugin = %plugin_id, ?error, "host notify rejected");
        }
    }
}

pub struct PluginRpcContext {
    pub plugin_id: String,
    pub granted_capabilities: Vec<String>,
    pub ui_contributions: HashSet<(UiSlot, String)>,
    /// Ids of the plugin's pages that declare `deep_link`.
    pub deep_link_pages: HashSet<String>,
    pub ui_generation: u64,
    /// The `[suggestions]` spec of the manifest this worker was launched from.
    pub suggestions_spec: Option<SuggestionsSpec>,
}

impl PluginRpcContext {
    pub fn require(&self, capability: &str) -> Result<(), DispatchError> {
        if self.granted_capabilities.iter().any(|c| c == capability) {
            Ok(())
        } else {
            Err(DispatchError {
                code: codes::FORBIDDEN,
                message: format!(
                    "plugin {} did not declare or was not granted capability {capability:?}",
                    self.plugin_id
                ),
                data: Some(serde_json::json!({
                    "kind": "capability_missing",
                    "required_capability": capability,
                })),
            })
        }
    }
}

#[derive(Debug, Clone)]
pub struct DispatchError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl DispatchError {
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: codes::INVALID_PARAMS,
            message: msg.into(),
            data: None,
        }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: codes::INTERNAL_ERROR,
            message: msg.into(),
            data: None,
        }
    }
    pub fn method_not_found(method: &str) -> Self {
        Self {
            code: codes::METHOD_NOT_FOUND,
            message: format!("unknown method {method:?}"),
            data: None,
        }
    }

    pub fn with_kind(code: i64, kind: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(serde_json::json!({ "kind": kind })),
        }
    }
}

pub fn dispatch(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    method: &str,
    params: &Value,
) -> Result<Value, DispatchError> {
    match method {
        "suggestions.set" => {
            ctx.require(CAP_WORKER)?;
            let spec = suggestions_spec(ctx)?;
            let api_version = plugin_api_version(ctx);
            let stored = state.with_suggestions_db_as(ctx, |conn, profile| {
                suggestions::set(conn, profile, &ctx.plugin_id, &spec, api_version, params)
            });
            if stored.is_ok() {
                state.record_publish(&ctx.plugin_id);
            }
            stored
        }
        "suggestions.error" => {
            ctx.require(CAP_WORKER)?;
            suggestions_spec(ctx)?;
            let stored = state.with_suggestions_db_as(ctx, |conn, profile| {
                suggestions::error(conn, profile, &ctx.plugin_id, params)
            });
            if stored.is_ok() {
                state.record_publish(&ctx.plugin_id);
            }
            stored
        }
        "suggestions.checks.set" => {
            ctx.require(CAP_WORKER)?;
            suggestions_spec(ctx)?;
            let stored = state.with_suggestions_db_as(ctx, |conn, profile| {
                suggestions::set_checks(conn, profile, &ctx.plugin_id, params)
            });
            // A worker may answer a refresh with checks alone, which leaves `updated_at` as it was.
            if stored.is_ok() {
                state.clear_refreshing(&ctx.plugin_id);
            }
            stored
        }
        "suggestions.sources" => {
            ctx.require(CAP_WORKER)?;
            let spec = suggestions_spec(ctx)?;
            state.with_suggestions_db_as(ctx, |conn, profile| {
                suggestions::sources(conn, profile, &ctx.plugin_id, &spec)
            })
        }
        "projects.list" => {
            ctx.require(CAP_SESSION_READ)?;
            projects_list(state)
        }
        "events.publish" => {
            ctx.require(CAP_WORKER)?;
            events_publish(state, params)
        }
        "events.subscribe" => {
            ctx.require(CAP_WORKER)?;
            events_subscribe(state, params)
        }
        "session.meta.get" => {
            ctx.require(CAP_SESSION_READ)?;
            session_meta_get(state, ctx, params)
        }
        "session.meta.set" => {
            ctx.require(CAP_SESSION_WRITE)?;
            session_meta_set(state, ctx, params)
        }
        "session.meta.cas" => {
            ctx.require(CAP_SESSION_WRITE)?;
            session_meta_cas(state, ctx, params)
        }
        "session.capture.set" => {
            ctx.require(CAP_SESSION_WRITE)?;
            session_capture_set(state, ctx, params)
        }
        "session.capture.exists" => {
            ctx.require(CAP_SESSION_WRITE)?;
            if plugin_api_version(ctx) < CAPTURE_EXISTS_API_VERSION {
                return Err(DispatchError::method_not_found(method));
            }
            session_capture_exists(state, ctx, params)
        }
        "sessions.list" => {
            ctx.require(CAP_SESSION_READ)?;
            sessions_list(state, params)
        }
        "config.get" => {
            ctx.require(CAP_WORKER)?;
            config_get(state, ctx, params)
        }
        "ui.state.set" => {
            ctx.require(CAP_WORKER)?;
            ui_state_set(state, ctx, params)
        }
        "ui.state.remove" => {
            ctx.require(CAP_WORKER)?;
            ui_state_remove(state, ctx, params)
        }
        "ui.notify" => {
            ctx.require(CAP_NOTIFICATIONS)?;
            ui_notify(state, ctx, params)
        }
        "ui.notify.clear" => {
            ctx.require(CAP_NOTIFICATIONS)?;
            ui_notify_clear(state, ctx, params)
        }
        "ui.open_url" => {
            ctx.require(CAP_BROWSER_OPEN)?;
            ui_open_url(state, ctx, params)
        }
        "plugin.storage.get" => {
            ctx.require(CAP_WORKER)?;
            plugin_storage_get(state, ctx, params)
        }
        "plugin.storage.set" => {
            ctx.require(CAP_WORKER)?;
            plugin_storage_set(state, ctx, params)
        }
        "plugin.storage.cas" => {
            ctx.require(CAP_WORKER)?;
            plugin_storage_cas(state, ctx, params)
        }
        "plugin.storage.remove" => {
            ctx.require(CAP_WORKER)?;
            plugin_storage_remove(state, ctx, params)
        }
        other => Err(DispatchError::method_not_found(other)),
    }
}

/// The `api_version` of the plugin's manifest, which gates payload fields a
/// worker may publish.
pub fn plugin_api_version(ctx: &PluginRpcContext) -> u32 {
    crate::plugin::registry()
        .get(&ctx.plugin_id)
        .filter(|p| p.active())
        .map_or(0, |p| p.manifest.api_version)
}

/// The spec the worker launched with, refused once the installed manifest has moved on.
fn suggestions_spec(ctx: &PluginRpcContext) -> Result<SuggestionsSpec, DispatchError> {
    let forbidden = || DispatchError {
        code: codes::FORBIDDEN,
        message: "plugin did not declare suggestions".into(),
        data: None,
    };
    let launched = ctx.suggestions_spec.clone().ok_or_else(forbidden)?;
    let current = crate::plugin::registry()
        .get(&ctx.plugin_id)
        .filter(|p| p.active())
        .and_then(|p| p.manifest.suggestions.clone())
        .ok_or_else(forbidden)?;
    if suggestions::spec_hash(&current) != suggestions::spec_hash(&launched) {
        return Err(DispatchError {
            code: codes::FAILED_PRECONDITION,
            message: "plugin manifest changed since this worker launched".into(),
            data: None,
        });
    }
    Ok(launched)
}

fn projects_list(state: &HostApiState) -> Result<Value, DispatchError> {
    let profile = crate::session::config::effective_profile(&state.profile);
    let projects: Vec<Value> = crate::session::projects::load_merged(&profile)
        .map_err(|e| DispatchError::internal(e.to_string()))?
        .into_iter()
        .map(|project| json!({ "name": project.name, "path": project.path }))
        .collect();
    Ok(json!({ "projects": projects }))
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, DispatchError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| DispatchError::invalid_params(format!("missing string param {key:?}")))
}

fn optional_str_param<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, DispatchError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(DispatchError::invalid_params(format!(
            "param {key:?} must be a string"
        ))),
    }
}

fn events_publish(state: &HostApiState, params: &Value) -> Result<Value, DispatchError> {
    let topic = str_param(params, "topic")?;
    let payload = params
        .get("payload")
        .ok_or_else(|| DispatchError::invalid_params("missing param \"payload\""))?;
    let payload_json =
        serde_json::to_string(payload).map_err(|e| DispatchError::internal(e.to_string()))?;
    let conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    let seq = events::highest_seq(&conn, &state.schema, topic) + 1;
    let created_at = crate::time::Timestamp::now().as_millis();
    events::insert_event(&conn, &state.schema, topic, seq, &payload_json, created_at)
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    events::prune_retention(&conn, &state.schema, topic, state.retention, &[]);
    Ok(json!({ "seq": seq }))
}

fn events_subscribe(state: &HostApiState, params: &Value) -> Result<Value, DispatchError> {
    let topics = params
        .get("topics")
        .and_then(Value::as_array)
        .ok_or_else(|| DispatchError::invalid_params("missing array param \"topics\""))?;
    if topics.len() != 1 {
        return Err(DispatchError::invalid_params(
            "\"topics\" currently supports exactly one topic; per-topic cursors are not implemented yet",
        ));
    }
    let after_seq = params.get("after_seq").and_then(Value::as_u64).unwrap_or(0);

    let conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    let mut out = Vec::new();
    let mut high_seq = after_seq;
    for topic in topics {
        let Some(topic) = topic.as_str() else {
            return Err(DispatchError::invalid_params("\"topics\" must be strings"));
        };
        for (seq, payload_json) in events::scan(
            &conn,
            &state.schema,
            topic,
            SeqBound::After(after_seq),
            Order::Asc,
            None,
        ) {
            high_seq = high_seq.max(seq);
            let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
            out.push(json!({ "topic": topic, "seq": seq, "payload": payload }));
        }
    }
    Ok(json!({ "events": out, "high_seq": high_seq }))
}

fn session_meta_get(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let session_id = str_param(params, "session_id")?;
    let key = str_param(params, "key")?;
    let storage = state
        .storage()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let instances = storage
        .load()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let inst = instances
        .iter()
        .find(|i| i.id == session_id)
        .ok_or_else(|| DispatchError::invalid_params(format!("unknown session {session_id:?}")))?;
    let value = inst
        .plugin_meta
        .get(&ctx.plugin_id)
        .and_then(|slot| slot.get(key))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({ "value": value }))
}

fn session_meta_set(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let session_id = str_param(params, "session_id")?.to_string();
    let key = str_param(params, "key")?.to_string();
    let value = params
        .get("value")
        .cloned()
        .ok_or_else(|| DispatchError::invalid_params("missing param \"value\""))?;
    let plugin_id = ctx.plugin_id.clone();
    let storage = state
        .storage()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let found = storage
        .update(|instances, _groups| {
            let Some(inst) = instances.iter_mut().find(|i| i.id == session_id) else {
                return Ok(false);
            };
            set_in_slot(inst, &plugin_id, &key, value.clone());
            Ok(true)
        })
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    if !found {
        return Err(DispatchError::invalid_params(format!(
            "unknown session {session_id:?}"
        )));
    }
    Ok(json!({ "ok": true }))
}

/// Adopt a session id the declaring plugin captured for one of its rows.
///
/// The write takes the pollers' capture path: peer ownership, excludes and the
/// pin hold. A `launch_id` must name the current launch. It is required while a fork
/// is pending, and by a plugin's own fork once a launch recorded one. A named report, or
/// one for a pending or retained fork parent, answers `active` while a start holds the
/// session. See `docs/plugin-api.md`.
fn session_capture_set(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let session_id = str_param(params, "session_id")?.to_string();
    let captured = str_param(params, "agent_session_id")?;
    if !crate::session::capture::is_valid_session_id(captured) {
        return Err(DispatchError::invalid_params(
            "\"agent_session_id\" is not a session id",
        ));
    }
    let launch_id = optional_str_param(params, "launch_id")?;
    let storage = state
        .storage()
        .map_err(|error| DispatchError::internal(error.to_string()))?;
    let instance = load_row(&storage, &session_id)?;
    capture_set_from(&storage, &ctx.plugin_id, instance, captured, launch_id)
}

fn load_row(
    storage: &crate::session::Storage,
    session_id: &str,
) -> Result<crate::session::Instance, DispatchError> {
    storage
        .load()
        .map_err(|error| DispatchError::internal(error.to_string()))?
        .into_iter()
        .find(|instance| instance.id == session_id)
        .ok_or_else(|| DispatchError::invalid_params(format!("unknown session {session_id:?}")))
}

/// Whether the row still keeps a fork's parent because its child is unconfirmed.
fn retains_fork_parent(row: &crate::session::Instance) -> bool {
    matches!(row.resume_intent, crate::session::ResumeIntent::Default)
        && row.resume_binding.is_some()
}

/// The rest of `session.capture.set`, from the row snapshot it read.
fn capture_set_from(
    storage: &crate::session::Storage,
    plugin_id: &str,
    mut instance: crate::session::Instance,
    captured: &str,
    launch_id: Option<&str>,
) -> Result<Value, DispatchError> {
    let session_id = instance.id.clone();
    if !super::agent_integration::owns_capture(&instance, plugin_id) {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "not_capture_owner",
            "this plugin does not own session-id capture for the session's tool",
        ));
    }
    let agent = instance.declared_agent();
    let host_fork = agent
        .as_ref()
        .and_then(|agent| agent.with_definition(|def| def.fork_host_only))
        .unwrap_or(false);
    // Not an inherited one: that worker may predate `launch_id`.
    let declares_fork = agent.is_some_and(|agent| {
        let launch = agent.contribution().launch.as_ref();
        launch.is_some_and(|launch| launch.fork.is_some())
    });
    let pending_fork = host_fork
        && matches!(
            instance.resume_intent,
            crate::session::ResumeIntent::Fork { .. }
        );
    // A retry keeps the old launch id recorded until it publishes its own.
    let _lifecycle_lock = if pending_fork || launch_id.is_some() || retains_fork_parent(&instance) {
        let lock = storage
            .try_acquire_instance_lifecycle_lock(&session_id)
            .map_err(|error| DispatchError::internal(error.to_string()))?;
        if lock.is_some() {
            instance = load_row(storage, &session_id)?;
        }
        if lock.is_none() || instance.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
        {
            return Ok(json!({ "applied": false, "reason": "active" }));
        }
        lock
    } else {
        None
    };
    // The row's execution, if the report names its launch and this plugin's capture ran it.
    let reported_execution = |row: &crate::session::Instance| {
        row.active_execution
            .as_ref()
            .filter(|a| {
                launch_id == Some(a.launch_id.as_str())
                    && a.capture_plugin.as_deref() == Some(plugin_id)
            })
            .map(|a| a.binding.clone())
    };
    // Judged again on the live row: `expected` does not cover the fallback sandbox launch id.
    let launch_current = |row: &crate::session::Instance| {
        let active = super::agent_integration::active_launch(row);
        // A fork is only spent on a child that can be bound.
        if matches!(row.resume_intent, crate::session::ResumeIntent::Fork { .. })
            && reported_execution(row).is_none()
        {
            return false;
        }
        match launch_id {
            Some(id) => active == Some(id),
            // An unnamed report could be from an earlier attempt, also after the child is adopted.
            None => !(pending_fork || (declares_fork && active.is_some())),
        }
    };
    if !launch_current(&instance) {
        return Ok(json!({ "applied": false, "reason": "stale" }));
    }
    let expected = instance.conversation_state();
    let mut observation =
        crate::session::poller::SessionIdObservation::unguarded(captured.to_string());
    // Stamp the row's current launch:
    // the observation's own launch check would otherwise refuse every row that
    // has an active execution. The transaction CAS against `expected` still
    // covers a relaunch that lands between this read and the write.
    observation.execution = expected.active.clone();
    // A known binding keeps its own scope; a reserved one is qualified by a verified report.
    let held = instance
        .agent_session_binding
        .as_ref()
        .is_some_and(|binding| binding.session_id == captured && binding.is_known());
    if let Some(source) = reported_execution(&instance).filter(|_| !held) {
        observation.scope_to(source);
    }
    let commit = crate::session::persist_session_guarded(
        storage,
        &session_id,
        &observation,
        &expected,
        &launch_current,
    );
    match commit.outcome {
        crate::session::SidWrite::Applied => Ok(json!({ "applied": true })),
        crate::session::SidWrite::PinnedForeign => {
            Ok(json!({ "applied": false, "reason": "pinned" }))
        }
        crate::session::SidWrite::OwnershipConflict => {
            Ok(json!({ "applied": false, "reason": "owned_elsewhere" }))
        }
        crate::session::SidWrite::Skipped => Ok(json!({ "applied": false, "reason": "stale" })),
        crate::session::SidWrite::Failed => Err(DispatchError::internal("capture write failed")),
    }
}

/// `session.capture.exists` needs this manifest `api_version`.
const CAPTURE_EXISTS_API_VERSION: u32 = 75;

/// Report whether the conversation the host minted for a row exists in the provider's store.
///
/// Presence promotes the row's reserved binding so the conversation can be forked and
/// resumed as known. Absence, for an id no report has confirmed that the launch the row last
/// ran minted, once that launch has ended, makes the next launch start that id fresh instead
/// of resuming it. Both need the row to hold that id under a binding of an execution and the
/// `launch_id` it last ran. A report that could interfere with a start or unresolved
/// Structured establishment is refused with `applied = false` and a reason.
fn session_capture_exists(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    use crate::session::{
        CaptureContext, ConversationProvenance, ResumeIntent, Status, UnwrittenPin,
    };

    let session_id = str_param(params, "session_id")?.to_string();
    let sid = str_param(params, "agent_session_id")?.to_string();
    let exists = params
        .get("exists")
        .and_then(Value::as_bool)
        .ok_or_else(|| DispatchError::invalid_params("missing boolean param \"exists\""))?;
    let launch_id = str_param(params, "launch_id")?.to_string();
    if !crate::session::capture::is_valid_session_id(&sid) {
        return Err(DispatchError::invalid_params(
            "\"agent_session_id\" is not a session id",
        ));
    }
    let storage = state
        .storage()
        .map_err(|error| DispatchError::internal(error.to_string()))?;
    let instance = storage
        .load()
        .map_err(|error| DispatchError::internal(error.to_string()))?
        .into_iter()
        .find(|instance| instance.id == session_id)
        .ok_or_else(|| DispatchError::invalid_params(format!("unknown session {session_id:?}")))?;
    // One snapshot answers both checks, so a registry reload cannot split them.
    let declared = instance
        .declared_agent()
        .filter(|agent| agent.owns_capture(&ctx.plugin_id));
    let Some(declared) = declared else {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "not_capture_owner",
            "this plugin does not own session-id capture for the session's tool",
        ));
    };
    if !declared.preassigns_in(instance.is_sandboxed()) {
        return Ok(json!({ "applied": false, "reason": "unbound" }));
    }
    // A start holds this lock while it reloads the row, before it reserves; a write now would
    // be lost to its older copy.
    let Some(_lifecycle_lock) = storage
        .try_acquire_instance_lifecycle_lock(&session_id)
        .map_err(|error| DispatchError::internal(error.to_string()))?
    else {
        return Ok(json!({ "applied": false, "reason": "active" }));
    };
    // The status gate below reads the row under the update, which can differ from this copy, so
    // probe for every absence. The agent session is found by instance id, not the stored title;
    // a paired terminal does not block, an unreadable scan counts as live.
    let live_pane = !exists && crate::session::trash::has_live_agent_pane(&instance);
    let expected = instance.conversation_state();
    let reason = storage
        .update(|instances, _groups| {
            let Some(row) = instances.iter_mut().find(|row| row.id == session_id) else {
                return Ok(Some("stale"));
            };
            if row.has_unresolved_acp_establishment()
                || !expected.matches(row)
                || row.agent_session_id.as_deref() != Some(sid.as_str())
            {
                return Ok(Some("stale"));
            }
            let provenance = row
                .agent_session_binding
                .as_ref()
                .filter(|binding| binding.session_id == sid && binding.execution.is_some())
                .map(|binding| &binding.provenance);
            // Any provenance but Unknown: the minted-launch check below is what guards absence.
            if matches!(provenance, Some(&ConversationProvenance::Unknown) | None) {
                return Ok(Some("unbound"));
            }
            if super::agent_integration::active_launch(row) != Some(launch_id.as_str()) {
                return Ok(Some("stale"));
            }
            // Only the plugin whose capture ran that launch knows what it wrote.
            // Launches recorded before they named that owner ran hook capture with no store.
            let captured = row.active_execution.as_ref().is_some_and(|execution| {
                match execution.capture_plugin.as_deref() {
                    Some(owner) => owner == ctx.plugin_id,
                    None => {
                        matches!(execution.capture, Some(CaptureContext::Hooks(_)))
                            && execution.binding.stores.is_empty()
                            && row
                                .launch_declaration
                                .as_ref()
                                .is_some_and(|launched| launched.plugin == ctx.plugin_id)
                    }
                }
            });
            if !captured {
                return Ok(Some("unbound"));
            }
            if matches!(row.status, Status::Starting)
                || row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
            {
                return Ok(Some("active"));
            }
            if exists {
                if let Some(minted) = row
                    .minted_launch
                    .as_mut()
                    .filter(|minted| minted.session_id == sid)
                {
                    minted.confirmed = true;
                }
                row.unwritten_pin = None;
                if let Some(binding) = row.agent_session_binding.as_mut() {
                    if binding.provenance == ConversationProvenance::Preallocated {
                        binding.provenance = ConversationProvenance::Observed;
                    }
                }
                return Ok(None);
            }
            if live_pane || !matches!(row.status, Status::Stopped | Status::Error) {
                return Ok(Some("active"));
            }
            // Only an unconfirmed id the reporting launch minted can be absent.
            if !row.minted_launch.as_ref().is_some_and(|minted| {
                minted.session_id == sid && minted.launch_id == launch_id && !minted.confirmed
            }) {
                return Ok(Some("stale"));
            }
            if !matches!(row.resume_intent, ResumeIntent::Default) {
                return Ok(Some("pinned"));
            }
            row.unwritten_pin = Some(UnwrittenPin {
                session_id: sid.clone(),
                launch_id: launch_id.clone(),
            });
            Ok(None)
        })
        .map_err(|error| DispatchError::internal(error.to_string()))?;
    Ok(match reason {
        None => json!({ "applied": true }),
        Some(reason) => json!({ "applied": false, "reason": reason }),
    })
}

fn session_meta_cas(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let session_id = str_param(params, "session_id")?.to_string();
    let key = str_param(params, "key")?.to_string();
    let expected = params.get("expected").cloned().unwrap_or(Value::Null);
    let value = params
        .get("value")
        .cloned()
        .ok_or_else(|| DispatchError::invalid_params("missing param \"value\""))?;
    let plugin_id = ctx.plugin_id.clone();
    let storage = state
        .storage()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let outcome = storage
        .update(|instances, _groups| {
            let Some(inst) = instances.iter_mut().find(|i| i.id == session_id) else {
                return Ok(None);
            };
            let current = inst
                .plugin_meta
                .get(&plugin_id)
                .and_then(|slot| slot.get(&key))
                .cloned()
                .unwrap_or(Value::Null);
            if current == expected {
                set_in_slot(inst, &plugin_id, &key, value.clone());
                Ok(Some((true, value.clone())))
            } else {
                Ok(Some((false, current)))
            }
        })
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let (swapped, current) = outcome
        .ok_or_else(|| DispatchError::invalid_params(format!("unknown session {session_id:?}")))?;
    Ok(json!({ "swapped": swapped, "current": current }))
}

#[derive(Default)]
struct SessionListExclude {
    archived: bool,
    snoozed: bool,
    trashed: bool,
}

fn parse_sessions_exclude(params: &Value) -> Result<SessionListExclude, DispatchError> {
    let mut out = SessionListExclude::default();
    let raw = match params.get("exclude") {
        None | Some(Value::Null) => return Ok(out),
        Some(v) => v,
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| DispatchError::invalid_params("param \"exclude\" must be an array"))?;
    for item in arr {
        match item.as_str() {
            Some("archived") => out.archived = true,
            Some("snoozed") => out.snoozed = true,
            Some("trashed") => out.trashed = true,
            Some(other) => {
                return Err(DispatchError::invalid_params(format!(
                    "unknown sessions.list exclude value {other:?}"
                )))
            }
            None => {
                return Err(DispatchError::invalid_params(
                    "\"exclude\" entries must be strings",
                ))
            }
        }
    }
    Ok(out)
}

fn sessions_list(state: &HostApiState, params: &Value) -> Result<Value, DispatchError> {
    let exclude = parse_sessions_exclude(params)?;
    let storage = state
        .storage()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let instances = storage
        .load()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let sessions: Vec<Value> = instances
        .iter()
        .filter(|i| {
            !((exclude.archived && i.is_archived())
                || (exclude.snoozed && i.is_snoozed())
                || (exclude.trashed && i.is_trashed()))
        })
        .map(|i| {
            let mut row = session_summary(i);
            if let Some(error) = state.start_error(&i.id, i.status) {
                row["error"] = json!(error);
            }
            row
        })
        .collect();
    Ok(json!({ "sessions": sessions }))
}

/// Per-session summary shared by `sessions.list` and any plugin event that
/// describes a session, so the two payloads cannot drift.
pub fn session_summary(i: &crate::session::Instance) -> Value {
    let mut row = json!({
        "id": i.id,
        "title": i.title,
        "project_path": i.project_path,
        "tool": i.tool,
        "status": format!("{:?}", i.status),
        "archived": i.is_archived(),
        "snoozed": i.is_snoozed(),
        "trashed": i.is_trashed(),
        "unread": i.is_unread() && crate::session::unread_enabled(),
        "workspace_repos": i
            .all_repos()
            .iter()
            .map(|r| {
                json!({
                    "source_path": r.source_path,
                    "branch": r.branch,
                    "worktree_path": r.worktree_path,
                })
            })
            .collect::<Vec<_>>(),
    });
    if let Some(w) = &i.worktree_info {
        row["worktree"] = json!({
            "branch": w.branch,
            "main_repo_path": w.main_repo_path,
            "managed_by_aoe": w.managed_by_aoe,
        });
    }
    // What `session.capture.exists` checks a report against, for an agent that exited before its
    // extension published either.
    if let Some(sid) = &i.agent_session_id {
        row["agent_session_id"] = json!(sid);
    }
    if let Some(launch_id) = super::agent_integration::active_launch(i) {
        row["launch_id"] = json!(launch_id);
    }
    // The suggestion this Session was started from. `source_url` is what the item
    // pointed at, stamped by the host when it claimed the link, so a provider can
    // recognise its own item and bind the thing the Session is about (a pull
    // request, an issue) without guessing from the checkout's branch.
    if let Some(s) = &i.suggestion {
        let mut origin = json!({ "provider_id": s.provider_id, "id": s.id });
        if let Some(url) = s.source_url.as_deref().filter(|u| !u.is_empty()) {
            origin["source_url"] = json!(url);
        }
        row["suggestion"] = origin;
    }
    row
}

fn config_get(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    use crate::session::config::settings_schema::resolve_plugin_setting;

    let key = str_param(params, "key")?;
    let project_path = optional_str_param(params, "project_path")?;
    let registry = crate::plugin::registry();
    let decl = registry
        .get(&ctx.plugin_id)
        .and_then(|p| p.manifest.settings.iter().find(|s| s.key == key));
    let mut resolved = None;
    let mut revision = state.settings_revision();
    // Retry when a settings write lands mid-load so the value and revision stay paired.
    for _ in 0..8 {
        let rev_before = revision;
        let config =
            crate::session::Config::load().map_err(|e| DispatchError::internal(e.to_string()))?;
        let global = config
            .plugins
            .get(&ctx.plugin_id)
            .and_then(|plugin| plugin.settings.get(key))
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| DispatchError::internal(e.to_string()))?;
        let project = match project_path.filter(|_| decl.is_some_and(|d| d.per_project)) {
            Some(path) => crate::session::projects::find_by_canonical_path_strict(
                &state.profile,
                std::path::Path::new(path),
            )
            .map_err(|e| DispatchError::internal(e.to_string()))?,
            None => None,
        };
        resolved = resolve_plugin_setting(&ctx.plugin_id, key, decl, project.as_ref(), global);
        revision = state.settings_revision();
        if revision == rev_before {
            break;
        }
    }
    let (value, scope) = match resolved {
        Some((value, scope)) => (value, json!(scope.as_str())),
        None => (Value::Null, Value::Null),
    };
    Ok(json!({ "value": value, "scope": scope, "revision": revision }))
}

fn storage_key(params: &Value) -> Result<String, DispatchError> {
    let key = str_param(params, "key")?;
    if key.is_empty() {
        return Err(DispatchError::invalid_params(
            "storage key must be non-empty",
        ));
    }
    if key.len() > STORAGE_MAX_KEY_BYTES {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "storage_quota_exceeded",
            format!("storage key exceeds {STORAGE_MAX_KEY_BYTES} bytes"),
        ));
    }
    Ok(key.to_string())
}

fn storage_value(params: &Value) -> Result<String, DispatchError> {
    let value = params
        .get("value")
        .ok_or_else(|| DispatchError::invalid_params("missing param \"value\""))?;
    let json = serde_json::to_string(value)
        .map_err(|e| DispatchError::invalid_params(format!("value is not serializable: {e}")))?;
    if json.len() > STORAGE_MAX_VALUE_BYTES {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "storage_quota_exceeded",
            format!("storage value exceeds {STORAGE_MAX_VALUE_BYTES} bytes"),
        ));
    }
    Ok(json)
}

fn plugin_storage_get(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let key = storage_key(params)?;
    let conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    let stored: Option<String> = conn
        .query_row(
            "SELECT value_json FROM plugin_storage WHERE plugin_id = ?1 AND key = ?2",
            rusqlite::params![ctx.plugin_id, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let value = decode_stored(stored)?;
    Ok(json!({ "value": value }))
}

fn plugin_storage_set(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let key = storage_key(params)?;
    let value_json = storage_value(params)?;
    let now = crate::time::Timestamp::now().as_millis();
    let conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    enforce_key_quota(&conn, &ctx.plugin_id, &key)?;
    conn.execute(
        "INSERT INTO plugin_storage (plugin_id, key, value_json, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (plugin_id, key) DO UPDATE SET value_json = ?3, updated_at = ?4",
        rusqlite::params![ctx.plugin_id, key, value_json, now],
    )
    .map_err(|e| DispatchError::internal(e.to_string()))?;
    Ok(json!({}))
}

fn plugin_storage_cas(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let key = storage_key(params)?;
    let value_json = storage_value(params)?;
    let expected = params
        .get("expected")
        .cloned()
        .ok_or_else(|| DispatchError::invalid_params("missing param \"expected\""))?;
    let now = crate::time::Timestamp::now().as_millis();
    let mut conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    let tx = conn
        .transaction()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let stored: Option<String> = tx
        .query_row(
            "SELECT value_json FROM plugin_storage WHERE plugin_id = ?1 AND key = ?2",
            rusqlite::params![ctx.plugin_id, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let current = decode_stored(stored)?;
    if current != expected {
        return Ok(json!({ "swapped": false, "current": current }));
    }
    enforce_key_quota_tx(&tx, &ctx.plugin_id, &key)?;
    tx.execute(
        "INSERT INTO plugin_storage (plugin_id, key, value_json, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (plugin_id, key) DO UPDATE SET value_json = ?3, updated_at = ?4",
        rusqlite::params![ctx.plugin_id, key, value_json, now],
    )
    .map_err(|e| DispatchError::internal(e.to_string()))?;
    let new_value: Value =
        serde_json::from_str(&value_json).map_err(|e| DispatchError::internal(e.to_string()))?;
    tx.commit()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    Ok(json!({ "swapped": true, "current": new_value }))
}

fn plugin_storage_remove(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let key = storage_key(params)?;
    let conn = state.events.lock().unwrap_or_else(|p| p.into_inner());
    let removed = conn
        .execute(
            "DELETE FROM plugin_storage WHERE plugin_id = ?1 AND key = ?2",
            rusqlite::params![ctx.plugin_id, key],
        )
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    Ok(json!({ "removed": removed > 0 }))
}

fn decode_stored(stored: Option<String>) -> Result<Value, DispatchError> {
    match stored {
        Some(json) => {
            serde_json::from_str(&json).map_err(|e| DispatchError::internal(e.to_string()))
        }
        None => Ok(Value::Null),
    }
}

fn enforce_key_quota(conn: &Connection, plugin_id: &str, key: &str) -> Result<(), DispatchError> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM plugin_storage WHERE plugin_id = ?1 AND key = ?2",
            rusqlite::params![plugin_id, key],
            |_| Ok(()),
        )
        .optional()
        .map_err(|e| DispatchError::internal(e.to_string()))?
        .is_some();
    if exists {
        return Ok(());
    }
    let count: usize = conn
        .query_row(
            "SELECT COUNT(*) FROM plugin_storage WHERE plugin_id = ?1",
            rusqlite::params![plugin_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| DispatchError::internal(e.to_string()))? as usize;
    if count >= STORAGE_MAX_KEYS {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "storage_quota_exceeded",
            format!("plugin storage is limited to {STORAGE_MAX_KEYS} keys"),
        ));
    }
    Ok(())
}

fn enforce_key_quota_tx(
    tx: &rusqlite::Transaction<'_>,
    plugin_id: &str,
    key: &str,
) -> Result<(), DispatchError> {
    enforce_key_quota(tx, plugin_id, key)
}

fn parse_ui_slot(params: &Value) -> Result<UiSlot, DispatchError> {
    let raw = params
        .get("slot")
        .ok_or_else(|| DispatchError::invalid_params("missing string param \"slot\""))?;
    serde_json::from_value::<UiSlot>(raw.clone())
        .map_err(|_| DispatchError::invalid_params(format!("unknown ui slot {raw}")))
}

fn ui_dispatch_error(e: UiError) -> DispatchError {
    match e {
        UiError::BadRequest(message) => DispatchError::invalid_params(message),
        UiError::QuotaExceeded => DispatchError {
            code: codes::FORBIDDEN,
            message: "plugin UI-state quota exceeded".into(),
            data: None,
        },
        UiError::StaleWorker => DispatchError {
            code: codes::FORBIDDEN,
            message: "worker generation is no longer active".into(),
            data: None,
        },
    }
}

fn require_declared_slot(
    ctx: &PluginRpcContext,
    slot: UiSlot,
    id: &str,
) -> Result<(), DispatchError> {
    if ctx.ui_contributions.contains(&(slot, id.to_string())) {
        Ok(())
    } else {
        Err(DispatchError {
            code: codes::FORBIDDEN,
            message: format!(
                "plugin {} did not declare ui slot {slot:?} with id {id:?}",
                ctx.plugin_id
            ),
            data: None,
        })
    }
}

fn ui_state_set(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let slot = parse_ui_slot(params)?;
    let id = str_param(params, "id")?;
    require_declared_slot(ctx, slot, id)?;
    let session_id = optional_str_param(params, "session_id")?;
    let payload = params
        .get("payload")
        .ok_or_else(|| DispatchError::invalid_params("missing param \"payload\""))?;
    if slot == UiSlot::ComposerAction && payload.get("draft_operation").is_some() {
        ctx.require(CAP_COMPOSER_WRITE)?;
    }
    state
        .ui
        .set(
            &ctx.plugin_id,
            ctx.ui_generation,
            slot,
            id,
            session_id,
            payload,
        )
        .map_err(ui_dispatch_error)?;
    Ok(json!({ "ok": true }))
}

fn ui_state_remove(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let slot = parse_ui_slot(params)?;
    let id = str_param(params, "id")?;
    require_declared_slot(ctx, slot, id)?;
    let session_id = optional_str_param(params, "session_id")?;
    state
        .ui
        .remove(&ctx.plugin_id, ctx.ui_generation, slot, id, session_id)
        .map_err(ui_dispatch_error)?;
    Ok(json!({ "ok": true }))
}

fn ui_notify(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let title = str_param(params, "title")?.to_string();
    let body = optional_str_param(params, "body")?.map(str::to_string);
    let session_id = optional_str_param(params, "session_id")?.map(str::to_string);
    let tone = match params.get("tone") {
        None => Tone::Info,
        Some(v) => serde_json::from_value::<Tone>(v.clone())
            .map_err(|_| DispatchError::invalid_params(format!("unknown tone {v}")))?,
    };
    let toast = match params.get("toast") {
        None | Some(Value::Null) => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| DispatchError::invalid_params("toast must be a boolean"))?,
    };
    let link = notify_link_path(ctx, params.get("link"))?;
    let push = match params.get("push") {
        None | Some(Value::Null) => None,
        Some(push) => {
            let tag = push_tag(Some(push))?.expect("a push object has a tag");
            let response = push_response(push)?;
            let target = match (&link, &session_id) {
                (Some(path), _) => PushTarget::Page(path.clone()),
                (None, Some(id)) => PushTarget::Session(id.clone()),
                (None, None) => PushTarget::Dashboard,
            };
            Some(PhonePush {
                toast,
                session_id: session_id.clone(),
                actions: response.actions,
                reply: response.reply,
                ..PhonePush::new(&ctx.plugin_id, tag, &title, body.as_deref(), target)
            })
        }
    };
    let mut reply = if toast {
        let seq = state
            .ui
            .notify(
                &ctx.plugin_id,
                tone,
                title,
                body,
                session_id,
                link.map(NotifyTarget::Link),
            )
            .map_err(ui_dispatch_error)?;
        json!({ "seq": seq })
    } else if push.is_some() {
        check_notification_text(&title, body.as_deref()).map_err(ui_dispatch_error)?;
        json!({})
    } else {
        return Err(DispatchError::invalid_params(
            "toast = false needs a push, or the message reaches nobody",
        ));
    };
    if let Some(push) = push {
        // This call may have outlived its worker, which must not reach a phone any more.
        if !state.ui.is_current(&ctx.plugin_id, ctx.ui_generation) {
            return Err(ui_dispatch_error(UiError::StaleWorker));
        }
        let queued = state.phone_pushes.request(push);
        reply["push"] = json!(if queued { "queued" } else { "rate_limited" });
    }
    Ok(reply)
}

fn ui_notify_clear(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let push_param = params
        .get("push")
        .ok_or_else(|| DispatchError::invalid_params("missing param \"push\""))?;
    let tag = push_tag(Some(push_param))?
        .ok_or_else(|| DispatchError::invalid_params("missing push tag"))?;
    let session_id = optional_str_param(params, "session_id")?.map(str::to_string);
    let target = match &session_id {
        Some(id) => PushTarget::Session(id.clone()),
        None => PushTarget::Dashboard,
    };
    let phone_push = PhonePush {
        clear: true,
        toast: false,
        session_id: session_id.clone(),
        ..PhonePush::new(&ctx.plugin_id, tag, "", None, target)
    };
    if !state.ui.is_current(&ctx.plugin_id, ctx.ui_generation) {
        return Err(ui_dispatch_error(UiError::StaleWorker));
    }
    let queued = state.phone_pushes.request(phone_push);
    Ok(json!({ "push": if queued { "queued" } else { "rate_limited" } }))
}

/// The `tag` of a notification's `push` `{ tag }`: what the notification is about.
fn push_tag(push: Option<&Value>) -> Result<Option<&str>, DispatchError> {
    let push = match push {
        None | Some(Value::Null) => return Ok(None),
        Some(push) => push,
    };
    if !push.is_object() {
        return Err(DispatchError::invalid_params("push must be an object"));
    }
    let tag = str_param(push, "tag")?;
    if !aoe_plugin_api::deep_link_value_ok(tag) {
        return Err(DispatchError::invalid_params(
            "push tag must be 1 to 128 characters of letters, digits, - _ . ~",
        ));
    }
    Ok(Some(tag))
}

/// The id of the text-input action a notification offers, reserved from `push.actions`.
const PUSH_REPLY_ACTION: &str = "reply";
const MAX_PUSH_ACTIONS: usize = 4;
const MAX_PUSH_ACTION_TITLE_CHARS: usize = 32;
const MAX_PUSH_PLACEHOLDER_CHARS: usize = 64;

#[derive(Default)]
struct PushResponse {
    actions: Vec<PushActionSpec>,
    reply: Option<PushReplySpec>,
}

/// A short single-line label for a notification button or text field.
fn push_label(text: &str, field: &str, max: usize) -> Result<String, DispatchError> {
    if text.chars().any(|c| c.is_control()) {
        return Err(DispatchError::invalid_params(format!(
            "{field} must not contain control characters"
        )));
    }
    let label = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() || label.chars().count() > max {
        return Err(DispatchError::invalid_params(format!(
            "{field} must be 1 to {max} characters"
        )));
    }
    Ok(label)
}

/// The response choices and text input of a notification's `push` object.
fn push_response(push: &Value) -> Result<PushResponse, DispatchError> {
    let mut response = PushResponse::default();
    if let Some(actions) = push.get("actions") {
        let list = actions
            .as_array()
            .ok_or_else(|| DispatchError::invalid_params("push.actions must be a list"))?;
        if list.len() > MAX_PUSH_ACTIONS {
            return Err(DispatchError::invalid_params(format!(
                "push.actions allows at most {MAX_PUSH_ACTIONS} choices"
            )));
        }
        for (i, item) in list.iter().enumerate() {
            if !item.is_object() {
                return Err(DispatchError::invalid_params(format!(
                    "push.actions[{i}] must be an object"
                )));
            }
            let action = str_param(item, "action")?;
            if action.is_empty()
                || action.chars().count() > 32
                || !action
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                return Err(DispatchError::invalid_params(format!(
                    "push.actions[{i}].action must be 1 to 32 characters of letters, digits, - _"
                )));
            }
            if action == PUSH_REPLY_ACTION {
                return Err(DispatchError::invalid_params(format!(
                    "push.actions[{i}].action \"{PUSH_REPLY_ACTION}\" is reserved for the text input"
                )));
            }
            if response.actions.iter().any(|a| a.action == action) {
                return Err(DispatchError::invalid_params(format!(
                    "push.actions[{i}].action {action:?} is used twice"
                )));
            }
            let title = push_label(
                str_param(item, "title")?,
                &format!("push.actions[{i}].title"),
                MAX_PUSH_ACTION_TITLE_CHARS,
            )?;
            if response.actions.iter().any(|a| a.title == title) {
                return Err(DispatchError::invalid_params(format!(
                    "push.actions[{i}].title {title:?} is used twice"
                )));
            }
            response.actions.push(PushActionSpec {
                action: action.to_string(),
                title,
            });
        }
    }
    if let Some(reply) = push.get("reply") {
        if !reply.is_object() {
            return Err(DispatchError::invalid_params(
                "push.reply must be an object",
            ));
        }
        let title = match reply.get("title") {
            None | Some(Value::Null) => "Reply".to_string(),
            Some(_) => push_label(
                optional_str_param(reply, "title")?.unwrap_or_default(),
                "push.reply.title",
                MAX_PUSH_ACTION_TITLE_CHARS,
            )?,
        };
        if response.actions.iter().any(|a| a.title == title) {
            return Err(DispatchError::invalid_params(format!(
                "push.reply.title {title:?} is used twice"
            )));
        }
        let placeholder = match reply.get("placeholder") {
            None | Some(Value::Null) => "Write a reply".to_string(),
            Some(_) => push_label(
                optional_str_param(reply, "placeholder")?.unwrap_or_default(),
                "push.reply.placeholder",
                MAX_PUSH_PLACEHOLDER_CHARS,
            )?,
        };
        response.reply = Some(PushReplySpec { title, placeholder });
    }
    if response.actions.len() + usize::from(response.reply.is_some()) > MAX_PUSH_ACTIONS {
        return Err(DispatchError::invalid_params(format!(
            "push allows at most {MAX_PUSH_ACTIONS} choices and a text input together"
        )));
    }
    Ok(response)
}

/// The dashboard path for a notification `link` `{ page, value }`: an opted-in page of the plugin.
fn notify_link_path(
    ctx: &PluginRpcContext,
    link: Option<&Value>,
) -> Result<Option<String>, DispatchError> {
    let link = match link {
        None | Some(Value::Null) => return Ok(None),
        Some(link) => link,
    };
    let page = str_param(link, "page")?;
    let value = str_param(link, "value")?;
    if !ctx.deep_link_pages.contains(page) {
        return Err(DispatchError::invalid_params(format!(
            "link page {page:?} is not a page of this plugin with deep_link = true"
        )));
    }
    if !aoe_plugin_api::deep_link_value_ok(value) {
        return Err(DispatchError::invalid_params(
            "link value must be 1 to 128 characters of letters, digits, - _ . ~",
        ));
    }
    Ok(Some(format!(
        "/plugins/{}/{page}?link={value}",
        ctx.plugin_id
    )))
}

fn ui_open_url(
    state: &HostApiState,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let url = str_param(params, "url")?.to_string();
    let session_id = optional_str_param(params, "session_id")?.map(str::to_string);
    let title = optional_str_param(params, "title")?
        .map(str::to_string)
        .unwrap_or_else(|| "Open link".to_string());
    let seq = state
        .ui
        .notify(
            &ctx.plugin_id,
            Tone::Info,
            title,
            None,
            session_id,
            Some(NotifyTarget::Href(url)),
        )
        .map_err(ui_dispatch_error)?;
    Ok(json!({ "seq": seq }))
}

fn set_in_slot(inst: &mut crate::session::Instance, plugin_id: &str, key: &str, value: Value) {
    let slot = inst
        .plugin_meta
        .entry(plugin_id.to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(serde_json::Map::new());
    }
    if let Some(map) = slot.as_object_mut() {
        map.insert(key.to_string(), value);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn ctx(caps: &[&str]) -> PluginRpcContext {
        PluginRpcContext {
            plugin_id: "acme.worker".to_string(),
            granted_capabilities: caps.iter().map(|c| c.to_string()).collect(),
            ui_contributions: HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        }
    }

    pub(crate) fn state(dir: &std::path::Path) -> HostApiState {
        HostApiState::open(&dir.join("plugin_events.db"), "default", 100).unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn projects_list_merges_profile_projects_over_global() {
        use crate::session::projects::{add, Project, ProjectScope};
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        let put = |scope, name: &str, path: &str| {
            add("work", scope, Project::new(name, path, scope), true).unwrap();
        };
        put(ProjectScope::Global, "shared", "/tmp/project-shared");
        put(ProjectScope::Global, "only-global", "/tmp/project-global");
        put(ProjectScope::Profile, "renamed", "/tmp/project-shared");
        put(ProjectScope::Profile, "only-work", "/tmp/project-work");
        let tmp = tempfile::tempdir().unwrap();
        let state = HostApiState::open(&tmp.path().join("plugin_events.db"), "work", 100).unwrap();
        let result = dispatch(
            &state,
            &ctx(&[CAP_SESSION_READ]),
            "projects.list",
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            result,
            json!({ "projects": [
                { "name": "renamed", "path": "/tmp/project-shared" },
                { "name": "only-global", "path": "/tmp/project-global" },
                { "name": "only-work", "path": "/tmp/project-work" },
            ] })
        );
    }

    #[test]
    fn a_refresh_counts_until_reported_or_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        state.mark_refreshing("a");
        state.mark_refreshing("b");
        state.clear_refreshing("a");
        assert_eq!(
            state.refreshing_providers(),
            HashSet::from(["b".to_string()])
        );
        let later = Instant::now() + REFRESH_TTL + Duration::from_secs(1);
        assert!(
            state.refreshing_providers_at(later).is_empty(),
            "a silent worker expires"
        );
    }

    fn provider_ctx(generation: u64) -> PluginRpcContext {
        PluginRpcContext {
            ui_generation: generation,
            suggestions_spec: crate::plugin::registry()
                .get("acme.gh")
                .and_then(|p| p.manifest.suggestions.clone()),
            ..ctx_for("acme.gh", &[CAP_WORKER])
        }
    }

    fn assigned_item() -> Value {
        json!({ "items": [{
            "id": "a", "title": "Fix it", "reason": "assigned",
            "source_url": "https://example.com/1", "source_ref": "acme/web#1",
            "preview": "body", "criterion": "assigned",
            "variables": { "number": "1" },
            "draft": { "title": "Fix", "prompt": "Fix #{number}" },
        }]})
    }

    #[test]
    #[serial_test::serial]
    fn a_worker_launched_under_an_older_spec_cannot_publish_or_report() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::suggestions::test_support::register_provider();
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let generation = state.begin_ui_generation("acme.gh");
        let worker = provider_ctx(generation);
        let accepted = dispatch(&state, &worker, "suggestions.set", &assigned_item()).unwrap();
        assert_eq!(accepted["accepted"], 1);

        // The installed manifest gains a source while the old worker keeps running.
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.gh");
        let manifest = std::fs::read_to_string(dir.join("aoe-plugin.toml")).unwrap();
        let changed = format!(
            "{manifest}\n[[suggestions.sources]]\ncriterion = \"mentioned\"\nlabel = \"Mentioned\"\n"
        );
        std::fs::write(dir.join("aoe-plugin.toml"), &changed).unwrap();
        crate::session::update_config(|config| {
            let plugin = config.plugins.get_mut("acme.gh").unwrap();
            plugin.grant.as_mut().unwrap().manifest_hash =
                aoe_plugin_api::PluginManifest::hash_bytes(changed.as_bytes());
        })
        .unwrap();
        crate::plugin::reload_registry();

        for (method, params) in [
            ("suggestions.set", assigned_item()),
            ("suggestions.error", json!({ "message": "late" })),
            ("suggestions.checks.set", json!({ "checks": [] })),
            ("suggestions.sources", json!({})),
        ] {
            let err = dispatch(&state, &worker, method, &params).unwrap_err();
            assert_eq!(err.code, codes::FAILED_PRECONDITION, "{method}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_error_report_ends_the_refresh() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::suggestions::test_support::register_provider();
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let worker = provider_ctx(state.begin_ui_generation("acme.gh"));
        state.mark_refreshing("acme.gh");
        assert!(state.refreshing_providers().contains("acme.gh"));
        dispatch(
            &state,
            &worker,
            "suggestions.error",
            &json!({ "message": "rate limited" }),
        )
        .unwrap();
        assert!(state.refreshing_providers().is_empty());
        let providers = crate::plugin::suggestions::providers();
        let snapshot = state
            .with_suggestions_db(|conn, profile| {
                crate::plugin::suggestions::snapshot(conn, profile, &providers)
            })
            .unwrap();
        assert_eq!(snapshot["providers"][0]["error"], "rate limited");
    }

    #[test]
    fn ungranted_capability_is_forbidden() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let err = dispatch(
            &state,
            &ctx(&[]),
            "events.publish",
            &json!({"topic": "t", "payload": {}}),
        )
        .unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);

        let err = dispatch(
            &state,
            &ctx(&[CAP_SESSION_READ]),
            "session.meta.set",
            &json!({"session_id": "s", "key": "k", "value": 1}),
        )
        .unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
    }

    #[test]
    fn suggestions_and_projects_rpcs_are_capability_gated() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        for (method, caps) in [
            ("suggestions.set", &[][..]),
            ("suggestions.error", &[][..]),
            ("suggestions.checks.set", &[][..]),
            ("suggestions.sources", &[CAP_SESSION_READ][..]),
            ("projects.list", &[CAP_WORKER][..]),
        ] {
            let err = dispatch(&state, &ctx(caps), method, &json!({"items": []})).unwrap_err();
            assert_eq!(err.code, codes::FORBIDDEN, "{method}");
        }
        // A worker whose manifest declares no [suggestions] is refused too.
        for method in ["suggestions.sources", "suggestions.checks.set"] {
            let err = dispatch(&state, &ctx(&[CAP_WORKER]), method, &json!({})).unwrap_err();
            assert!(
                err.message.contains("did not declare suggestions"),
                "{method}"
            );
        }
    }

    #[test]
    fn a_retired_worker_generation_cannot_write_suggestions() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let worker = |generation| PluginRpcContext {
            ui_generation: generation,
            suggestions_spec: None,
            ..ctx_for("acme.worker", &[CAP_WORKER])
        };
        let write = |ctx: &PluginRpcContext| {
            state.with_suggestions_db_as(ctx, |conn, profile| {
                conn.execute(
                    "INSERT INTO suggestion_providers (profile, provider_id, updated_at)
                     VALUES (?1, 'acme.worker', 1)
                     ON CONFLICT (profile, provider_id) DO NOTHING",
                    [profile],
                )
                .map(|_| ())
                .map_err(|e| DispatchError::internal(e.to_string()))
            })
        };
        let published = || {
            state.with_suggestions_db(|conn, _| {
                conn.query_row("SELECT COUNT(*) FROM suggestion_providers", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
            })
        };

        // Restart: the old worker's RPC runs after the new generation began.
        let old = state.begin_ui_generation("acme.worker");
        let new = state.begin_ui_generation("acme.worker");
        let err = write(&worker(old)).unwrap_err();
        assert_eq!(err.code, codes::FAILED_PRECONDITION);
        assert_eq!(published(), 0, "a stale write must not touch the store");
        write(&worker(new)).unwrap();
        assert_eq!(published(), 1);

        // Uninstall, then reinstall with the same spec: the stopped worker's
        // late RPC cannot recreate what the host cleared, and the reinstalled
        // worker owns a fresh generation.
        state.clear_ui("acme.worker", new);
        state.with_suggestions_db(|conn, _| {
            crate::plugin::suggestions::forget_publication(conn, "acme.worker").unwrap()
        });
        assert!(write(&worker(new)).is_err());
        assert_eq!(published(), 0);
        let reinstalled = state.begin_ui_generation("acme.worker");
        assert!(write(&worker(new)).is_err(), "the retired id stays retired");
        write(&worker(reinstalled)).unwrap();
        assert_eq!(published(), 1);
    }

    fn ctx_for(plugin_id: &str, caps: &[&str]) -> PluginRpcContext {
        PluginRpcContext {
            plugin_id: plugin_id.to_string(),
            granted_capabilities: caps.iter().map(|c| c.to_string()).collect(),
            ui_contributions: HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        }
    }

    #[test]
    fn plugin_storage_roundtrip_namespace_persistence_and_cas() {
        let tmp = tempfile::tempdir().unwrap();
        let cron = ctx_for("cron", &[CAP_WORKER]);
        let other = ctx_for("other", &[CAP_WORKER]);
        let key = || json!({"key": "watermark"});
        {
            let state = state(tmp.path());
            let get = |c| dispatch(&state, c, "plugin.storage.get", &key()).unwrap();
            assert_eq!(get(&cron), json!({ "value": Value::Null }));

            dispatch(
                &state,
                &cron,
                "plugin.storage.set",
                &json!({"key": "watermark", "value": {"seq": 7}}),
            )
            .unwrap();
            assert_eq!(get(&cron), json!({ "value": {"seq": 7} }));
            assert_eq!(
                get(&other),
                json!({ "value": Value::Null }),
                "storage is namespaced per plugin"
            );

            let removed = dispatch(&state, &cron, "plugin.storage.remove", &key()).unwrap();
            assert_eq!(removed, json!({ "removed": true }));
            dispatch(
                &state,
                &cron,
                "plugin.storage.set",
                &json!({"key": "watermark", "value": "kept"}),
            )
            .unwrap();
        }
        let state = state(tmp.path());
        let got = dispatch(&state, &cron, "plugin.storage.get", &key()).unwrap();
        assert_eq!(got, json!({ "value": "kept" }), "storage survives a reopen");

        let cas = |params: Value| dispatch(&state, &cron, "plugin.storage.cas", &params);
        let cases = [
            (json!({"key": "k", "expected": null, "value": 1}), true, 1),
            (json!({"key": "k", "expected": 99, "value": 2}), false, 1),
            (json!({"key": "k", "expected": 1, "value": 2}), true, 2),
        ];
        for (params, swapped, current) in cases {
            assert_eq!(
                cas(params.clone()).unwrap(),
                json!({ "swapped": swapped, "current": current }),
                "{params}"
            );
        }
        let err = cas(json!({"key": "k", "value": 3})).unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS, "expected is required");
    }

    #[test]
    fn plugin_storage_enforces_quotas() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let c = ctx(&[CAP_WORKER]);
        let set = |key: String, value: Value| {
            dispatch(
                &state,
                &c,
                "plugin.storage.set",
                &json!({"key": key, "value": value}),
            )
        };

        let big = "x".repeat(STORAGE_MAX_VALUE_BYTES + 1);
        let err = set("k".into(), json!(big)).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
        assert_eq!(err.data.as_ref().unwrap()["kind"], "storage_quota_exceeded");

        for i in 0..STORAGE_MAX_KEYS {
            set(format!("k{i}"), json!(i)).unwrap();
        }
        let err = set("overflow".into(), json!(1)).unwrap_err();
        assert_eq!(err.data.as_ref().unwrap()["kind"], "storage_quota_exceeded");
        set("k0".into(), json!("updated"))
            .expect("an existing key may still be rewritten at the key cap");
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        for method in [
            "no.such",
            "config.read",
            "config.write",
            "mcp.list",
            "mcp.resolve",
            "mcp.add",
            "mcp.edit",
            "mcp.delete",
            "mcp.keep",
            "mcp.drop",
            "mcp.resolve-conflict",
            "fs.read",
            "fs.write",
            "skills.list",
            "skills.read",
            "skills.create",
            "skills.edit",
            "skills.delete",
            "skills.adopt",
            "skills.propagate",
        ] {
            let err = dispatch(&state, &ctx(&[CAP_WORKER]), method, &json!({})).unwrap_err();
            assert_eq!(err.code, codes::METHOD_NOT_FOUND, "{method}");
        }
    }

    #[test]
    fn events_publish_then_subscribe_replays_after_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let c = ctx(&[CAP_WORKER]);
        for n in 1..=3 {
            dispatch(
                &state,
                &c,
                "events.publish",
                &json!({"topic": "build", "payload": {"n": n}}),
            )
            .unwrap();
        }
        let got = dispatch(
            &state,
            &c,
            "events.subscribe",
            &json!({"topics": ["build"], "after_seq": 1}),
        )
        .unwrap();
        let events = got["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"], json!(2));
        assert_eq!(events[0]["payload"]["n"], json!(2));
        assert_eq!(got["high_seq"], json!(3));
    }

    #[test]
    #[serial_test::serial]
    fn session_meta_is_namespaced_and_sessions_list_honors_dormancy() {
        use crate::session::{Instance, Storage};

        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let now = crate::time::Timestamp::now();
        let hour = crate::time::Duration::hours(1);

        let mut rows = Vec::new();
        let mut seed = |title: &str, f: &dyn Fn(&mut Instance)| {
            let mut inst = Instance::new(title, "/tmp/plugin-host-test");
            f(&mut inst);
            let id = inst.id.clone();
            rows.push(inst);
            id
        };
        let active_id = seed("active", &|_| {});
        let archived_id = seed("archived", &|i| i.archived_at = Some(now));
        let snoozed_id = seed("future-snooze", &|i| i.snoozed_until = Some(now + hour));
        let woken_id = seed("past-snooze", &|i| i.snoozed_until = Some(now - hour));
        let trashed_id = seed("trashed", &|i| i.trashed_at = Some(now));
        let failed_id = seed("failed", &|i| i.status = crate::session::Status::Error);
        let multi_id = seed("multi", &|i| {
            let repo = |name: &str| crate::session::WorkspaceRepo {
                name: name.into(),
                source_path: format!("/src/{name}"),
                branch: "feat/x".into(),
                worktree_path: format!("/ws/{name}"),
                main_repo_path: format!("/src/{name}"),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            };
            i.workspace_info = Some(crate::session::WorkspaceInfo {
                branch: "feat/x".into(),
                workspace_dir: "/ws".into(),
                repos: vec![repo("api"), repo("web")],
                created_at: now,
                cleanup_on_delete: true,
            });
            i.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feat/x".into(),
                main_repo_path: "/src/api".into(),
                managed_by_aoe: true,
                created_at: now,
                base_branch: None,
            });
        });

        let storage = Storage::new_unwatched("default").unwrap();
        storage
            .update(|instances, _groups| {
                instances.extend(rows.clone());
                Ok(())
            })
            .unwrap();

        let mut state =
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap();
        let start_errors = std::sync::Arc::new(crate::acp::control_cache::ControlStateCache::new());
        for id in [&failed_id, &active_id] {
            start_errors.record_start_error(id, &crate::acp::Event::startup_error("boom"));
        }
        state.start_errors = Some(start_errors);
        let writer = ctx(&[CAP_SESSION_READ, CAP_SESSION_WRITE]);
        let meta = |c: &PluginRpcContext, method: &str, extra: Value| {
            let mut params = json!({"session_id": active_id, "key": "k"});
            for (k, v) in extra.as_object().expect("object").clone() {
                params[k] = v;
            }
            dispatch(&state, c, method, &params).unwrap()
        };
        meta(&writer, "session.meta.set", json!({ "value": 42 }));
        assert_eq!(
            meta(&writer, "session.meta.get", json!({}))["value"],
            json!(42)
        );
        let lose = meta(
            &writer,
            "session.meta.cas",
            json!({"expected": 0, "value": 99}),
        );
        assert_eq!(
            (&lose["swapped"], &lose["current"]),
            (&json!(false), &json!(42))
        );
        let win = meta(
            &writer,
            "session.meta.cas",
            json!({"expected": 42, "value": 99}),
        );
        assert_eq!(win["swapped"], json!(true));
        assert_eq!(
            meta(
                &ctx_for("other.plugin", &[CAP_SESSION_READ]),
                "session.meta.get",
                json!({})
            )["value"],
            json!(null),
            "session meta is namespaced per plugin"
        );

        let reader = ctx(&[CAP_SESSION_READ]);
        let list = |params: Value| dispatch(&state, &reader, "sessions.list", &params).unwrap();
        let ids = |v: &Value| -> Vec<String> {
            v["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["id"].as_str().unwrap().to_string())
                .collect()
        };
        let entry = |v: &Value, id: &str| {
            v["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == json!(id))
                .unwrap()
                .clone()
        };

        let all = list(json!({}));
        let all_ids = ids(&all);
        for (label, id, archived, snoozed) in [
            ("active", &active_id, false, false),
            ("archived", &archived_id, true, false),
            ("snoozed", &snoozed_id, false, true),
            ("woken", &woken_id, false, false),
        ] {
            assert!(all_ids.contains(id), "no-exclude list missing {label}");
            let row = entry(&all, id);
            assert_eq!(row["archived"], json!(archived), "{label}");
            assert_eq!(row["snoozed"], json!(snoozed), "{label}");
        }
        assert!(all_ids.contains(&trashed_id));
        let trashed = entry(&all, &trashed_id);
        assert_eq!(trashed["trashed"], json!(true));
        assert_eq!(trashed["archived"], json!(false));
        assert_eq!(entry(&all, &active_id)["trashed"], json!(false));

        let plain = entry(&all, &active_id);
        assert!(plain.get("error").is_none(), "only an Error row has one");
        assert_eq!(
            entry(&all, &failed_id)["error"],
            json!({ "kind": "startup_failed", "message": "boom" })
        );
        assert_eq!(plain["unread"], json!(false));
        assert_eq!(plain["workspace_repos"], json!([]));
        assert!(plain.get("worktree").is_none());
        let multi = entry(&all, &multi_id);
        assert_eq!(
            multi["workspace_repos"],
            json!([
                {"source_path": "/src/api", "branch": "feat/x", "worktree_path": "/ws/api"},
                {"source_path": "/src/web", "branch": "feat/x", "worktree_path": "/ws/web"},
            ])
        );
        assert_eq!(
            multi["worktree"],
            json!({"branch": "feat/x", "main_repo_path": "/src/api", "managed_by_aoe": true})
        );

        let no_trash = list(json!({ "exclude": ["trashed"] }));
        let no_trash_ids = ids(&no_trash);
        assert!(!no_trash_ids.contains(&trashed_id));
        assert!(no_trash_ids.contains(&archived_id));
        assert!(no_trash_ids.contains(&active_id));
        assert_eq!(
            entry(&no_trash, &archived_id)["archived"],
            json!(true),
            "an excluded bucket must not flatten the flags of what survives"
        );

        let no_archived = ids(&list(json!({ "exclude": ["archived"] })));
        assert!(!no_archived.contains(&archived_id));
        assert!(no_archived.contains(&trashed_id));

        let live = ids(&list(
            json!({ "exclude": ["archived", "snoozed", "trashed"] }),
        ));
        assert!(live.contains(&active_id));
        assert!(live.contains(&woken_id), "an expired snooze is live again");
        for id in [&archived_id, &snoozed_id, &trashed_id] {
            assert!(!live.contains(id), "dormant {id} should be excluded");
        }

        for bad in [
            json!({ "exclude": "trashed" }),
            json!({ "exclude": ["deleted"] }),
            json!({ "exclude": [1] }),
        ] {
            let err = dispatch(&state, &reader, "sessions.list", &bad).unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
        }

        storage
            .update(|instances, _groups| {
                instances.retain(|i| !rows.iter().any(|seeded| seeded.id == i.id));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn config_get_scopes_to_caller_and_requires_worker() {
        use crate::session::{update_config, PluginConfig};

        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());

        update_config(|config| {
            let mut plugin = PluginConfig::default();
            plugin
                .settings
                .insert("poll_interval_ms".to_string(), toml::Value::Integer(5000));
            config.plugins.insert("acme.worker".to_string(), plugin);
        })
        .unwrap();

        let state = state(tmp.path());
        let get = |c: &PluginRpcContext, key: &str| {
            dispatch(&state, c, "config.get", &json!({ "key": key }))
        };

        let worker = ctx(&[CAP_WORKER]);
        assert_eq!(
            get(&worker, "poll_interval_ms").unwrap()["value"],
            json!(5000)
        );
        assert_eq!(get(&worker, "nope").unwrap()["value"], json!(null));

        let other = PluginRpcContext {
            plugin_id: "other.plugin".to_string(),
            granted_capabilities: vec![CAP_WORKER.to_string()],
            ui_contributions: HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        };
        assert_eq!(
            get(&other, "poll_interval_ms").unwrap()["value"],
            json!(null),
            "settings are scoped to the calling plugin"
        );

        let err = get(&ctx(&[CAP_SESSION_READ]), "poll_interval_ms").unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
    }

    fn ui_ctx(state: &HostApiState, caps: &[&str], slot: UiSlot, id: &str) -> PluginRpcContext {
        let mut contributions = HashSet::new();
        contributions.insert((slot, id.to_string()));
        PluginRpcContext {
            plugin_id: "acme.worker".to_string(),
            granted_capabilities: caps.iter().map(|c| c.to_string()).collect(),
            ui_contributions: contributions,
            deep_link_pages: Default::default(),
            ui_generation: state.begin_ui_generation("acme.worker"),
            suggestions_spec: None,
        }
    }

    #[test]
    fn ui_state_set_gates_slot_capability_and_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let set =
            |c: &PluginRpcContext, params: Value| dispatch(&state, c, "ui.state.set", &params);
        let c = ui_ctx(&state, &[CAP_WORKER], UiSlot::StatusBar, "main");

        let rejected = [
            (
                "slot the plugin did not declare",
                json!({"slot": "row-badge", "id": "main", "session_id": "s1", "payload": {"text": "x"}}),
                codes::FORBIDDEN,
            ),
            (
                "slot the host does not know",
                json!({"slot": "sidebar", "id": "main", "payload": {"text": "x"}}),
                codes::INVALID_PARAMS,
            ),
            (
                "payload missing its required text",
                json!({"slot": "status-bar", "id": "main", "payload": {"tone": "info"}}),
                codes::INVALID_PARAMS,
            ),
        ];
        for (name, params, code) in rejected {
            assert_eq!(set(&c, params).unwrap_err().code, code, "{name}");
        }

        set(
            &c,
            json!({"slot": "status-bar", "id": "main", "payload": {"text": "ok", "tone": "success"}}),
        )
        .unwrap();
        let snap = state.ui_snapshot();
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].payload["text"], json!("ok"));

        let without_worker = ui_ctx(&state, &[], UiSlot::StatusBar, "main");
        let err = set(
            &without_worker,
            json!({"slot": "status-bar", "id": "main", "payload": {"text": "x"}}),
        )
        .unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
    }

    #[test]
    fn ui_notify_and_open_url_require_their_capabilities() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let open = |c: &PluginRpcContext, url: &str| {
            dispatch(&state, c, "ui.open_url", &json!({ "url": url }))
        };

        let params = json!({"title": "Build failed", "tone": "danger"});
        let c = ui_ctx(&state, &[CAP_WORKER], UiSlot::Notification, "n");
        let err = dispatch(&state, &c, "ui.notify", &params).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
        assert_eq!(
            open(&c, "https://example.com").unwrap_err().code,
            codes::FORBIDDEN
        );
        let notifier = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Notification, "n");
        let ok = dispatch(&state, &notifier, "ui.notify", &params).unwrap();
        assert_eq!(ok["seq"], json!(1));

        let c = ui_ctx(&state, &[CAP_BROWSER_OPEN], UiSlot::Notification, "n");
        assert_eq!(
            open(&c, "file:///etc/passwd").unwrap_err().code,
            codes::INVALID_PARAMS
        );

        let ok = open(&c, "https://example.com/pr/1").unwrap();
        assert_eq!(ok["seq"], json!(2));
        let notifs = state.ui_snapshot().notifications;
        assert_eq!(notifs.len(), 2);
        assert_eq!(notifs[1].href.as_deref(), Some("https://example.com/pr/1"));
    }

    #[test]
    fn ui_notify_clear_retracts_with_a_queued_or_rate_limited_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let c = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Notification, "n");
        let mut sent = state.phone_pushes();
        let params = json!({ "push": { "tag": "c-1" } });
        let reply = dispatch(&state, &c, "ui.notify.clear", &params).unwrap();
        assert_eq!(reply["push"], json!("queued"));
        assert!(sent.try_recv().unwrap().clear);
        // Missing push tag is invalid_params.
        let err = dispatch(&state, &c, "ui.notify.clear", &json!({})).unwrap_err();
        assert_eq!(err.code, codes::INVALID_PARAMS);
    }

    #[test]
    fn ui_notify_link_builds_a_dashboard_path_for_an_opted_in_page() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let mut c = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Page, "approvals");
        c.ui_contributions
            .insert((UiSlot::Page, "plain".to_string()));
        c.deep_link_pages.insert("approvals".to_string());
        let notify = |link: Value| {
            dispatch(
                &state,
                &c,
                "ui.notify",
                &json!({"title": "Approve?", "tone": "danger", "link": link}),
            )
        };

        notify(json!({"page": "approvals", "value": "ab12-CD_3.~"})).unwrap();
        let notifs = state.ui_snapshot().notifications;
        assert_eq!(
            notifs[0].link.as_deref(),
            Some("/plugins/acme.worker/approvals?link=ab12-CD_3.~")
        );
        assert_eq!(notifs[0].href, None);

        for bad in [
            json!({"page": "other", "value": "a"}),
            json!({"page": "plain", "value": "a"}),
            json!({"page": "approvals", "value": "a b"}),
            json!({"page": "approvals", "value": ""}),
            json!({"page": "approvals"}),
            json!("approvals"),
        ] {
            let err = notify(bad.clone()).unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
        }
        assert_eq!(state.ui_snapshot().notifications.len(), 1);
    }

    #[test]
    fn ui_notify_push_hands_the_sender_a_namespaced_notification() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let mut c = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Page, "desk");
        c.deep_link_pages.insert("desk".to_string());
        let mut sent = state.phone_pushes();
        let notify = |extra: Value| {
            let mut params = json!({"title": "Ship it?", "body": "Two checks are red."});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            dispatch(&state, &c, "ui.notify", &params)
        };

        let plain = notify(json!({})).unwrap();
        assert_eq!(plain.get("push"), None);
        assert!(sent.try_recv().is_err(), "a plain message stays in aoe");

        let page = PushTarget::Page("/plugins/acme.worker/desk?link=c-1".to_string());
        let session = PushTarget::Session("s1".to_string());
        let link = json!({"page": "desk", "value": "c-1"});
        for (mut params, target) in [
            (json!({"link": link, "session_id": "s1"}), page),
            (json!({"session_id": "s1"}), session),
            (json!({}), PushTarget::Dashboard),
        ] {
            params["push"] = json!({"tag": "session-s1"});
            assert_eq!(notify(params).unwrap()["push"], json!("queued"));
            let push = sent.try_recv().unwrap();
            assert_eq!(push.tag, "plugin:acme.worker:session-s1");
            assert_eq!(
                (push.title.as_str(), push.body.as_str()),
                ("Ship it?", "Two checks are red.")
            );
            assert_eq!(push.target, target);
        }

        let shown = state.ui_snapshot().notifications.len();
        for bad in [
            json!(true),
            json!({}),
            json!({"tag": ""}),
            json!({"tag": "a b"}),
        ] {
            let err = notify(json!({"push": bad.clone()})).unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
        }
        assert_eq!(state.ui_snapshot().notifications.len(), shown);

        let mut last = json!(null);
        for _ in 0..20 {
            last = notify(json!({"push": {"tag": "t"}})).unwrap();
        }
        assert_eq!(last["push"], json!("rate_limited"));
        assert_eq!(
            state.ui_snapshot().notifications.last().unwrap().seq,
            last["seq"].as_u64().unwrap(),
            "over the cap the message still shows in aoe"
        );
    }

    #[test]
    fn ui_notify_push_carries_choices_and_a_text_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let c = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Notification, "n");
        let mut sent = state.phone_pushes();
        let notify = |push: Value| {
            dispatch(
                &state,
                &c,
                "ui.notify",
                &json!({"title": "Ship it?", "toast": false, "push": push}),
            )
        };

        let queued = notify(json!({
            "tag": "c-1",
            "actions": [
                {"action": "ship", "title": "  Ship   it "},
                {"action": "hold", "title": "Hold"}
            ],
            "reply": {"title": "Comment", "placeholder": "Say why"}
        }))
        .unwrap();
        assert_eq!(queued["push"], json!("queued"));
        let push = sent.try_recv().unwrap();
        assert_eq!(push.actions.len(), 2);
        assert_eq!(
            (
                push.actions[0].action.as_str(),
                push.actions[0].title.as_str()
            ),
            ("ship", "Ship it")
        );
        assert_eq!(
            push.reply,
            Some(PushReplySpec {
                title: "Comment".into(),
                placeholder: "Say why".into(),
            })
        );

        notify(json!({"tag": "c-2", "reply": {}})).unwrap();
        assert_eq!(
            sent.try_recv().unwrap().reply,
            Some(PushReplySpec {
                title: "Reply".into(),
                placeholder: "Write a reply".into(),
            })
        );

        let shown = state.ui_snapshot().notifications.len();
        let too_many = json!({
            "tag": "c-3",
            "actions": [
                {"action": "a", "title": "A"},
                {"action": "b", "title": "B"},
                {"action": "c", "title": "C"},
                {"action": "d", "title": "D"}
            ],
            "reply": {}
        });
        for bad in [
            json!({"tag": "t", "actions": "ship"}),
            json!({"tag": "t", "actions": [{"action": "ship"}]}),
            json!({"tag": "t", "actions": [{"action": "reply", "title": "Send"}]}),
            json!({"tag": "t", "actions": [{"action": "a b", "title": "A"}]}),
            json!({"tag": "t", "actions": [{"action": "a", "title": "A"}, {"action": "a", "title": "B"}]}),
            json!({"tag": "t", "actions": [{"action": "a", "title": "A"}, {"action": "b", "title": "A"}]}),
            json!({"tag": "t", "actions": [{"action": "a", "title": "Reply"}], "reply": {}}),
            json!({"tag": "t", "actions": [{"action": "a", "title": "Comment"}], "reply": {"title": "Comment"}}),
            json!({"tag": "t", "actions": [{"action": "a", "title": "x".repeat(33)}]}),
            json!({"tag": "t", "reply": "yes"}),
            json!({"tag": "t", "reply": {"title": "x".repeat(33)}}),
            too_many,
        ] {
            let err = notify(bad.clone()).unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
            assert!(sent.try_recv().is_err(), "{bad}");
        }
        assert_eq!(state.ui_snapshot().notifications.len(), shown);
    }

    #[test]
    fn ui_notify_without_a_toast_only_reaches_the_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let c = ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Notification, "n");
        let mut sent = state.phone_pushes();
        let notify = |params: Value| dispatch(&state, &c, "ui.notify", &params);
        let push = json!({"tag": "c-1"});

        for (params, toast) in [
            (json!({"title": "Ship it?", "push": push}), true),
            (
                json!({"title": "Ship it?", "push": push, "toast": true}),
                true,
            ),
            (
                json!({"title": "Ship it?", "push": push, "toast": false}),
                false,
            ),
        ] {
            let before = state.ui_snapshot().notifications.len();
            let reply = notify(params.clone()).unwrap();
            assert_eq!(reply["push"], json!("queued"), "{params}");
            assert_eq!(reply.get("seq").is_some(), toast, "{params}");
            let shown = state.ui_snapshot().notifications.len() - before;
            assert_eq!(shown, usize::from(toast), "{params}");
            assert_eq!(sent.try_recv().unwrap().toast, toast, "{params}");
        }

        for bad in [
            json!({"title": "Ship it?", "toast": false}),
            json!({"title": "Ship it?", "push": push, "toast": "no"}),
            json!({"title": "", "push": push, "toast": false}),
        ] {
            let err = notify(bad.clone()).unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{bad}");
            assert!(sent.try_recv().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_retired_worker_sends_nothing_to_a_phone() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let worker = || ui_ctx(&state, &[CAP_NOTIFICATIONS], UiSlot::Notification, "n");
        let mut sent = state.phone_pushes();
        let params = json!({"title": "Ship it?", "push": {"tag": "c-1"}});

        let mut refused = |late: &PluginRpcContext| {
            let err = dispatch(&state, late, "ui.notify", &params).unwrap_err();
            assert_eq!(err.code, codes::FORBIDDEN);
            assert!(sent.try_recv().is_err());
        };

        let (replaced, current) = (worker(), worker());
        refused(&replaced);
        state.clear_ui("acme.worker", current.ui_generation);
        refused(&current);
    }

    #[test]
    fn composer_action_draft_operation_requires_composer_write() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state(tmp.path());
        let action = |draft: bool| {
            let mut payload = json!({"label": "Voice", "method": "voice.start"});
            if draft {
                payload["draft_operation"] =
                    json!({"kind": "insert-text", "id": "op-1", "text": "hello"});
            }
            json!({
                "slot": "composer-action",
                "id": "voice",
                "session_id": "s1",
                "payload": payload
            })
        };

        let c = ui_ctx(&state, &[CAP_WORKER], UiSlot::ComposerAction, "voice");
        dispatch(&state, &c, "ui.state.set", &action(false)).unwrap();
        let err = dispatch(&state, &c, "ui.state.set", &action(true)).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);

        let c = ui_ctx(
            &state,
            &[CAP_WORKER, CAP_COMPOSER_WRITE],
            UiSlot::ComposerAction,
            "voice",
        );
        dispatch(&state, &c, "ui.state.set", &action(true)).unwrap();
    }

    /// Install an approved plugin that declares session-id capture for `tool`.
    fn install_capture_plugin(plugin_id: &str, tool: &str) {
        install_capture_plugin_at(plugin_id, tool, 22);
    }

    pub(crate) fn install_capture_plugin_at(plugin_id: &str, tool: &str, api_version: u32) {
        let launch = |preassign: bool| {
            if api_version < 62 {
                return String::new();
            }
            format!(
                "[agent_integrations.launch.resume]\nkind = \"flag_pair\"\nexisting = \"--resume\"\nnew_session = \"--session-id\"\n[agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\nhost = \"pane_scoped\"\nsandbox = \"unsupported\"\npreassign = {preassign}\n"
            )
        };
        let plain = if api_version < 62 {
            String::new()
        } else {
            format!(
                "[[agent_integrations]]\ntool = \"plain-helper\"\ncommand = \"plain-helper\"\n[agent_integrations.session_id]\nmethod = \"plain-helper.session_id\"\n{}",
                launch(false)
            )
        };
        let manifest = format!(
            r#"id = "{plugin_id}"
name = "Capture"
version = "1.0.0"
api_version = {api_version}
capabilities = ["runtime.worker", "session.write"]

[runtime]
kind = "command"
system = true
command = ["node"]

[[agent_integrations]]
tool = "{tool}"
command = "{tool}"

[agent_integrations.session_id]
method = "{tool}.session_id"
{}{plain}"#,
            launch(true)
        );
        install_plugin_manifest(plugin_id, &manifest);
    }

    /// Write and grant `manifest` as `plugin_id`, then reload the registry.
    pub(crate) fn install_plugin_manifest(plugin_id: &str, manifest: &str) {
        let dir = crate::plugin::plugins_dir().unwrap().join(plugin_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        let parsed: aoe_plugin_api::PluginManifest = toml::from_str(manifest).unwrap();
        let capabilities: Vec<String> = parsed
            .capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        // Only a dev install may use the reserved namespace here.
        let reserved = aoe_plugin_api::PluginId::new(plugin_id)
            .unwrap()
            .is_reserved_namespace();
        crate::session::update_config(|config| {
            config.plugins.insert(
                plugin_id.to_string(),
                crate::session::PluginConfig {
                    dev: reserved,
                    source: reserved.then(|| "local".to_owned()),
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: capabilities.clone(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        crate::plugin::reload_registry();
    }

    /// Seed one row for `tool` in `cwd` and return its id.
    fn seed_row(
        cwd: &std::path::Path,
        tool: &str,
        f: &dyn Fn(&mut crate::session::Instance),
    ) -> String {
        let mut inst = crate::session::Instance::new("capture", &cwd.to_string_lossy());
        inst.tool = tool.to_string();
        f(&mut inst);
        let id = inst.id.clone();
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();
        id
    }

    fn row(id: &str) -> crate::session::Instance {
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .find(|inst| inst.id == id)
            .expect("row exists")
    }

    #[test]
    #[serial_test::serial]
    fn a_declaring_plugin_adopts_a_captured_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin("acme.capture", "capture-helper");
        let id = seed_row(tmp.path(), "capture-helper", &|_| {});
        let state = state(tmp.path());

        let set = |sid: &str| {
            dispatch(
                &state,
                &ctx_for("acme.capture", &[CAP_SESSION_WRITE]),
                "session.capture.set",
                &json!({ "session_id": id, "agent_session_id": sid }),
            )
        };

        assert_eq!(set("session-abc").unwrap(), json!({ "applied": true }));
        assert_eq!(row(&id).agent_session_id.as_deref(), Some("session-abc"));
        assert!(
            row(&id).agent_session_binding.is_none(),
            "a bare report names no execution, so the id is stored unscoped"
        );
        assert_eq!(
            set("session-abc").unwrap(),
            json!({ "applied": true }),
            "a repeat of the same id is harmless"
        );
        assert_eq!(
            set("session-def").unwrap(),
            json!({ "applied": true }),
            "the owner may follow a conversation into a new store entry"
        );
        assert_eq!(row(&id).agent_session_id.as_deref(), Some("session-def"));
    }

    #[test]
    #[serial_test::serial]
    fn capture_writes_stay_inside_the_owner_and_the_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin("acme.capture", "capture-helper");
        let owned = seed_row(tmp.path(), "capture-helper", &|_| {});
        let pinned = seed_row(tmp.path(), "capture-helper", &|inst| {
            inst.resume_intent = crate::session::ResumeIntent::Use("pinned-sid".into());
            inst.agent_session_id = Some("pinned-sid".into());
        });
        let undeclared = seed_row(tmp.path(), "other-tool", &|_| {});
        let state = state(tmp.path());

        let set = |plugin: &str, caps: &[&str], id: &str| {
            dispatch(
                &state,
                &ctx_for(plugin, caps),
                "session.capture.set",
                &json!({ "session_id": id, "agent_session_id": "session-abc" }),
            )
        };

        assert_eq!(
            set("acme.capture", &[CAP_SESSION_WRITE], &pinned).unwrap(),
            json!({ "applied": false, "reason": "pinned" }),
            "a launch pin to another conversation is never overwritten"
        );
        assert_eq!(row(&pinned).agent_session_id.as_deref(), Some("pinned-sid"));

        // Nothing declares `other-tool`, so no plugin owns its capture.
        let err = set("acme.capture", &[CAP_SESSION_WRITE], &undeclared).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN);
        assert_eq!(
            err.data.as_ref().and_then(|d| d["kind"].as_str()),
            Some("not_capture_owner")
        );
        assert_eq!(row(&undeclared).agent_session_id, None);

        // A second declaration for the same tool makes ownership ambiguous, so
        // neither plugin may attribute an id.
        install_capture_plugin("acme.rival", "capture-helper");
        for plugin in ["acme.capture", "acme.rival"] {
            let err = set(plugin, &[CAP_SESSION_WRITE], &owned).unwrap_err();
            assert_eq!(err.code, codes::FORBIDDEN, "{plugin}");
        }
        assert_eq!(row(&owned).agent_session_id, None);

        let err = set("acme.capture", &[CAP_SESSION_READ], &owned).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN, "needs session.write");
    }

    #[test]
    #[serial_test::serial]
    fn capture_refuses_a_peer_owned_or_excluded_id() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin("acme.capture", "capture-helper");
        let holder = seed_row(tmp.path(), "capture-helper", &|inst| {
            inst.agent_session_id = Some("session-peer".into());
        });
        let target = seed_row(tmp.path(), "capture-helper", &|inst| {
            inst.retroactive_capture_excludes
                .insert(crate::session::ConversationBinding::unknown(
                    "session-excluded",
                ));
        });
        let state = state(tmp.path());

        let set = |id: &str, sid: &str| {
            dispatch(
                &state,
                &ctx_for("acme.capture", &[CAP_SESSION_WRITE]),
                "session.capture.set",
                &json!({ "session_id": id, "agent_session_id": sid }),
            )
            .unwrap()
        };

        assert_eq!(
            set(&target, "session-peer"),
            json!({ "applied": false, "reason": "owned_elsewhere" }),
            "a peer row durably owns the id"
        );
        assert_eq!(
            row(&holder).agent_session_id.as_deref(),
            Some("session-peer")
        );
        assert_eq!(row(&target).agent_session_id, None);

        assert_eq!(
            set(&target, "session-excluded"),
            json!({ "applied": false, "reason": "stale" }),
            "the row refuses this id through a capture exclude"
        );
        assert_eq!(row(&target).agent_session_id, None);
    }

    #[test]
    #[serial_test::serial]
    fn capture_rejects_a_malformed_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin("acme.capture", "capture-helper");
        let id = seed_row(tmp.path(), "capture-helper", &|_| {});
        let state = state(tmp.path());

        for agent_session_id in ["--resume", "", &"s".repeat(257)] {
            let err = dispatch(
                &state,
                &ctx_for("acme.capture", &[CAP_SESSION_WRITE]),
                "session.capture.set",
                &json!({ "session_id": id, "agent_session_id": agent_session_id }),
            )
            .unwrap_err();
            assert_eq!(err.code, codes::INVALID_PARAMS, "{agent_session_id:?}");
        }
        assert_eq!(row(&id).agent_session_id, None);
    }

    #[test]
    #[serial_test::serial]
    fn a_pending_fork_takes_only_the_current_launchs_report() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        // The fixture's last declaration is `plain-helper`, so the fork lands on it.
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.capture");
        let manifest = std::fs::read_to_string(dir.join("aoe-plugin.toml")).unwrap();
        let fork = "\n[agent_integrations.launch.fork]\nargs = \"--fork {parent}\"\n";
        install_plugin_manifest("acme.capture", &(manifest + fork));
        let id = seed_reserved(tmp.path(), "plain-helper", crate::session::Status::Running);
        let pending = crate::session::ResumeIntent::Fork {
            from: "parent".into(),
        };
        let edit = |f: &dyn Fn(&mut crate::session::Instance)| {
            crate::session::Storage::new_unwatched("default")
                .unwrap()
                .update(|instances, _groups| {
                    f(&mut instances[0]);
                    Ok(())
                })
                .unwrap();
        };
        edit(&|inst| {
            inst.resume_intent = pending.clone();
            inst.agent_session_id = None;
            inst.agent_session_binding = None;
            inst.lifecycle_generation = 1;
            inst.lifecycle_reservation = Some(crate::session::LifecycleReservation {
                op: crate::session::LifecycleOperation::Launch,
                generation: 1,
                at: crate::time::Timestamp::now(),
                owner: None,
            });
        });
        let state = state(tmp.path());
        let set = |launch: Option<&str>| {
            let ctx = ctx_for("acme.capture", &[CAP_SESSION_WRITE]);
            let params =
                json!({ "session_id": id, "agent_session_id": "child", "launch_id": launch });
            dispatch(&state, &ctx, "session.capture.set", &params).unwrap()
        };

        // A retry has reserved and not yet published its launch id.
        assert_eq!(
            set(Some("launch-1")),
            json!({ "applied": false, "reason": "active" })
        );
        assert_eq!(row(&id).resume_intent, pending);
        edit(&|inst| {
            inst.lifecycle_reservation = None;
            inst.active_execution.as_mut().unwrap().launch_id = "launch-2".into();
        });

        for launch in [Some("launch-1"), None] {
            assert_eq!(set(launch), json!({ "applied": false, "reason": "stale" }));
            assert_eq!(row(&id).resume_intent, pending);
        }
        assert_eq!(set(Some("launch-2")), json!({ "applied": true }));
        let child = row(&id);
        assert_eq!(child.agent_session_id.as_deref(), Some("child"));
        let binding = child.agent_session_binding.as_ref().unwrap();
        assert!(binding.is_known());
        let active = child.active_execution.as_ref().unwrap();
        assert_eq!(binding.execution.as_ref(), Some(&active.binding));
        let parent = child.fork_parent_ref().unwrap();
        crate::session::fork::terminal_fork_seed(parent, "next".into(), &child).unwrap();
        // A delayed unnamed report cannot replace the adopted child.
        let late = json!({ "session_id": id, "agent_session_id": "other-child" });
        let ctx = ctx_for("acme.capture", &[CAP_SESSION_WRITE]);
        assert_eq!(
            dispatch(&state, &ctx, "session.capture.set", &late).unwrap(),
            json!({ "applied": false, "reason": "stale" })
        );
        assert_eq!(row(&id).agent_session_id.as_deref(), Some("child"));
    }

    #[test]
    #[serial_test::serial]
    fn a_takeover_with_an_inherited_fork_takes_an_unnamed_report() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let manifest = r#"
id = "aoe.omp-takeover"
name = "OMP takeover"
version = "1.0.0"
api_version = 75
capabilities = ["runtime.worker"]
[runtime]
kind = "command"
system = true
command = ["node"]
[[agent_integrations]]
tool = "omp"
command = "omp"
[agent_integrations.session_id]
method = "omp.session_id"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "pane_scoped"
"#;
        crate::session::test_support::install_agent_plugin("aoe.omp-takeover", manifest);
        let id = seed_reserved(tmp.path(), "omp", crate::session::Status::Running);
        let seeded = row(&id);
        let inherited = seeded
            .declared_agent()
            .and_then(|agent| agent.with_definition(|def| def.fork_host_only));
        assert_eq!(inherited, Some(true));
        assert!(crate::plugin::agent_integration::active_launch(&seeded).is_some());

        let report = json!({ "session_id": id, "agent_session_id": "next" });
        let ctx = ctx_for("aoe.omp-takeover", &[CAP_SESSION_WRITE]);
        assert_eq!(
            dispatch(&state(tmp.path()), &ctx, "session.capture.set", &report).unwrap(),
            json!({ "applied": true })
        );
        assert_eq!(row(&id).agent_session_id.as_deref(), Some("next"));
    }

    #[test]
    #[serial_test::serial]
    fn a_fallback_launch_replaced_after_the_read_refuses_the_old_report() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin("acme.capture", "capture-helper");
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Running,
        );
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let relaunch = |launch: &str| {
            let record = crate::session::test_support::sandbox_launch_record(tmp.path(), launch);
            storage
                .update(|instances, _groups| {
                    instances[0].active_execution = None;
                    instances[0].sandbox_launch = Some(record.clone());
                    Ok(())
                })
                .unwrap();
        };
        relaunch("fallback-a");
        let snapshot = row(&id);
        relaunch("fallback-b");
        assert!(snapshot.conversation_state().matches(&row(&id)));
        assert_eq!(
            crate::plugin::agent_integration::active_launch(&snapshot),
            Some("fallback-a")
        );

        let set = |launch| {
            let snapshot = snapshot.clone();
            capture_set_from(&storage, "acme.capture", snapshot, "next", Some(launch)).unwrap()
        };
        assert_eq!(
            set("fallback-a"),
            json!({ "applied": false, "reason": "stale" })
        );
        assert_eq!(row(&id).agent_session_id.as_deref(), Some("minted"));
        // Positive control: no other gate refuses this write.
        relaunch("fallback-a");
        assert_eq!(set("fallback-a"), json!({ "applied": true }));
    }

    /// A stopped row whose launch `launch-1` minted `minted` and left it reserved.
    pub(crate) fn seed_reserved(
        cwd: &std::path::Path,
        tool: &str,
        status: crate::session::Status,
    ) -> String {
        seed_row(cwd, tool, &|inst| {
            let binding = crate::session::ExecutionBinding {
                agent: tool.into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: cwd.into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            inst.status = status;
            inst.agent_session_id = Some("minted".into());
            inst.agent_session_binding = Some(crate::session::ConversationBinding {
                session_id: "minted".into(),
                execution: Some(binding.clone()),
                provenance: crate::session::ConversationProvenance::Preallocated,
                transcript_path: None,
            });
            inst.active_execution = Some(crate::session::ActiveExecution {
                capture_plugin: Some("acme.capture".into()),
                launch_id: "launch-1".into(),
                binding,
                capture: None,
                container: None,
                container_cwd: None,
            });
            inst.minted_launch = Some(crate::session::MintedLaunch {
                session_id: "minted".into(),
                launch_id: "launch-1".into(),
                confirmed: false,
            });
        })
    }

    fn storage_update_provenance(id: &str, provenance: crate::session::ConversationProvenance) {
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|instances, _groups| {
                for inst in instances.iter_mut().filter(|inst| inst.id == id) {
                    inst.agent_session_binding.as_mut().unwrap().provenance = provenance.clone();
                }
                Ok(())
            })
            .unwrap();
    }

    fn storage_clear_minted(id: &str) {
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|instances, _groups| {
                for inst in instances.iter_mut().filter(|inst| inst.id == id) {
                    inst.minted_launch = None;
                }
                Ok(())
            })
            .unwrap();
    }

    /// A context holding what the installed `acme.capture` manifest declares.
    fn capture_ctx() -> PluginRpcContext {
        let registry = crate::plugin::registry();
        let plugin = registry.get("acme.capture").unwrap();
        let caps: Vec<&str> = plugin
            .manifest
            .capabilities
            .iter()
            .map(|c| c.as_str())
            .collect();
        ctx_for("acme.capture", &caps)
    }

    pub(crate) fn report(
        state: &HostApiState,
        id: &str,
        launch: &str,
        exists: bool,
    ) -> Result<Value, DispatchError> {
        dispatch(
            state,
            &capture_ctx(),
            "session.capture.exists",
            &json!({
                "session_id": id,
                "agent_session_id": "minted",
                "launch_id": launch,
                "exists": exists,
            }),
        )
    }

    pub(crate) fn set_capture(
        state: &HostApiState,
        id: &str,
        launch: &str,
    ) -> Result<Value, DispatchError> {
        dispatch(
            state,
            &capture_ctx(),
            "session.capture.set",
            &json!({ "session_id": id, "agent_session_id": "minted", "launch_id": launch }),
        )
    }

    #[test]
    #[serial_test::serial]
    fn capture_exists_reports_stay_inside_the_owner_launch_and_state() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let stopped = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        let running = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Running,
        );
        let starting = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Starting,
        );
        let plain = seed_reserved(tmp.path(), "plain-helper", crate::session::Status::Stopped);
        let other = seed_reserved(tmp.path(), "other-tool", crate::session::Status::Stopped);
        let unbound = seed_row(tmp.path(), "capture-helper", &|inst| {
            inst.status = crate::session::Status::Stopped;
            inst.agent_session_id = Some("minted".into());
        });

        let err = report(&state, &other, "launch-1", false).unwrap_err();
        assert_eq!(err.code, codes::FORBIDDEN, "not the tool's owner");
        install_capture_plugin_at("acme.old", "old-tool", 22);
        let old = dispatch(
            &state,
            &ctx_for("acme.old", &[CAP_SESSION_WRITE]),
            "session.capture.exists",
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(old.code, codes::METHOD_NOT_FOUND, "below the gate");
        let observed = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        storage_update_provenance(&observed, crate::session::ConversationProvenance::Observed);
        let resumed = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        storage_clear_minted(&resumed);
        let errored = seed_reserved(tmp.path(), "capture-helper", crate::session::Status::Error);
        let asserted = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        storage_update_provenance(&asserted, crate::session::ConversationProvenance::Asserted);
        for (id, launch, exists, reason) in [
            (&running, "launch-1", false, "active"),
            (&stopped, "launch-0", false, "stale"),
            (&starting, "launch-1", true, "active"),
            (&starting, "launch-1", false, "active"),
            (&plain, "launch-1", true, "unbound"),
            (&plain, "launch-1", false, "unbound"),
            (&resumed, "launch-1", false, "stale"),
        ] {
            assert_eq!(
                report(&state, id, launch, exists).unwrap(),
                json!({ "applied": false, "reason": reason })
            );
            assert!(row(id).unwritten_pin.is_none());
        }
        assert!(!row(&starting).agent_session_binding.unwrap().is_known());
        {
            let _start = state
                .storage()
                .unwrap()
                .acquire_instance_lifecycle_lock(&stopped)
                .unwrap();
            assert_eq!(
                report(&state, &stopped, "launch-1", false).unwrap(),
                json!({ "applied": false, "reason": "active" }),
                "a start holds the lifecycle lock"
            );
            assert!(row(&stopped).unwritten_pin.is_none());
        }

        assert_eq!(
            report(&state, &stopped, "launch-1", false).unwrap(),
            json!({ "applied": true })
        );
        assert_eq!(
            report(&state, &observed, "launch-1", false).unwrap(),
            json!({ "applied": true }),
            "a sidecar-published binding"
        );
        assert_eq!(
            report(&state, &asserted, "launch-1", false).unwrap(),
            json!({ "applied": true }),
            "asserted, minted again by this launch"
        );
        assert!(row(&asserted).unwritten_pin.is_some());
        assert_eq!(
            report(&state, &unbound, "launch-1", false).unwrap(),
            json!({ "applied": false, "reason": "unbound" })
        );
        assert_eq!(
            report(&state, &errored, "launch-1", false).unwrap(),
            json!({ "applied": true }),
            "an Error row with no live pane"
        );
        assert_eq!(row(&stopped).unwritten_pin.unwrap().launch_id, "launch-1");
        let summary = session_summary(&row(&stopped));
        assert_eq!(summary["launch_id"], "launch-1");
        assert_eq!(summary["agent_session_id"], "minted");
        assert!(session_summary(&row(&unbound)).get("launch_id").is_none());
        assert_eq!(
            report(&state, &stopped, "launch-0", true).unwrap(),
            json!({ "applied": false, "reason": "stale" }),
            "a late presence report from an old launch"
        );
        assert_eq!(
            report(&state, &stopped, "launch-1", true).unwrap(),
            json!({ "applied": true })
        );
        let promoted = row(&stopped);
        assert!(promoted.unwritten_pin.is_none());
        assert!(promoted.agent_session_binding.unwrap().is_known());
        assert_eq!(
            report(&state, &stopped, "launch-1", false).unwrap(),
            json!({ "applied": false, "reason": "stale" }),
            "absence after presence"
        );
        assert!(row(&stopped).unwritten_pin.is_none());

        let retained = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == retained).unwrap();
                row.arm_acp_establishment_for_view_switch(&storage)
            })
            .unwrap();
        let checkpoint = row(&retained);
        for exists in [true, false] {
            assert_eq!(
                report(&state, &retained, "launch-1", exists).unwrap(),
                json!({ "applied": false, "reason": "stale" })
            );
        }
        let retained = row(&retained);
        assert!(checkpoint.conversation_state().matches(&retained));
        assert_eq!(retained.minted_launch, checkpoint.minted_launch);
        assert_eq!(retained.unwritten_pin, checkpoint.unwritten_pin);
    }

    #[test]
    #[serial_test::serial]
    fn a_reported_conversation_can_be_forked_from() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        let refusal = |inst: &crate::session::Instance| {
            crate::session::fork::terminal_fork_seed(
                inst.fork_parent_ref().unwrap(),
                "child".into(),
                inst,
            )
            .unwrap_err()
        };

        assert!(matches!(
            refusal(&row(&id)),
            crate::session::fork::ForkDenied::UnqualifiedParent {
                preallocated: true,
                ..
            }
        ));
        // A sidecar can publish the id before any conversation exists.
        storage_update_provenance(&id, crate::session::ConversationProvenance::Observed);
        report(&state, &id, "launch-1", false).unwrap();
        let mut absent = row(&id);
        assert!(matches!(
            refusal(&absent),
            crate::session::fork::ForkDenied::UnqualifiedParent {
                preallocated: true,
                ..
            }
        ));
        // Clearing the target asserts nothing about the recorded id.
        absent.resume_intent = crate::session::ResumeIntent::Cleared;
        assert!(matches!(
            refusal(&absent),
            crate::session::fork::ForkDenied::UnqualifiedParent {
                preallocated: true,
                ..
            }
        ));
        absent.resume_intent = crate::session::ResumeIntent::Use("minted".into());
        absent.resume_binding = absent.agent_session_binding.clone();
        assert!(matches!(
            refusal(&absent),
            crate::session::fork::ForkDenied::AgentCannotFork { .. }
        ));
        report(&state, &id, "launch-1", true).unwrap();
        // The id no longer refuses; this declaration has no `launch.fork`.
        assert!(matches!(
            refusal(&row(&id)),
            crate::session::fork::ForkDenied::AgentCannotFork { .. }
        ));
    }

    /// A launch the plugin's capture did not run is not its to report on. One recorded before
    /// launches named that owner counts when it ran hook capture without a store and this
    /// plugin is on record as its launcher.
    #[test]
    #[serial_test::serial]
    fn capture_exists_refuses_a_launch_the_plugin_did_not_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let refused = json!({ "applied": false, "reason": "unbound" });
        // (recorded launcher, hook capture, routed store, accepted)
        for (launcher, hooks, store, accepted) in [
            (None, true, false, false),
            (Some("acme.other"), true, false, false),
            (Some("acme.capture"), false, false, false),
            (Some("acme.capture"), true, true, false),
            (Some("acme.capture"), true, false, true),
        ] {
            let id = seed_reserved(
                tmp.path(),
                "capture-helper",
                crate::session::Status::Stopped,
            );
            crate::session::Storage::new_unwatched("default")
                .unwrap()
                .update(|instances, _groups| {
                    let row = instances.iter_mut().find(|row| row.id == id).unwrap();
                    row.launch_declaration =
                        launcher.map(|plugin| crate::session::LaunchDeclaration {
                            plugin: plugin.into(),
                            command: "capture-helper".into(),
                        });
                    let active = row.active_execution.as_mut().unwrap();
                    active.capture_plugin = None;
                    active.capture =
                        hooks.then(|| serde_json::from_value(json!({ "Hooks": "/h" })).unwrap());
                    active.binding.stores = store.then(|| "/s".into()).into_iter().collect();
                    Ok(())
                })
                .unwrap();
            for exists in [false, true] {
                let answer = report(&state, &id, "launch-1", exists).unwrap();
                let expected = if accepted {
                    json!({ "applied": true })
                } else {
                    refused.clone()
                };
                assert_eq!(answer, expected, "{launcher:?} {hooks} {store}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn capture_exists_needs_a_manifest_at_the_gate_version() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at(
            "acme.capture",
            "capture-helper",
            CAPTURE_EXISTS_API_VERSION - 1,
        );
        let err = dispatch(
            &state(tmp.path()),
            &ctx_for("acme.capture", &[CAP_SESSION_WRITE]),
            "session.capture.exists",
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
    }

    #[test]
    #[serial_test::serial]
    fn a_declared_agent_answers_ownership_and_preassign_from_one_declaration() {
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        let old = row(&id).declared_agent().unwrap();

        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.capture/aoe-plugin.toml");
        let resume_only = std::fs::read_to_string(path)
            .unwrap()
            .replace("preassign = true", "preassign = false");
        install_plugin_manifest("acme.capture", &resume_only);

        assert!(old.owns_capture("acme.capture") && old.preassigns_in(false));
        let fresh = row(&id).declared_agent().unwrap();
        assert!(fresh.owns_capture("acme.capture") && !fresh.preassigns_in(false));
    }
}
