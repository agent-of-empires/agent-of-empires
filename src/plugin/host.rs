//! Launches and supervises plugin workers inside `aoe serve`.
//!
//! Workers are daemon-owned child process groups that speak newline-delimited
//! JSON-RPC over stdio. They do not persist or reattach across daemon restarts.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use aoe_plugin_api::UiSlot;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio::time::Instant as RequestInstant;

use crate::plugin::host_api::{dispatch, HostApiState, PluginRpcContext, CAP_SESSION_READ};
use crate::plugin::launch::{resolve_launch, OsLaunchResolver};
use crate::plugin::protocol::{self, codes, RpcResponse};
use crate::plugin::registry::{PluginRegistry, ValidationState};
use crate::plugin::sandbox::{NoSandbox, SandboxBackend};
use crate::plugin::session_rpc::{self, SessionRpc};
use crate::plugin::worker_logs;
use crate::plugin::worker_requests::{
    ActiveRequest, CallTicket, PendingRequests, WorkerInput, WorkerRef, WorkerRequestError,
};
use crate::process::worker;
use crate::session::lifecycle::LifecycleChange;
use crate::session::status_change::StatusChange;

const EVENT_RETENTION_PER_TOPIC: usize = 10_000;
const MAX_WORKERS: usize = 32;
const MAX_RESPAWNS: usize = 3;
/// A worker request that stays pending until [`TEST_HOLD`] gets permits, standing in for a
/// session RPC that waits on a worker launch.
#[cfg(test)]
const TEST_HOLD_METHOD: &str = "test.hold";
#[cfg(test)]
static TEST_HOLD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
/// Counts the ordered-lane calls running at once, to show they never overlap.
#[cfg(test)]
static LANE_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static LANE_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
struct LaneProbe;
#[cfg(test)]
impl LaneProbe {
    fn enter() -> Self {
        use std::sync::atomic::Ordering::SeqCst;
        let now = LANE_ACTIVE.fetch_add(1, SeqCst) + 1;
        LANE_MAX.fetch_max(now, SeqCst);
        Self
    }
}
#[cfg(test)]
impl Drop for LaneProbe {
    fn drop(&mut self) {
        LANE_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
/// Worker requests served at once per worker; the rest queue without pausing reads.
const MAX_INFLIGHT_WORKER_RPCS: usize = 32;

enum RequestAdmission<F> {
    WaitUntil(RequestInstant),
    Active(F),
}

fn active_worker_registry(
    worker: WorkerRef<'_>,
) -> Option<std::sync::RwLockReadGuard<'static, Option<Arc<PluginRegistry>>>> {
    let registry = super::REGISTRY
        .read()
        .unwrap_or_else(|error| error.into_inner());
    let active = registry
        .as_ref()
        .and_then(|registry| registry.get(worker.plugin_id))
        .is_some_and(|plugin| plugin.active() && plugin.manifest_hash == worker.manifest_hash);
    active.then_some(registry)
}
type WorkerCall<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
const RESPAWN_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
#[error("plugin publication is busy")]
struct WorkerPublicationBusy;

/// Tests reap `sleep` workers that ignore SIGTERM, so they don't wait out the grace.
fn reap_grace() -> Duration {
    if crate::test_mode::on() {
        Duration::from_millis(50)
    } else {
        Duration::from_secs(2)
    }
}

/// First manifest schema version whose workers receive `session.status.changed`.
const SESSION_STATUS_API_VERSION: u32 = 14;
/// First manifest schema version whose workers also receive `session.lifecycle.changed`.
const SESSION_LIFECYCLE_API_VERSION: u32 = 19;
/// Session notifications a worker may have queued unread before further ones are dropped.
const EVENT_QUEUE_CAP: usize = 64;
/// Host requests one worker may have queued to its stdin at once; more fail fast.
const MAX_QUEUED_HOST_REQUESTS: usize = 32;

fn new_request_permits() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_QUEUED_HOST_REQUESTS))
}

struct RunningWorker {
    /// Gates writes from an aborted supervisor that has not yielded yet, which
    /// could otherwise mutate its replacement's slot.
    supervisor_id: u64,
    pid: u32,
    task: tokio::task::JoinHandle<()>,
    /// Sender for host notifications, present only while a generation runs.
    inbound: Option<mpsc::UnboundedSender<WorkerInput>>,
    /// Bounds the host requests queued on `inbound`; replaced with each generation.
    request_permits: Arc<Semaphore>,
    /// The manifest this generation was launched from; requests chosen under another are
    /// not delivered to it. Empty until it is launched.
    manifest_hash: String,
    /// The version this generation runs; `None` for a dev install, which no withdrawal
    /// applies to, and until it is launched.
    version: Option<String>,
    /// Lets teardown retire UI state from this worker generation only.
    ui_generation: Option<u64>,
    /// Hash of the `[suggestions]` spec this worker launched with.
    suggestions_hash: Option<String>,
    /// Bounded and separate from `inbound`, so a worker that stops reading stdin cannot grow
    /// daemon memory through session events. `None` unless the plugin opted in.
    events_inbound: Option<mpsc::Sender<String>>,
    /// Whether the plugin also opted into `session.lifecycle.changed`.
    lifecycle_events: bool,
    /// Session events dropped since the worker last accepted one, so a stalled worker logs once
    /// and the total on recovery instead of a line per event.
    dropped_events: u64,
}

/// One lock makes lifecycle and tombstone transitions atomic.
struct WorkerTable {
    running: HashMap<String, RunningWorker>,
    /// Crash tombstones clear after disable or daemon restart.
    crashed: HashSet<String>,
    next_supervisor_id: u64,
}

/// Level and reason for a runtime-declaring plugin that boot will not launch.
///
/// A configured disable is DEBUG; unexpected inactive states remain WARN.
fn inactive_launch_diagnostic(enabled: bool, granted: bool) -> (tracing::Level, &'static str) {
    if !enabled {
        (tracing::Level::DEBUG, "disabled")
    } else if !granted {
        (tracing::Level::WARN, "ungranted; awaiting reapproval")
    } else {
        (tracing::Level::WARN, "inactive")
    }
}

fn wants_session_status(api_version: u32, granted: &[String]) -> bool {
    api_version >= SESSION_STATUS_API_VERSION && granted.iter().any(|c| c == CAP_SESSION_READ)
}

fn wants_session_lifecycle(api_version: u32, granted: &[String]) -> bool {
    api_version >= SESSION_LIFECYCLE_API_VERSION && granted.iter().any(|c| c == CAP_SESSION_READ)
}

fn session_lifecycle_changed_params(change: &LifecycleChange) -> Value {
    let mut params = serde_json::json!({
        "session_id": change.session_id,
        "kind": change.kind.as_str(),
        "at": change.at.to_rfc3339(),
    });
    if let Some(summary) = &change.summary {
        params["summary"] = summary.clone();
    }
    params
}

fn session_status_changed_params(
    change: &StatusChange,
    error: Option<crate::acp::control_cache::StartError>,
) -> Value {
    let mut params = serde_json::json!({
        "session_id": change.instance_id,
        "title": change.instance_title,
        "from": change.old.wire_str(),
        "to": change.new.wire_str(),
        "at": change.at.to_rfc3339(),
    });
    if let Some(error) = error {
        params["error"] = serde_json::json!(error);
    }
    params
}

/// The plugin worker host, owned by the daemon for its lifetime.
pub struct PluginHost {
    /// Tells this host's workers from those of another Daemon start.
    id: uuid::Uuid,
    api: Arc<HostApiState>,
    sandbox: Arc<dyn SandboxBackend>,
    workers_dir: PathBuf,
    state: Mutex<WorkerTable>,
    /// Held while workers are stopped and launched. What a stopped worker leaves behind is
    /// cleared by plugin id, so its successor must not launch before that is done.
    lifecycle: Mutex<()>,
    /// Worker concurrency cap: [`MAX_WORKERS`] outside tests.
    max_workers: usize,
    /// Missing when the automation ledger could not open or in reduced tests.
    session_rpc: Option<Arc<dyn SessionRpc>>,
    work: Arc<crate::runtime_work::RuntimeWork>,
    pending: Arc<PendingRequests>,
}

impl PluginHost {
    /// Build a host bound to `app_dir` (where the worker logs and the plugin
    /// event-bus database live) and `profile` (whose session storage the host
    /// API reads and writes). The only v1 sandbox backend is [`NoSandbox`].
    pub fn new(
        app_dir: &std::path::Path,
        profile: &str,
        session_rpc: Option<Arc<dyn SessionRpc>>,
        work: Arc<crate::runtime_work::RuntimeWork>,
    ) -> Result<Arc<Self>> {
        let workers_dir = app_dir.join("plugin-workers");
        worker::ensure_dir(&workers_dir)
            .with_context(|| format!("prepare {}", workers_dir.display()))?;
        worker_logs::prune_legacy(&workers_dir);
        let mut api = HostApiState::open(
            &app_dir.join(crate::plugin::host_api::EVENTS_DB),
            profile,
            EVENT_RETENTION_PER_TOPIC,
        )?;
        api.start_errors = session_rpc.as_ref().map(|rpc| rpc.start_errors());
        Ok(Arc::new(Self {
            id: uuid::Uuid::new_v4(),
            api: Arc::new(api),
            sandbox: Arc::new(NoSandbox),
            workers_dir,
            state: Mutex::new(WorkerTable {
                running: HashMap::new(),
                crashed: HashSet::new(),
                next_supervisor_id: 1,
            }),
            lifecycle: Mutex::new(()),
            max_workers: MAX_WORKERS,
            session_rpc,
            work,
            pending: Arc::new(PendingRequests::new()),
        }))
    }

    /// Installs the server's handler for the suggestions consumer RPCs.
    pub fn set_suggestions_rpc(
        &self,
        rpc: std::sync::Arc<dyn crate::plugin::suggestions_rpc::SuggestionsRpc>,
    ) {
        self.api.set_suggestions_rpc(rpc);
    }

    /// Wakes [`Self::wait_suggestions_published`]; for publishes that bypass a worker.
    pub fn notify_suggestions_published(&self) {
        self.api.notify_published();
    }

    /// Resolves after a publish since the last wait, or at once if one is already pending.
    pub async fn wait_suggestions_published(&self) {
        self.api.wait_published().await;
    }

    /// Wakes the sweep for the criterion whose switch was just turned on.
    pub fn wake_auto_start(&self, provider_id: String, criterion: String) {
        self.api.wake_auto_start(provider_id, criterion);
    }

    /// One wake per switch turned on; see [`Self::wake_auto_start`].
    pub fn auto_start_wakes(&self) -> tokio::sync::broadcast::Receiver<(String, String)> {
        self.api.auto_start_wakes()
    }

    /// The phone notifications workers ask for.
    pub fn phone_pushes(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::plugin::phone_push::PhonePush> {
        self.api.phone_pushes()
    }

    /// The profile workers publish suggestions under; takes no lock.
    pub fn suggestions_profile(&self) -> String {
        self.api.suggestions_profile()
    }

    /// Run `f` on the suggestions store, keyed by the profile workers publish under.
    pub fn with_suggestions_db<T>(&self, f: impl FnOnce(&rusqlite::Connection, &str) -> T) -> T {
        self.api.with_suggestions_db(f)
    }

    /// `with_suggestions_db` off the async executor: the store lock can wait
    /// behind a busy database, which must not stall other tasks.
    async fn with_suggestions_db_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection, &str) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let api = self.api.clone();
        Ok(tokio::task::spawn_blocking(move || api.with_suggestions_db(f)).await?)
    }

    /// Ask the worker of `provider_id`, or of every suggestions provider, to
    /// publish again, passing the user's `refresh_minutes` hint. Returns how
    /// many workers were notified.
    pub async fn refresh_suggestions(&self, provider_id: Option<&str>) -> usize {
        self.refresh_providers(provider_id, Self::provider_ids())
            .await
    }

    fn provider_ids() -> Vec<String> {
        crate::plugin::suggestions::providers()
            .into_iter()
            .map(|p| p.id)
            .collect()
    }

    async fn refresh_providers(&self, provider_id: Option<&str>, ids: Vec<String>) -> usize {
        let minutes = self
            .with_suggestions_db_blocking(crate::plugin::suggestions::refresh_minutes)
            .await
            .and_then(|minutes| Ok(minutes?))
            .unwrap_or_else(|error| {
                tracing::warn!(target: "plugin.host", error = %error, "suggestions: refresh_minutes unreadable");
                crate::plugin::suggestions::DEFAULT_REFRESH_MINUTES
            });
        self.notify_providers(
            aoe_plugin_api::suggestions::SUGGESTIONS_REFRESH,
            serde_json::json!({ "refresh_minutes": minutes }),
            provider_id,
            ids,
        )
        .await
    }

    /// Send the fix method the provider stored with its current error to that
    /// worker. `None` when the provider has no fix; otherwise whether a live
    /// worker was notified.
    pub async fn run_suggestion_fix(&self, provider_id: &str) -> anyhow::Result<Option<bool>> {
        let provider = provider_id.to_string();
        let method = self
            .with_suggestions_db_blocking(move |conn, profile| {
                crate::plugin::suggestions::fix_method(conn, profile, &provider)
            })
            .await??;
        let Some(method) = method else {
            return Ok(None);
        };
        Ok(Some(
            self.notify_worker(provider_id, &method, serde_json::json!({}))
                .await,
        ))
    }

    /// Providers with a refresh in flight.
    pub fn refreshing_suggestions(&self) -> std::collections::HashSet<String> {
        self.api.refreshing_providers()
    }

    /// Ask every suggestions worker to report its setup checks again.
    /// Returns how many workers were notified.
    pub async fn run_suggestion_checks(&self) -> usize {
        self.notify_providers(
            aoe_plugin_api::suggestions::SUGGESTIONS_CHECKS_RUN,
            serde_json::json!({}),
            None,
            Self::provider_ids(),
        )
        .await
    }

    async fn notify_providers(
        &self,
        method: &str,
        params: Value,
        provider_id: Option<&str>,
        ids: Vec<String>,
    ) -> usize {
        // Providers are off until switched on, and an unreadable switch store
        // notifies nobody.
        let enabled = match self
            .with_suggestions_db_blocking(crate::plugin::suggestions::enabled_providers)
            .await
            .and_then(|enabled| Ok(enabled?))
        {
            Ok(enabled) => enabled,
            Err(error) => {
                tracing::warn!(
                    "suggestions: provider switches unreadable, skipping {method}: {error}"
                );
                return 0;
            }
        };
        let mut sent = 0;
        for id in ids {
            if provider_id.is_some_and(|only| only != id) || !enabled.contains(&id) {
                continue;
            }
            let refresh = method == aoe_plugin_api::suggestions::SUGGESTIONS_REFRESH;
            // Marked first, so a report that races the notification still clears it.
            if refresh {
                self.api.mark_refreshing(&id);
            }
            let notified = self.notify_worker(&id, method, params.clone()).await;
            if refresh && !notified {
                self.api.clear_refreshing(&id);
            }
            sent += usize::from(notified);
        }
        sent
    }

    /// The aggregated UI-state snapshot for the web to render. Read
    /// synchronously off the in-memory store; never awaits a worker.
    pub fn ui_snapshot(&self) -> crate::plugin::ui_state::UiSnapshot {
        self.api.ui_snapshot()
    }

    /// Plugins whose worker used up its restarts.
    pub async fn crashed_workers(&self) -> HashSet<String> {
        self.state.lock().await.crashed.clone()
    }

    /// The worker of each active plugin of `registry` that can be asked now, by plugin id. Every start
    /// has another name. A worker launched from another manifest is asked nothing, so it has none.
    pub async fn worker_names(&self, registry: &PluginRegistry) -> HashMap<String, String> {
        let table = self.state.lock().await;
        let name = |plugin: &super::registry::LoadedPlugin| {
            let worker = table.running.get(plugin.id())?;
            let generation = worker.ui_generation?;
            (worker.manifest_hash == plugin.manifest_hash)
                .then(|| (plugin.id().to_owned(), format!("{}.{generation}", self.id)))
        };
        registry.active().filter_map(name).collect()
    }

    /// The UI mutation counter for one `(plugin, session)` scope. The action
    /// endpoint reads this for the clicked pane's session before forwarding, so
    /// the dashboard can hold that pane's spinner until its re-pushed state
    /// moves the counter off this baseline.
    pub fn ui_revision(&self, plugin_id: &str, session_id: Option<&str>) -> u64 {
        self.api.ui_revision(plugin_id, session_id)
    }

    /// Push a host-originated notification onto the ring (e.g. the auto-update
    /// sweep telling the user an update needs approval). Best-effort.
    pub fn notify_host(
        &self,
        plugin_id: &str,
        tone: crate::plugin::ui_state::Tone,
        title: String,
        body: Option<String>,
    ) {
        self.api.notify_host(plugin_id, tone, title, body);
    }

    /// Push a fire-and-forget JSON-RPC notification (no id, so the worker sends
    /// no reply) to a running worker's stdin. Used to forward a dashboard UI
    /// action (e.g. a pane's "Refresh" button) to the worker method the plugin
    /// named for it. Returns `false` if the plugin has no live worker. The
    /// worker is the trust boundary: it acts only on methods it implements and
    /// ignores the rest (the honest-plugin model, D8).
    pub async fn notify_worker(&self, plugin_id: &str, method: &str, params: Value) -> bool {
        let line = serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params })
            .to_string()
            + "\n";
        let table = self.state.lock().await;
        match table
            .running
            .get(plugin_id)
            .and_then(|w| w.inbound.as_ref())
        {
            Some(tx) => tx.send(WorkerInput::Reliable(line)).is_ok(),
            None => false,
        }
    }

    /// Sends a JSON-RPC request to a running worker and awaits its reply. A worker that is
    /// still starting is waited for until the timeout elapses. A running worker launched from
    /// another manifest than `worker.manifest_hash` gets nothing: the request fails closed,
    /// because it was chosen under a grant that worker does not hold.
    pub async fn request_worker(
        &self,
        worker: WorkerRef<'_>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, WorkerRequestError> {
        let ticket = CallTicket::new(self.pending.next_id());
        self.request_worker_as(&ticket, worker, method, params, timeout, timeout)
            .await
    }

    pub fn next_request_id(&self) -> String {
        self.pending.next_id()
    }

    /// [`Self::request_worker`] with the envelope id of `ticket` (from [`Self::next_request_id`]),
    /// waiting at most `start_wait` for a worker that is still starting. The ticket records the
    /// worker instance the request was queued to.
    pub async fn request_worker_as(
        &self,
        ticket: &CallTicket,
        worker: WorkerRef<'_>,
        method: &str,
        params: Value,
        start_wait: Duration,
        timeout: Duration,
    ) -> Result<Value, WorkerRequestError> {
        let now = RequestInstant::now();
        self.request_worker_until(
            ticket,
            worker,
            method,
            params,
            RequestAdmission::<std::future::Ready<Result<(), WorkerRequestError>>>::WaitUntil(
                now + start_wait.min(timeout),
            ),
            now + timeout,
        )
        .await
    }

    /// Call a reachable worker. Hold validated context through enqueue, never through its reply.
    pub async fn request_active_worker<G>(
        &self,
        worker: WorkerRef<'_>,
        method: &str,
        params: Value,
        deadline: RequestInstant,
        context: impl Future<Output = Result<G, WorkerRequestError>>,
    ) -> Result<Value, WorkerRequestError> {
        let ticket = CallTicket::new(self.pending.next_id());
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => {
                if ticket.queued_to().is_some() {
                    Err(WorkerRequestError::Timeout)
                } else {
                    Err(WorkerRequestError::AdmissionTimeout)
                }
            },
            result = self.request_worker_until(
                &ticket, worker, method, params, RequestAdmission::Active(context), deadline,
            ) => result,
        }
    }

    async fn request_worker_until<G, F: Future<Output = Result<G, WorkerRequestError>>>(
        &self,
        ticket: &CallTicket,
        worker: WorkerRef<'_>,
        method: &str,
        params: Value,
        admission: RequestAdmission<F>,
        deadline: RequestInstant,
    ) -> Result<Value, WorkerRequestError> {
        let id = ticket.id();
        let plugin_id = worker.plugin_id;
        let require_active = matches!(admission, RequestAdmission::Active(_));
        let (generation, inbound, permits) = loop {
            let wait_until = {
                let table = self.state.lock().await;
                let slot = table.running.get(plugin_id);
                if let Some((w, tx)) =
                    slot.and_then(|worker| worker.inbound.as_ref().map(|tx| (worker, tx)))
                {
                    if w.manifest_hash != worker.manifest_hash {
                        return Err(WorkerRequestError::Superseded);
                    }
                    break (w.supervisor_id, tx.clone(), w.request_permits.clone());
                }
                match &admission {
                    RequestAdmission::WaitUntil(start_deadline) => *start_deadline,
                    RequestAdmission::Active(_) if slot.is_some() => {
                        if active_worker_registry(worker).is_none() {
                            return Err(WorkerRequestError::Superseded);
                        }
                        deadline
                    }
                    RequestAdmission::Active(_) => return Err(WorkerRequestError::NoWorker),
                }
            };
            let remaining = wait_until.saturating_duration_since(RequestInstant::now());
            if remaining.is_zero() {
                return Err(WorkerRequestError::NoWorker);
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(50))).await;
        };
        let permit = permits
            .try_acquire_owned()
            .map_err(|_| WorkerRequestError::QueueFull)?;
        let rx = self.pending.register_as(id, plugin_id, generation);
        // A dropped caller must not leave its entry behind.
        let _forget = self.pending.forget_on_drop(id);
        let line =
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                .to_string()
                + "\n";
        // The frame is queued only while the channel is this worker's and the registration is
        // live. EOF retires the registration before the channel is cleared, so a request that
        // lost that race is never handed to the dead worker.
        let request = WorkerInput::Request {
            id: id.to_string(),
            line,
            permit,
            deadline,
            active: require_active.then(|| ActiveRequest {
                plugin_id: plugin_id.to_owned(),
                manifest_hash: worker.manifest_hash.to_owned(),
                generation,
            }),
        };
        let queued = {
            let _context = match admission {
                RequestAdmission::Active(context) => Some(context.await?),
                RequestAdmission::WaitUntil(_) => None,
            };
            let table = self.state.lock().await;
            let _registry = if require_active {
                Some(active_worker_registry(worker).ok_or(WorkerRequestError::Superseded)?)
            } else {
                None
            };
            if RequestInstant::now() >= deadline {
                return Err(if require_active {
                    WorkerRequestError::AdmissionTimeout
                } else {
                    WorkerRequestError::Timeout
                });
            }
            table.running.get(plugin_id).is_some_and(|w| {
                w.inbound.as_ref().is_some_and(|tx| {
                    tx.same_channel(&inbound)
                        && self
                            .pending
                            .send_while_registered(id, || tx.send(request).is_ok())
                })
            })
        };
        if !queued {
            return Err(WorkerRequestError::WorkerGone);
        }
        ticket.set_queued_to(inbound);
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(WorkerRequestError::WorkerGone),
            Err(_) => Err(WorkerRequestError::Timeout),
        }
    }

    /// Emit `plugin.settings.changed` to each plugin whose settings a write
    /// just changed (#2897). Bumps the shared settings revision once, then
    /// sends `{revision, changed_keys}` to each plugin's live worker; a
    /// plugin with no running worker is skipped (it re-reads via `config.get`
    /// when it next starts). Revision-only by design: the settings snapshot is
    /// not inlined (size, secret exposure). Notification failure is logged,
    /// never rolls back the already-committed write.
    pub async fn emit_settings_changed(
        &self,
        changes: &[(String, Vec<String>)],
        project_path: Option<&str>,
    ) {
        if changes.is_empty() {
            return;
        }
        let revision = self.api.bump_settings_revision();
        for (plugin_id, changed_keys) in changes {
            let mut params = serde_json::json!({
                "revision": revision,
                "changed_keys": changed_keys,
            });
            if let Some(path) = project_path {
                params["project_path"] = serde_json::json!(path);
            }
            let delivered = self
                .notify_worker(plugin_id, "plugin.settings.changed", params)
                .await;
            if !delivered {
                tracing::debug!(
                    target: "plugin.host",
                    plugin = %plugin_id,
                    "plugin.settings.changed not delivered (no live worker); config.get is the fallback"
                );
            }
        }
    }

    /// `sessions.list` only exposes the host's own profile, so a session from another profile is
    /// not pushed either.
    pub async fn emit_session_status_changed(&self, change: &StatusChange) {
        self.push_session_event(
            "session.status.changed",
            session_status_changed_params(
                change,
                self.api.start_error(&change.instance_id, change.new),
            ),
            &change.effective_profile,
            false,
        )
        .await;
    }

    /// Same scoping and delivery as [`Self::emit_session_status_changed`], to workers that
    /// target `api_version >= 19`.
    pub async fn emit_session_lifecycle_changed(&self, change: &LifecycleChange) {
        self.push_session_event(
            "session.lifecycle.changed",
            session_lifecycle_changed_params(change),
            &change.effective_profile,
            true,
        )
        .await;
    }

    /// Queue one notification on every opted-in worker's bounded session-event queue, dropping
    /// it for a worker that is not draining. `session_profile` is the session's effective
    /// profile: `sessions.list` only exposes the host's own profile, so a session from another
    /// profile is not pushed either.
    async fn push_session_event(
        &self,
        method: &'static str,
        params: Value,
        session_profile: &str,
        lifecycle: bool,
    ) {
        if crate::session::config::effective_profile(self.api.profile()) != session_profile {
            return;
        }
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        })
        .to_string()
            + "\n";
        let mut table = self.state.lock().await;
        for (plugin_id, worker) in table.running.iter_mut() {
            let Some(queue) = &worker.events_inbound else {
                continue;
            };
            if lifecycle && !worker.lifecycle_events {
                continue;
            }
            match queue.try_send(line.clone()) {
                Ok(()) => {
                    if worker.dropped_events > 0 {
                        tracing::warn!(
                            target: "plugin.host",
                            plugin = %plugin_id,
                            dropped = worker.dropped_events,
                            "worker is draining its session event queue again; events were dropped meanwhile, resync with sessions.list"
                        );
                        worker.dropped_events = 0;
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Only the first drop of a stall is logged; the total follows on recovery.
                    if worker.dropped_events == 0 {
                        tracing::warn!(
                            target: "plugin.host",
                            plugin = %plugin_id,
                            method,
                            "session event dropped: worker is not draining its queue; sessions.list is the fallback"
                        );
                    }
                    worker.dropped_events += 1;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => tracing::debug!(
                    target: "plugin.host",
                    plugin = %plugin_id,
                    method,
                    "session event not delivered (no live worker); sessions.list is the fallback"
                ),
            }
        }
    }

    /// Bring the running worker set in line with the registry: launch a worker
    /// for every active plugin that declares a runtime and has none running,
    /// and tear down any running worker whose plugin is no longer active. Logs
    /// why an enabled-but-inactive plugin (or a failed load) will not launch,
    /// so a boot that starts zero workers is never silent. This is the only
    /// launch path; the daemon calls it at startup and the web enable/disable
    /// handler calls it to recover a worker without a full restart.
    pub async fn start(self: &Arc<Self>, registry: &PluginRegistry) {
        Self::log_start_observability(registry);
        self.reconcile().await;
    }

    /// WARN every registry load error and every runtime-declaring plugin that
    /// is enabled on disk yet inactive, naming the reason. Without this a
    /// stale-grant or host-incompat plugin drops out of the launch set with the
    /// reason buried in `load_errors` (surfaced only in the plugin manager UI),
    /// so the daemon log shows a silent zero-launch. Boot-only: reconcile does
    /// not re-log this on every enable/disable.
    ///
    /// Takes the registry rather than `&self` so the level classification is
    /// unit-testable without standing up a host.
    fn log_start_observability(registry: &PluginRegistry) {
        let all = registry.all();
        tracing::info!(target: "plugin.host",
            total = all.len(),
            active = all.iter().filter(|p| p.active()).count(),
            enabled = all.iter().filter(|p| p.enabled).count(),
            ids = ?all.iter().map(|p| p.id()).collect::<Vec<_>>(),
            "plugin registry loaded"
        );
        for notice in registry.withdrawal_notices() {
            tracing::warn!(target: "plugin.host", "{notice}");
        }
        for err in registry.load_errors() {
            tracing::warn!(
                target: "plugin.host",
                "plugin load error; a worker may not launch: {err}"
            );
        }
        for p in registry.all() {
            if p.manifest.runtime.is_some() && !p.active() {
                let (level, reason) = inactive_launch_diagnostic(p.enabled, p.granted);
                let msg = "plugin declares a runtime but is inactive; not launching a worker";
                // `tracing` resolves the level at the callsite, so the two
                // levels need two macro invocations.
                if level == tracing::Level::DEBUG {
                    tracing::debug!(target: "plugin.host", plugin = %p.id(), reason, "{msg}");
                } else {
                    tracing::warn!(target: "plugin.host", plugin = %p.id(), reason, "{msg}");
                }
            }
        }
    }

    /// Idempotently reconcile the running set against the active plugins of the live registry,
    /// read here because a caller's copy may predate an update that already runs.
    /// Diffs under the table lock, drains torn-down workers into a local vec,
    /// then reaps them after releasing the lock (the escalating reap awaits a
    /// grace period, which must not be held across the mutex, matching
    /// [`PluginHost::shutdown`]).
    pub async fn reconcile(self: &Arc<Self>) {
        let lifecycle = self.lifecycle.lock().await;
        // A marker whose worker is not running is owed to nobody else: pay it
        // before anything launches, so a same-ID reinstall or an uninstalled
        // disabled provider cannot republish behind a later clear.
        let running: HashSet<String> = self.state.lock().await.running.keys().cloned().collect();
        for id in crate::plugin::install::owed_suggestions_cleanups() {
            if !running.contains(&id) {
                self.settle_owed_cleanup(&id, false).await;
            }
        }

        let registry = crate::plugin::registry();
        for id in self.withdrawn_workers(&registry).await {
            self.replace_worker(&id, &registry).await;
        }
        let desired: HashSet<String> = registry
            .active()
            .filter(|p| p.manifest.runtime.is_some())
            .map(|p| p.id().to_string())
            .collect();
        let to_teardown: Vec<(String, RunningWorker)> = {
            let mut table = self.state.lock().await;
            // Forget the crash tombstone for any plugin that is no longer
            // desired (an explicit disable), so an off then on relaunches it.
            table.crashed.retain(|id| desired.contains(id));

            let running_ids: HashSet<String> = table.running.keys().cloned().collect();
            let (to_launch, teardown_ids, truncated) =
                plan_reconcile(&desired, &running_ids, &table.crashed, self.max_workers);

            if truncated {
                tracing::warn!(
                    target: "plugin.host",
                    cap = self.max_workers,
                    "plugin worker concurrency cap reached; some workers not launched"
                );
            }

            let mut drained = Vec::with_capacity(teardown_ids.len());
            for id in teardown_ids {
                if let Some(w) = table.running.remove(&id) {
                    drained.push((id, w));
                }
            }
            for id in to_launch {
                self.launch_locked(&mut table, id);
            }
            drained
        };

        let uninstalled: Vec<String> = to_teardown
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| registry.get(id).is_none())
            .collect();
        self.teardown_workers(to_teardown).await;
        for id in uninstalled {
            self.settle_owed_cleanup(&id, true).await;
        }
        drop(lifecycle);
        if let Err(error) = tokio::task::spawn_blocking(super::page_terminal::stop_undeclared).await
        {
            tracing::warn!(target: "plugin.host", %error, "undeclared page terminal cleanup failed");
        }
    }

    /// Active plugins whose worker still runs a withdrawn version, because its restart after an
    /// update failed.
    async fn withdrawn_workers(&self, registry: &PluginRegistry) -> Vec<String> {
        let featured = match super::featured::FeaturedIndex::load() {
            Ok(featured) => featured,
            Err(e) => {
                tracing::warn!(target: "plugin.host", "could not check workers for withdrawn versions: {e:#}");
                return Vec::new();
            }
        };
        let table = self.state.lock().await;
        let running = registry.active().filter_map(|p| {
            let version = table.running.get(p.id())?.version.as_ref()?;
            // The installed version itself is left to the reload that applies the withdrawal.
            (*version != p.manifest.version && featured.is_revoked(p.id(), version))
                .then(|| p.id().to_string())
        });
        running.collect()
    }

    /// Clear what a plugin gone from the registry published. Runs after its
    /// worker is stopped, so the worker cannot publish again behind the clear.
    async fn forget_suggestions(&self, plugin_id: String) -> bool {
        let api = self.api.clone();
        let id = plugin_id.clone();
        let cleared = tokio::task::spawn_blocking(move || {
            api.with_suggestions_db(|conn, _| {
                crate::plugin::suggestions::forget_publication(conn, &id)
            })
        })
        .await;
        match cleared {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!(
                    target: "plugin.host", plugin = %plugin_id,
                    "could not clear published suggestions: {e}"
                );
                false
            }
            Err(e) => {
                tracing::warn!(
                    target: "plugin.host", plugin = %plugin_id,
                    "clearing published suggestions did not finish: {e}"
                );
                false
            }
        }
    }

    /// Clears what an update owes behind a retired worker, and ends the
    /// installer's obligation only once that clear has succeeded.
    async fn settle_owed_cleanup(&self, plugin_id: &str, spec_changed: bool) {
        let owed = crate::plugin::install::suggestions_cleanup_owed(plugin_id);
        if !(spec_changed || owed) {
            return;
        }
        if self.forget_suggestions(plugin_id.to_string()).await && owed {
            if let Err(e) = crate::plugin::install::finish_suggestions_cleanup(plugin_id) {
                tracing::warn!(
                    target: "plugin.host", plugin = %plugin_id,
                    "could not end the suggestions cleanup obligation: {e}"
                );
            }
        }
    }

    /// Replace one plugin's worker so it runs the build now on disk, clearing its
    /// crash tombstone so an update also retries a crashed worker. Reconcile
    /// alone keeps a running worker, unless its version was withdrawn.
    pub async fn restart_worker(self: &Arc<Self>, plugin_id: &str) {
        let lifecycle = self.lifecycle.lock().await;
        self.replace_worker(plugin_id, &crate::plugin::registry())
            .await;
        drop(lifecycle);
        self.reconcile().await;
    }

    /// For a caller that holds `lifecycle`. A placeholder holds the worker's slot
    /// through teardown, so a shutdown meanwhile is noticed. A plugin `registry`
    /// does not want running stays stopped.
    async fn replace_worker(self: &Arc<Self>, plugin_id: &str, registry: &PluginRegistry) {
        let replaced = {
            let mut table = self.state.lock().await;
            table.crashed.remove(plugin_id);
            table.running.remove(plugin_id).map(|stale| {
                let reservation = table.next_supervisor_id;
                table.next_supervisor_id += 1;
                table.running.insert(
                    plugin_id.to_string(),
                    RunningWorker {
                        supervisor_id: reservation,
                        pid: 0,
                        task: tokio::spawn(async {}),
                        inbound: None,
                        request_permits: new_request_permits(),
                        manifest_hash: String::new(),
                        version: None,
                        ui_generation: None,
                        suggestions_hash: None,
                        events_inbound: None,
                        lifecycle_events: false,
                        dropped_events: 0,
                    },
                );
                (stale, reservation)
            })
        };
        let new_spec = registry.get(plugin_id).and_then(|p| {
            p.manifest
                .suggestions
                .as_ref()
                .map(crate::plugin::suggestions::spec_hash)
        });
        if replaced.is_none() {
            // No worker runs, so nothing can publish behind a clear an update owes.
            self.settle_owed_cleanup(plugin_id, false).await;
        }
        if let Some((stale, reservation)) = replaced {
            let old_spec = stale.suggestions_hash.clone();
            self.teardown_workers(vec![(plugin_id.to_string(), stale)])
                .await;
            // The old worker is fenced now, so it cannot publish behind this clear:
            // what it published under another spec, or that an update still owes
            // a clear for, must not outlive the swap.
            self.settle_owed_cleanup(plugin_id, old_spec != new_spec)
                .await;
            let mut table = self.state.lock().await;
            // A shutdown may have emptied the slot since.
            if table
                .running
                .get(plugin_id)
                .is_some_and(|w| w.supervisor_id == reservation)
            {
                table.running.remove(plugin_id);
                if registry
                    .get(plugin_id)
                    .is_some_and(|p| p.active() && p.manifest.runtime.is_some())
                {
                    self.launch_locked(&mut table, plugin_id.to_string());
                }
            }
        }
    }

    /// Insert a placeholder entry and spawn its supervisor under the held table
    /// lock, so `spawn_once`'s first registration sees the entry (and its
    /// supervisor id) already present.
    fn launch_locked(self: &Arc<Self>, table: &mut WorkerTable, plugin_id: String) {
        if table.running.contains_key(&plugin_id) {
            return;
        }
        let supervisor_id = table.next_supervisor_id;
        table.next_supervisor_id += 1;
        let host = self.clone();
        let id_for_task = plugin_id.clone();
        let task = tokio::spawn(async move {
            host.supervise(id_for_task, supervisor_id).await;
        });
        table.running.insert(
            plugin_id,
            RunningWorker {
                supervisor_id,
                pid: 0,
                task,
                inbound: None,
                request_permits: new_request_permits(),
                manifest_hash: String::new(),
                version: None,
                ui_generation: None,
                suggestions_hash: None,
                events_inbound: None,
                lifecycle_events: false,
                dropped_events: 0,
            },
        );
    }

    /// Abort each supervisor, retire its UI generation, and reap its group.
    /// Reaps in parallel and off the table lock; each ends once its group is gone,
    /// so join_all costs at most one [`reap_grace`]. Aborting the task, and waiting
    /// for it to stop, keeps it from respawning or signalling the worker we are
    /// about to reap.
    async fn teardown_workers(&self, workers: Vec<(String, RunningWorker)>) {
        futures_util::future::join_all(workers.into_iter().map(|(plugin_id, w)| async move {
            w.task.abort();
            if let Err(error) = w.task.await {
                if !error.is_cancelled() {
                    tracing::warn!(target: "plugin.host", plugin = %plugin_id, %error, "worker supervisor failed during teardown");
                }
            }
            self.pending.fail_worker(&plugin_id, w.supervisor_id);
            if let Some(generation) = w.ui_generation {
                self.api.clear_ui(&plugin_id, generation);
            }
            if w.pid != 0 {
                worker::reap_group_escalating(w.pid, reap_grace()).await;
            }
            if let Some(rpc) = &self.session_rpc {
                rpc.worker_stopped(&plugin_id).await;
            }
            tracing::debug!(target: "plugin.host", plugin = %plugin_id, "stopped plugin worker");
        }))
        .await;
    }

    /// Remove this supervisor's entry only if it still owns the slot. A stale
    /// supervisor (its worker torn down, the plugin relaunched under a new id)
    /// must not remove the newer entry.
    async fn remove_if_current(&self, plugin_id: &str, supervisor_id: u64) {
        let mut table = self.state.lock().await;
        if table
            .running
            .get(plugin_id)
            .is_some_and(|w| w.supervisor_id == supervisor_id)
        {
            table.running.remove(plugin_id);
        }
    }

    /// Give-up transition: if this supervisor still owns the slot, remove it and
    /// record the crash tombstone atomically, so a concurrent reconcile never
    /// sees the slot free without the tombstone (which would spuriously
    /// relaunch). Returns whether this supervisor was still current.
    async fn mark_crashed_and_remove_if_current(
        &self,
        plugin_id: &str,
        supervisor_id: u64,
    ) -> bool {
        let mut table = self.state.lock().await;
        let current = table
            .running
            .get(plugin_id)
            .is_some_and(|w| w.supervisor_id == supervisor_id);
        if current {
            table.running.remove(plugin_id);
            table.crashed.insert(plugin_id.to_string());
        }
        current
    }

    /// Drive one plugin's worker: spawn, serve, respawn within budget.
    /// `supervisor_id` is this task's slot identity; every table write it makes
    /// is gated on it so a stale supervisor cannot disturb a newer entry.
    async fn supervise(self: Arc<Self>, plugin_id: String, supervisor_id: u64) {
        let mut restarts: Vec<Instant> = Vec::new();
        loop {
            match self.spawn_once(&plugin_id, supervisor_id).await {
                Ok(()) => {}
                Err(e) if e.is::<WorkerPublicationBusy>() => {
                    self.remove_if_current(&plugin_id, supervisor_id).await;
                    super::request_registry_reload();
                    return;
                }
                Err(e) => {
                    tracing::error!(
                        target: "plugin.host",
                        plugin = %plugin_id,
                        "failed to launch plugin worker: {e:#}"
                    );
                    // Drop the entry so a dead worker does not count against the
                    // concurrency cap or block a later retry.
                    self.remove_if_current(&plugin_id, supervisor_id).await;
                    return;
                }
            }
            let now = Instant::now();
            restarts.retain(|t| now.duration_since(*t) < RESPAWN_WINDOW);
            restarts.push(now);
            if restarts.len() > MAX_RESPAWNS {
                tracing::error!(
                    target: "plugin.host",
                    plugin = %plugin_id,
                    "plugin worker exceeded respawn budget ({MAX_RESPAWNS} in {}s); giving up",
                    RESPAWN_WINDOW.as_secs()
                );
                // Tombstone it so an unrelated reconcile does not revive a
                // crash-looping plugin, and surface the give-up to the dashboard
                // (the log alone was invisible in #2769). Only if still current.
                if self
                    .mark_crashed_and_remove_if_current(&plugin_id, supervisor_id)
                    .await
                {
                    self.notify_host(
                        &plugin_id,
                        crate::plugin::ui_state::Tone::Danger,
                        "Plugin worker stopped".to_string(),
                        Some(format!(
                            "The worker crashed more than {MAX_RESPAWNS} times in {}s and will not restart until the plugin is disabled and re-enabled.",
                            RESPAWN_WINDOW.as_secs()
                        )),
                    );
                }
                return;
            }
            tracing::warn!(
                target: "plugin.host",
                plugin = %plugin_id,
                "plugin worker exited; respawning"
            );
        }
    }

    /// Spawn the worker process once and run its protocol loop until it exits.
    /// Resolution and the granted-capability list are recomputed from the live
    /// registry each spawn so an enable/disable/regrant between restarts is
    /// honored.
    async fn spawn_once(&self, plugin_id: &str, supervisor_id: u64) -> Result<()> {
        let registry = super::registry();
        let plugin = registry
            .get(plugin_id)
            .filter(|p| p.active())
            .ok_or_else(|| anyhow::anyhow!("plugin {plugin_id} is no longer active"))?;
        let node_env = if super::needs_node(&plugin.manifest) {
            tokio::task::spawn_blocking(super::node_env).await?
        } else {
            super::NodeEnv::new()
        };
        let publication = if plugin.builtin() {
            None
        } else {
            let registry = registry.clone();
            let id = plugin_id.to_owned();
            Some(
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let publication = super::install::try_hold_installed_tree(&id)?
                        .ok_or(WorkerPublicationBusy)?;
                    super::install::check_recovery_evidence()
                        .context("external plugin worker launch fenced pending manual recovery")?;
                    super::run_files::check_approved(&id)?;
                    let plugin = registry.get(&id).context("plugin not in registry")?;
                    anyhow::ensure!(
                        plugin.dir.as_deref() == Some(super::plugins_dir()?.join(&id).as_path())
                            && registry.same_installed_tree(plugin)
                            && super::install::installed_manifest(&id)
                                .is_some_and(|(_, hash)| hash == plugin.manifest_hash),
                        "plugin {id} changed before its worker could start"
                    );
                    Ok(publication)
                })
                .await??,
            )
        };
        let granted: Vec<String> = plugin
            .manifest
            .capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        let session_status = wants_session_status(plugin.manifest.api_version, &granted);
        let manifest_hash = plugin.manifest_hash.clone();
        let session_lifecycle = wants_session_lifecycle(plugin.manifest.api_version, &granted);
        let ui_contributions: HashSet<(UiSlot, String)> = plugin
            .manifest
            .ui
            .iter()
            .map(|u| (u.slot, u.id.clone()))
            .collect();
        let deep_link_pages: HashSet<String> = plugin
            .manifest
            .ui
            .iter()
            .filter(|u| u.slot == UiSlot::Page && u.deep_link)
            .map(|u| u.id.clone())
            .collect();

        let launch = resolve_launch(plugin, &OsLaunchResolver::new(node_env.clone()))?;
        let prepared = self.sandbox.prepare(&launch)?;

        let worker_id = uuid::Uuid::new_v4().to_string();
        let log_path = worker_logs::log_path(&self.workers_dir, plugin_id, &worker_id)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("open worker log {}", log_path.display()))?;

        let mut cmd = tokio::process::Command::new(&prepared.program);
        cmd.args(&prepared.args)
            .current_dir(&prepared.cwd)
            .env("AOE_PLUGIN_WORKER_ID", &worker_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .kill_on_drop(true);
        cmd.envs(node_env);
        for (k, v) in &prepared.env {
            cmd.env(k, v);
        }
        // New session so the worker and any helpers it forks share one process
        // group, reapable in one signal.
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid().map_err(std::io::Error::other)?;
                Ok(())
            });
        }
        crate::process::close_descriptors_on_exec(cmd.as_std_mut());

        let spawned = (|| -> Result<_> {
            if !plugin.builtin() {
                super::install::check_recovery_evidence()
                    .context("external plugin worker launch fenced pending manual recovery")?;
                anyhow::ensure!(
                    plugin.validation == ValidationState::Dev
                        || !super::featured::FeaturedIndex::load()?
                            .is_revoked(plugin_id, &plugin.manifest.version),
                    "plugin {plugin_id} was withdrawn before its worker could start"
                );
            }
            let live = super::hold_registry();
            anyhow::ensure!(
                live.as_ref()
                    .and_then(|r| r.get(plugin_id))
                    .is_some_and(|p| {
                        p.active()
                            && p.manifest_hash == plugin.manifest_hash
                            && p.dir == plugin.dir
                            && p.validation == plugin.validation
                    }),
                "plugin {plugin_id} changed before its worker could start"
            );
            cmd.spawn()
                .with_context(|| format!("spawn worker for {plugin_id}"))
        })();
        drop(publication);
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                // Keep the previous log as the newest one rather than an empty file.
                _ = std::fs::remove_file(&log_path);
                return Err(e);
            }
        };
        worker_logs::prune_plugin(
            &self.workers_dir,
            plugin_id,
            &log_path,
            worker_logs::KEEP_PER_PLUGIN,
        );
        let pid = child.id().unwrap_or(0);
        let started = Instant::now();

        let stdin = child.stdin.take().context("worker stdin missing")?;
        let stdout = child.stdout.take().context("worker stdout missing")?;

        // One task owns stdin; both the RPC response path and host-initiated
        // pushes (notify_worker) feed it through this channel, so there is a
        // single writer. Registered in `running` so notify_worker can reach it.
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<WorkerInput>();
        let (status_tx, status_rx) = mpsc::channel::<String>(EVENT_QUEUE_CAP);
        let status_tx = session_status.then_some(status_tx);
        let writer = tokio::spawn(write_stdin(
            stdin,
            inbound_rx,
            status_rx,
            self.pending.clone(),
        ));
        // A fresh UI generation per spawn: every ui.state.* write the worker
        // makes is stamped with it, so once this generation is retired below a
        // late write cannot resurrect state, and an instant respawn owns a new
        // generation that this worker's cleanup will not touch.
        let ui_generation = self.api.begin_ui_generation(plugin_id);

        // Register pid, inbound, and generation under the lock, but only if this
        // supervisor still owns the slot. If a reconcile tore the slot down
        // between spawn and here, do not leak the child: reap it and bail.
        // ponytail: spawn is not held under the lock, so this narrow window can
        // spawn then reap a child; kill_on_drop plus this explicit reap covers
        // the direct child, and the worker forks no process group in practice.
        // Hold under the same lock only if a forking worker ever needs the group
        // reaped in every race.
        let accepted = {
            let mut table = self.state.lock().await;
            match table.running.get_mut(plugin_id) {
                Some(w) if w.supervisor_id == supervisor_id => {
                    // Before the channel is visible, so no request reaches this worker while
                    // its generation still reads as ended.
                    self.pending.reopen(plugin_id, supervisor_id);
                    w.pid = pid;
                    w.inbound = Some(inbound_tx.clone());
                    w.request_permits = new_request_permits();
                    w.manifest_hash = manifest_hash.clone();
                    w.version = (plugin.validation != ValidationState::Dev)
                        .then(|| plugin.manifest.version.clone());
                    w.ui_generation = Some(ui_generation);
                    w.suggestions_hash = plugin
                        .manifest
                        .suggestions
                        .as_ref()
                        .map(crate::plugin::suggestions::spec_hash);
                    w.events_inbound = status_tx;
                    w.lifecycle_events = session_lifecycle;
                    true
                }
                _ => false,
            }
        };
        if !accepted {
            writer.abort();
            self.api.clear_ui(plugin_id, ui_generation);
            if pid != 0 {
                worker::reap_group_escalating(pid, reap_grace()).await;
            }
            if let Err(error) = child.wait().await {
                tracing::warn!(target: "plugin.host", plugin = %plugin_id, %error, "failed to reap unregistered worker");
            }
            anyhow::bail!("plugin {plugin_id} worker slot was torn down before registration");
        }

        tracing::info!(
            target: "plugin.host",
            plugin = %plugin_id,
            pid,
            program = %prepared.program.display(),
            "launched plugin worker"
        );
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: plugin_id.to_string(),
            granted_capabilities: granted,
            ui_contributions,
            deep_link_pages,
            ui_generation,
            suggestions_spec: plugin.manifest.suggestions.clone(),
        });
        serve_connection(
            &self.api,
            &ctx,
            stdout,
            inbound_tx,
            self.session_rpc.as_ref(),
            &self.work,
            HostRequests {
                pending: &self.pending,
                generation: supervisor_id,
            },
        )
        .await;
        // Serving ended; stop accepting host-initiated pushes and tear down the
        // stdin writer so it does not outlive the worker. Only if still current,
        // so a stale supervisor cannot blank a newer entry's channel.
        {
            let mut table = self.state.lock().await;
            if let Some(w) = table.running.get_mut(plugin_id) {
                if w.supervisor_id == supervisor_id {
                    w.inbound = None;
                    w.events_inbound = None;
                    w.lifecycle_events = false;
                    w.ui_generation = None;
                }
            }
        }
        self.pending.fail_worker(plugin_id, supervisor_id);
        writer.abort();

        // The worker closed its stdout (exited or crashed). Drop this generation's
        // UI state, sparing a newer worker's. Then reap the group and pause, so a
        // crashing worker is not respawned at once. Both come before the wait, as
        // the unreaped child keeps its pid reserved.
        self.api.clear_ui(plugin_id, ui_generation);
        if pid != 0 {
            tokio::join!(
                worker::reap_group_escalating(pid, reap_grace()),
                tokio::time::sleep(reap_grace()),
            );
        }
        let uptime_s = started.elapsed().as_secs();
        match child.wait().await {
            Ok(status) if status.success() => {
                tracing::info!(target: "plugin.host", plugin = %plugin_id, pid, ?status, uptime_s, "plugin worker exited");
            }
            Ok(status) => {
                tracing::warn!(target: "plugin.host", plugin = %plugin_id, pid, ?status, uptime_s, "plugin worker exited");
            }
            Err(error) => {
                tracing::warn!(target: "plugin.host", plugin = %plugin_id, pid, %error, uptime_s, "plugin worker exit status unavailable");
            }
        }
        Ok(())
    }

    /// Reap every running worker. Called on daemon shutdown.
    pub async fn shutdown(&self) {
        // Drain under the lock, then reap without holding it: the escalating
        // reap awaits a grace period, and we must not hold the table lock
        // across that await. Reuses the same teardown path as reconcile.
        let workers: Vec<_> = self.state.lock().await.running.drain().collect();
        self.teardown_workers(workers).await;
    }
}

/// Pure diff for [`PluginHost::reconcile`]: given the desired active-runtime
/// set, the currently-running ids, the crash tombstones, and the worker cap,
/// decide what to launch and what to tear down. Returns `(to_launch,
/// to_teardown, truncated)` with both lists sorted for determinism; `truncated`
/// is true when the cap left one or more launch candidates unstarted. Kept free
/// of the lock and process side effects so it is unit-testable in isolation.
fn plan_reconcile(
    desired: &HashSet<String>,
    running_ids: &HashSet<String>,
    crashed: &HashSet<String>,
    cap: usize,
) -> (Vec<String>, Vec<String>, bool) {
    let mut to_teardown: Vec<String> = running_ids.difference(desired).cloned().collect();
    to_teardown.sort();

    let mut candidates: Vec<String> = desired
        .iter()
        .filter(|id| !running_ids.contains(*id) && !crashed.contains(*id))
        .cloned()
        .collect();
    candidates.sort();

    let remaining = running_ids.len() - to_teardown.len();
    let slots = cap.saturating_sub(remaining);
    let truncated = candidates.len() > slots;
    let to_launch: Vec<String> = candidates.into_iter().take(slots).collect();
    (to_launch, to_teardown, truncated)
}

/// Writes every queued frame to the worker's stdin. Dequeuing is the commit point: a request
/// whose caller already gave up is skipped, but one being written cannot be retracted.
async fn write_stdin(
    mut stdin: impl AsyncWrite + Unpin,
    mut inbound_rx: mpsc::UnboundedReceiver<WorkerInput>,
    mut status_rx: mpsc::Receiver<String>,
    pending: Arc<PendingRequests>,
) {
    loop {
        // RPC responses first, so a burst of lossy status events never delays one.
        let line = tokio::select! {
            biased;
            Some(input) = inbound_rx.recv() => match input {
                WorkerInput::Reliable(line) => line,
                WorkerInput::Request { id, line, permit, deadline, active } => {
                    drop(permit);
                    if RequestInstant::now() >= deadline || !pending.is_registered(&id) {
                        continue;
                    }
                    if let Some(active) = active {
                        let worker = WorkerRef { plugin_id: &active.plugin_id, manifest_hash: &active.manifest_hash };
                        let Some(_registry) = active_worker_registry(worker) else {
                            pending.resolve(worker.plugin_id, active.generation, protocol::WorkerReply {
                                id, outcome: Err(WorkerRequestError::Superseded),
                            });
                            continue;
                        };
                        if RequestInstant::now() >= deadline || !pending.is_registered(&id) {
                            continue;
                        }
                    }
                    line
                }
            },
            Some(line) = status_rx.recv() => line,
            else => break,
        };
        if stdin.write_all(line.as_bytes()).await.is_err() {
            break; // worker closed stdin; nothing more to send.
        }
    }
}

/// The host requests waiting on one worker instance, by its supervisor generation.
struct HostRequests<'a> {
    pending: &'a Arc<PendingRequests>,
    generation: u64,
}

impl HostRequests<'_> {
    /// No reply can arrive any more: wake the waiters now instead of at their timeout.
    fn fail(&self, plugin_id: &str) {
        self.pending.fail_worker(plugin_id, self.generation);
    }
}

/// Read JSON-RPC requests from a worker's stdout, dispatch each through the
/// capability-gated host API, and write the response to its stdin. Returns when
/// the worker closes stdout or sends an unparseable line (fatal).
async fn serve_connection(
    api: &Arc<HostApiState>,
    ctx: &Arc<PluginRpcContext>,
    stdout: tokio::process::ChildStdout,
    stdin: mpsc::UnboundedSender<WorkerInput>,
    session_rpc: Option<&Arc<dyn SessionRpc>>,
    work: &crate::runtime_work::RuntimeWork,
    requests: HostRequests<'_>,
) {
    let mut lines = BufReader::new(stdout).lines();
    // Unbounded line read: per the honest model (D8) the worker is cooperative,
    // not adversarial, so a malicious oversized line is out of scope here; an
    // OS-level sandbox backend is where that ceiling belongs.
    // Session RPCs run concurrently so a slow one (waiting on a worker launch) never keeps the
    // loop from reading the worker's replies to host-initiated requests, which that same launch
    // may be waiting on. Every other method runs one at a time in the order the worker sent it,
    // so pipelined writes such as `plugin.storage.set` for one key keep their order. Each
    // response carries its request id, so completion order is free.
    // Session RPCs past the concurrency cap wait in `backlog`; reading never stops for them.
    // After EOF or a fatal line nothing more is read and everything already accepted still
    // runs, even once the worker's stdin is gone.
    let mut inflight: FuturesUnordered<WorkerCall<'_>> = FuturesUnordered::new();
    let mut backlog: VecDeque<WorkerCall<'_>> = VecDeque::new();
    let mut lane: Option<WorkerCall<'_>> = None;
    let mut lane_queue: VecDeque<WorkerCall<'_>> = VecDeque::new();
    let mut reading = true;
    let mut can_write = true;
    let respond = |can_write: &mut bool, line: String| {
        if *can_write && stdin.send(WorkerInput::Reliable(line)).is_err() {
            *can_write = false;
        }
    };
    loop {
        while inflight.len() < MAX_INFLIGHT_WORKER_RPCS {
            match backlog.pop_front() {
                Some(call) => inflight.push(call),
                None => break,
            }
        }
        if lane.is_none() {
            lane = lane_queue.pop_front();
        }
        if !reading && inflight.is_empty() && lane.is_none() {
            return;
        }
        let line = tokio::select! {
            Some(response) = inflight.next(), if !inflight.is_empty() => {
                if let Some(response) = response {
                    respond(&mut can_write, response);
                }
                continue;
            }
            response = async { lane.as_mut().expect("guarded").await }, if lane.is_some() => {
                lane = None;
                if let Some(response) = response {
                    respond(&mut can_write, response);
                }
                continue;
            }
            line = lines.next_line(), if reading => match line {
                Ok(Some(line)) => line,
                Ok(None) => {
                    // EOF: no reply can arrive any more, so waiters on this worker fail now
                    // instead of at their timeout while accepted calls finish.
                    reading = false;
                    requests.fail(&ctx.plugin_id);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(target: "plugin.host", plugin = %ctx.plugin_id, "worker read error: {e}");
                    reading = false;
                    requests.fail(&ctx.plugin_id);
                    continue;
                }
            },
        };
        if let Some(reply) = protocol::parse_worker_reply(&line) {
            if !requests
                .pending
                .resolve(&ctx.plugin_id, requests.generation, reply)
            {
                tracing::debug!(
                    target: "plugin.host",
                    plugin = %ctx.plugin_id,
                    "dropped a worker reply that matches no pending host request"
                );
            }
            continue;
        }
        let request = match protocol::parse_request(&line) {
            Ok(Some(req)) => req,
            Ok(None) => continue, // blank line
            Err(e) => {
                // A malformed line is a protocol violation; answer with a parse
                // error (best effort) and stop reading from this worker.
                let resp =
                    RpcResponse::error(Value::Null, codes::PARSE_ERROR, e.to_string()).to_line();
                respond(&mut can_write, resp);
                reading = false;
                requests.fail(&ctx.plugin_id);
                continue;
            }
        };

        // The JSON parsed; now check the JSON-RPC envelope. A well-formed JSON
        // object with the wrong shape is an invalid request, distinct from
        // malformed JSON (PARSE_ERROR above). This message is rejected; the
        // connection continues.
        let method = match request.validate_envelope() {
            Ok(m) => m.to_string(),
            Err(msg) => {
                let id = request.id.clone().unwrap_or(Value::Null);
                let resp = RpcResponse::error(id, codes::INVALID_REQUEST, msg).to_line();
                respond(&mut can_write, resp);
                continue;
            }
        };

        let invocation_api = api.clone();
        let invocation_ctx = ctx.clone();
        let invocation_rpc = session_rpc.cloned();
        let plugin_id = ctx.plugin_id.clone();
        let params = request.params;
        let method_log = method.clone();
        let request_id = request.id;
        let confirm = method == aoe_plugin_api::MCP_CONFIRM_METHOD;
        let held = (requests.pending.clone(), requests.generation);
        let concurrent = confirm
            || session_rpc::handles(&method)
            || crate::plugin::suggestions_rpc::handles(&method)
            || {
                #[cfg(test)]
                {
                    method == TEST_HOLD_METHOD
                }
                #[cfg(not(test))]
                {
                    false
                }
            };
        let queue = if concurrent {
            &mut backlog
        } else {
            &mut lane_queue
        };
        queue.push_back(Box::pin(async move {
            // Bound the dispatch future before it crosses the supervised work wrappers.
            let invocation = Box::pin(async move {
                #[cfg(test)]
                if method == TEST_HOLD_METHOD {
                    TEST_HOLD.acquire().await.unwrap().forget();
                    return Ok(serde_json::json!({ "held": true }));
                }
                if confirm {
                    invocation_ctx.require(aoe_plugin_api::MCP_CONFIRM_CAPABILITY)?;
                    let rpc = invocation_rpc.as_ref().ok_or_else(|| {
                        crate::plugin::host_api::DispatchError::with_kind(
                            codes::SERVICE_UNAVAILABLE,
                            "service_unavailable",
                            "the daemon has no user to ask",
                        )
                    })?;
                    let (pending, generation) = held;
                    let plugin = invocation_ctx.plugin_id.clone();
                    let held = |id: &str| pending.held_by(id, &plugin, generation);
                    return rpc.ask_user().confirm(&plugin, &held, &params).await;
                }
                if crate::plugin::suggestions_rpc::handles(&method) {
                    match invocation_api.suggestions_rpc() {
                        Some(rpc) => rpc.call(&invocation_ctx, &method, &params).await,
                        None => {
                            let unavailable = crate::plugin::host_api::DispatchError::with_kind(
                                codes::SERVICE_UNAVAILABLE,
                                "service_unavailable",
                                "suggestions service is not available in this host",
                            );
                            match crate::plugin::suggestions_rpc::required_capability(&method) {
                                Some(cap) => invocation_ctx.require(cap).and(Err(unavailable)),
                                None => Err(unavailable),
                            }
                        }
                    }
                } else if session_rpc::handles(&method) {
                    match invocation_rpc {
                        Some(rpc) => rpc.call(&invocation_ctx, &method, &params).await,
                        None => {
                            let unavailable = crate::plugin::host_api::DispatchError::with_kind(
                                codes::SERVICE_UNAVAILABLE,
                                "service_unavailable",
                                "session service is not available in this host",
                            );
                            match session_rpc::required_capability(&method) {
                                Some(cap) => invocation_ctx.require(cap).and(Err(unavailable)),
                                None => Err(unavailable),
                            }
                        }
                    }
                } else {
                    #[cfg(test)]
                    let _lane = {
                        let probe = LaneProbe::enter();
                        tokio::task::yield_now().await;
                        probe
                    };
                    tokio::task::spawn_blocking(move || {
                        dispatch(&invocation_api, &invocation_ctx, &method, &params)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(target: "plugin.host", %error, "host dispatch task failed");
                        Err(crate::plugin::host_api::DispatchError::internal(
                            "host dispatch task failed",
                        ))
                    })
                }
            });
            let outcome = work.run("plugin.rpc", invocation).await;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(crate::runtime_work::RuntimeWorkError::ShuttingDown) => {
                    Err(crate::plugin::host_api::DispatchError::with_kind(
                        codes::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        "daemon is shutting down",
                    ))
                }
                Err(crate::runtime_work::RuntimeWorkError::Interrupted) => Err(
                    crate::plugin::host_api::DispatchError::internal("host dispatch task failed"),
                ),
            };
            match &outcome {
                Ok(_) => tracing::trace!(
                    target: "plugin.host", plugin = %plugin_id, method = %method_log,
                    "worker rpc ok"
                ),
                Err(error) => tracing::warn!(
                    target: "plugin.host", plugin = %plugin_id, method = %method_log,
                    code = error.code, "worker rpc rejected: {}", error.message
                ),
            }
            let id = request_id?;
            let response = match outcome {
                Ok(result) => RpcResponse::success(id, result),
                Err(error) => {
                    RpcResponse::error_with_data(id, error.code, error.message, error.data)
                }
            };
            Some(response.to_line())
        }));
    }
}

#[cfg(any(test, debug_assertions))]
impl PluginHost {
    /// Registers a fake worker and returns the receiver of its session-event queue. `None` models a
    /// plugin that did not opt in, so the receiver never gets a line.
    pub async fn register_test_worker(
        &self,
        plugin_id: &str,
        event_capacity: Option<usize>,
    ) -> mpsc::Receiver<String> {
        self.register_fake_worker(plugin_id, event_capacity, false)
            .await
    }

    /// [`Self::register_test_worker`] for a worker that also opted into lifecycle events.
    pub async fn register_lifecycle_test_worker(
        &self,
        plugin_id: &str,
        event_capacity: usize,
    ) -> mpsc::Receiver<String> {
        self.register_fake_worker(plugin_id, Some(event_capacity), true)
            .await
    }

    async fn register_fake_worker(
        &self,
        plugin_id: &str,
        event_capacity: Option<usize>,
        lifecycle_events: bool,
    ) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel(event_capacity.unwrap_or(1));
        let mut table = self.state.lock().await;
        let supervisor_id = table.next_supervisor_id;
        table.next_supervisor_id += 1;
        table.running.insert(
            plugin_id.to_string(),
            RunningWorker {
                supervisor_id,
                pid: 0,
                task: tokio::spawn(async {}),
                inbound: None,
                request_permits: new_request_permits(),
                manifest_hash: String::new(),
                version: None,
                ui_generation: None,
                suggestions_hash: None,
                events_inbound: event_capacity.map(|_| tx),
                lifecycle_events,
                dropped_events: 0,
            },
        );
        rx
    }

    /// Publishes session-scoped UI entries as the plugin's live worker would.
    pub fn set_test_ui_entries(
        &self,
        plugin_id: &str,
        session_id: &str,
        entries: &[(UiSlot, &str, Value)],
    ) {
        self.api
            .set_ui_entries_for_test(plugin_id, session_id, entries);
    }

    /// Answers the host request in `frame` as the worker registered for `plugin_id` would.
    pub async fn answer_test_request(
        &self,
        plugin_id: &str,
        frame: &str,
        outcome: Result<Value, WorkerRequestError>,
    ) -> bool {
        let id = serde_json::from_str::<Value>(frame).expect("a JSON-RPC frame")["id"]
            .as_str()
            .expect("a string request id")
            .to_string();
        let generation = self.state.lock().await.running[plugin_id].supervisor_id;
        self.pending.resolve(
            plugin_id,
            generation,
            crate::plugin::protocol::WorkerReply { id, outcome },
        )
    }

    /// Registers a fake worker launched from `manifest_hash` and returns what the host writes
    /// to its stdin.
    pub async fn register_test_inbound(
        &self,
        plugin_id: &str,
        manifest_hash: &str,
    ) -> mpsc::UnboundedReceiver<WorkerInput> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut table = self.state.lock().await;
        let supervisor_id = table.next_supervisor_id;
        table.next_supervisor_id += 1;
        table.running.insert(
            plugin_id.to_string(),
            RunningWorker {
                supervisor_id,
                pid: 0,
                task: tokio::spawn(async {}),
                inbound: Some(tx),
                request_permits: new_request_permits(),
                manifest_hash: manifest_hash.to_string(),
                version: None,
                ui_generation: None,
                suggestions_hash: None,
                events_inbound: None,
                lifecycle_events: false,
                dropped_events: 0,
            },
        );
        rx
    }

    /// A worker that records every line the host writes to its stdin.
    #[cfg(test)]
    pub(crate) async fn register_inbound_test_worker(
        &self,
        plugin_id: &str,
    ) -> mpsc::UnboundedReceiver<WorkerInput> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut table = self.state.lock().await;
        let supervisor_id = table.next_supervisor_id;
        table.next_supervisor_id += 1;
        table.running.insert(
            plugin_id.to_string(),
            RunningWorker {
                supervisor_id,
                pid: 0,
                task: tokio::spawn(async {}),
                inbound: Some(tx),
                request_permits: new_request_permits(),
                manifest_hash: String::new(),
                version: None,
                ui_generation: None,
                suggestions_hash: None,
                events_inbound: None,
                lifecycle_events: false,
                dropped_events: 0,
            },
        );
        rx
    }

    /// Publishes a new stdin channel for `plugin_id` under the same supervisor, as an automatic
    /// restart does.
    #[cfg(test)]
    pub(crate) async fn replace_test_inbound(
        &self,
        plugin_id: &str,
    ) -> mpsc::UnboundedReceiver<WorkerInput> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut table = self.state.lock().await;
        let worker = table.running.get_mut(plugin_id).unwrap();
        worker.inbound = Some(tx);
        worker.request_permits = new_request_permits();
        rx
    }

    /// Status events dropped for `plugin_id` since it last accepted one.
    #[cfg(test)]
    pub(crate) async fn dropped_events(&self, plugin_id: &str) -> Option<u64> {
        let table = self.state.lock().await;
        table.running.get(plugin_id).map(|w| w.dropped_events)
    }

    /// Whether `plugin_id` opted into status events.
    #[cfg(test)]
    pub(crate) async fn has_event_queue(&self, plugin_id: &str) -> bool {
        let table = self.state.lock().await;
        table
            .running
            .get(plugin_id)
            .is_some_and(|w| w.events_inbound.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::host_api::PluginRpcContext;
    use crate::session::lifecycle::LifecycleKind;
    use crate::session::status_change::StatusChange;
    use crate::session::Status;
    use serde_json::json;

    fn status_change(old: Status, new: Status) -> StatusChange {
        StatusChange {
            instance_id: "sess-1".to_string(),
            instance_title: "My session".to_string(),
            effective_profile: "default".to_string(),
            old,
            new,
            at: crate::time::Timestamp::parse_rfc3339("2026-10-03T12:00:00Z").unwrap(),
            publication_fence: crate::session::status_change::PublicationFence::capture(),
            restores_prior: false,
            boot_seed: false,
        }
    }

    fn lifecycle_change(kind: LifecycleKind, profile: &str) -> LifecycleChange {
        let summary = json!({
            "id": "sess-1",
            "title": "My session",
            "project_path": "/work/a",
            "tool": "claude",
            "status": "Idle",
            "archived": false,
            "snoozed": false,
            "trashed": false,
            "workspace_repos": [{ "source_path": "/work/a", "branch": "main" }],
            "worktree": {
                "branch": "feature/x",
                "main_repo_path": "/work/a",
                "managed_by_aoe": true
            }
        });
        LifecycleChange {
            session_id: "sess-1".to_string(),
            effective_profile: profile.to_string(),
            kind,
            at: crate::time::Timestamp::parse_rfc3339("2026-10-05T12:00:00Z").unwrap(),
            summary: (kind != LifecycleKind::Deleted).then_some(summary),
        }
    }

    #[test]
    fn session_lifecycle_gating() {
        let caps = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases = [
            (19, caps(&["runtime.worker", "session.read"]), true),
            (18, caps(&["runtime.worker", "session.read"]), false),
            (14, caps(&["runtime.worker", "session.read"]), false),
            (19, caps(&["runtime.worker"]), false),
        ];
        for (api_version, granted, want) in cases {
            assert_eq!(
                wants_session_lifecycle(api_version, &granted),
                want,
                "api_version={api_version} granted={granted:?}"
            );
        }
    }

    #[test]
    fn session_lifecycle_params_carry_the_sessions_list_entry() {
        let created =
            session_lifecycle_changed_params(&lifecycle_change(LifecycleKind::Created, "default"));
        assert_eq!(
            created,
            json!({
                "session_id": "sess-1",
                "kind": "created",
                "at": "2026-10-05T12:00:00+00:00",
                "summary": {
                    "id": "sess-1",
                    "title": "My session",
                    "project_path": "/work/a",
                    "tool": "claude",
                    "status": "Idle",
                    "archived": false,
                    "snoozed": false,
                    "trashed": false,
                    "workspace_repos": [{ "source_path": "/work/a", "branch": "main" }],
                    "worktree": {
                        "branch": "feature/x",
                        "main_repo_path": "/work/a",
                        "managed_by_aoe": true
                    }
                }
            })
        );

        let deleted =
            session_lifecycle_changed_params(&lifecycle_change(LifecycleKind::Deleted, "default"));
        assert_eq!(
            deleted,
            json!({
                "session_id": "sess-1",
                "kind": "deleted",
                "at": "2026-10-05T12:00:00+00:00",
            }),
            "a deleted session carries no summary"
        );
    }

    const STALL_DEADLINE: Duration = Duration::from_secs(10);

    /// Runs `op` while a thread holds the suggestions lock and checks the
    /// runtime keeps firing timers meanwhile. The lock is released only after
    /// the timers have run, or at the deadline, which fails a stalled executor.
    async fn assert_executor_runs_while_locked<F: std::future::Future>(
        host: &Arc<PluginHost>,
        op: F,
    ) {
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = host.clone();
        let thread = std::thread::spawn(move || {
            holder.with_suggestions_db(|_, _| {
                locked_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(STALL_DEADLINE)
                    .expect("test must release the suggestions database lock");
            });
        });
        locked_rx.recv().unwrap();

        let mut op = std::pin::pin!(op);
        let ticker = async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let ticked_first = tokio::time::timeout(STALL_DEADLINE, async {
            tokio::select! {
                _ = &mut op => false,
                _ = ticker => true,
            }
        })
        .await;
        release_tx.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(
            ticked_first,
            Ok(true),
            "the operation blocked the executor, or finished without the lock"
        );
        tokio::time::timeout(STALL_DEADLINE, op)
            .await
            .expect("the operation finishes once the lock is released");
    }

    #[tokio::test]
    async fn suggestion_store_reads_do_not_block_the_async_executor() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();

        assert_executor_runs_while_locked(&host, host.refresh_suggestions(None)).await;
        assert_executor_runs_while_locked(&host, host.run_suggestion_checks()).await;
        assert_executor_runs_while_locked(&host, async {
            host.run_suggestion_fix("acme.github").await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn emit_session_lifecycle_changed_reaches_lifecycle_workers_of_the_host_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut lifecycle = host
            .register_lifecycle_test_worker("acme.lifecycle", 8)
            .await;
        // Opted into status events only (api_version 14): no lifecycle notifications.
        let mut status_only = host.register_test_worker("acme.status", Some(8)).await;

        host.emit_session_lifecycle_changed(&lifecycle_change(LifecycleKind::Archived, "other"))
            .await;
        assert!(
            lifecycle.try_recv().is_err(),
            "another profile is not pushed"
        );

        host.emit_session_lifecycle_changed(&lifecycle_change(LifecycleKind::Archived, "default"))
            .await;
        let line = lifecycle.try_recv().expect("lifecycle worker gets a line");
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(msg["method"], json!("session.lifecycle.changed"));
        assert!(msg.get("id").is_none(), "must be a notification");
        assert_eq!(msg["params"]["kind"], json!("archived"));
        assert!(status_only.try_recv().is_err());
    }

    #[tokio::test]
    async fn refresh_carries_the_stored_interval_and_only_an_interval_change_asks_for_one() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut worker = host.register_inbound_test_worker("acme.github").await;
        let ids = || vec!["acme.github".to_string()];
        let patch = |value: Value| -> crate::plugin::suggestions::PrefsPatch {
            serde_json::from_value(value).unwrap()
        };
        let apply = |value: Value| {
            let known = ids();
            host.with_suggestions_db(|conn, profile| {
                crate::plugin::suggestions::apply_prefs(conn, profile, &known, &patch(value))
            })
            .unwrap()
            .unwrap()
        };

        // Providers start off: no query reaches a worker until it is switched on.
        assert_eq!(host.refresh_providers(None, ids()).await, 0);
        assert!(worker.try_recv().is_err());
        assert!(!apply(
            json!({ "provider_enabled": { "acme.github": true } })
        ));

        // A PATCH that leaves the interval alone asks for no refresh.
        assert!(!apply(json!({ "homepage": false })));
        assert!(worker.try_recv().is_err());

        assert!(apply(json!({ "refresh_minutes": 60 })));
        assert_eq!(host.refresh_providers(None, ids()).await, 1);
        let line = worker.try_recv().expect("worker gets a refresh").line();
        let msg: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(msg["method"], json!("suggestions.refresh"));
        assert!(msg.get("id").is_none(), "must be a notification");
        assert_eq!(msg["params"], json!({ "refresh_minutes": 60 }));
        assert!(line.contains("\"refresh_minutes\":60"));

        // The same value again changes nothing.
        assert!(!apply(json!({ "refresh_minutes": 60 })));
        assert!(worker.try_recv().is_err());
    }

    #[tokio::test]
    async fn status_and_lifecycle_events_share_one_bounded_queue() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut stuck = host.register_lifecycle_test_worker("acme.stuck", 2).await;

        host.emit_session_status_changed(&status_change(Status::Running, Status::Idle))
            .await;
        host.emit_session_lifecycle_changed(&lifecycle_change(LifecycleKind::Renamed, "default"))
            .await;
        host.emit_session_lifecycle_changed(&lifecycle_change(LifecycleKind::Trashed, "default"))
            .await;

        assert!(stuck.try_recv().is_ok());
        assert!(stuck.try_recv().is_ok());
        assert!(
            stuck.try_recv().is_err(),
            "the third event is dropped, not queued"
        );
        assert_eq!(host.dropped_events("acme.stuck").await, Some(1));
    }

    #[test]
    fn session_status_gating() {
        let caps = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases = [
            (14, caps(&["runtime.worker", "session.read"]), true),
            (13, caps(&["runtime.worker", "session.read"]), false),
            (14, caps(&["runtime.worker"]), false),
            (14, caps(&[]), false),
        ];
        for (api_version, granted, want) in cases {
            assert_eq!(
                wants_session_status(api_version, &granted),
                want,
                "api_version={api_version} granted={granted:?}"
            );
        }
    }

    #[test]
    fn session_status_params_use_wire_spelling() {
        let cases = [
            (Status::Running, Status::Idle, "Running", "Idle"),
            (Status::Idle, Status::Stopped, "Idle", "Stopped"),
            (Status::Starting, Status::Waiting, "Starting", "Waiting"),
        ];
        for (old, new, from, to) in cases {
            assert_eq!(
                session_status_changed_params(&status_change(old, new), None),
                json!({
                    "session_id": "sess-1",
                    "title": "My session",
                    "from": from,
                    "to": to,
                    "at": "2026-10-03T12:00:00+00:00",
                })
            );
        }
        let error = crate::acp::control_cache::StartError {
            kind: "incompatible_agent_version".into(),
            message: "too old".into(),
            hint: Some("npm i -g x".into()),
        };
        assert_eq!(
            session_status_changed_params(
                &status_change(Status::Starting, Status::Error),
                Some(error)
            )["error"],
            json!({ "kind": "incompatible_agent_version", "message": "too old", "hint": "npm i -g x" })
        );
    }

    #[tokio::test]
    async fn emit_session_status_changed_skips_sessions_of_other_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut worker = host.register_test_worker("acme.flagged", Some(8)).await;
        let change = status_change(Status::Running, Status::Idle);
        let elsewhere = StatusChange {
            effective_profile: "other".to_string(),
            ..change.clone()
        };

        host.emit_session_status_changed(&elsewhere).await;
        assert!(
            worker.try_recv().is_err(),
            "a session outside the host profile is invisible to sessions.list, so it must not be pushed"
        );

        host.emit_session_status_changed(&change).await;
        assert!(worker.try_recv().is_ok(), "same-profile session is pushed");
    }

    #[tokio::test]
    async fn session_status_queue_is_bounded_and_drops_when_full() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        // A worker that never drains stdin: nothing reads the queue until the asserts.
        let mut stuck = host.register_test_worker("acme.stuck", Some(2)).await;
        let change = status_change(Status::Running, Status::Idle);

        for _ in 0..5 {
            host.emit_session_status_changed(&change).await;
        }
        assert!(stuck.try_recv().is_ok());
        assert!(stuck.try_recv().is_ok());
        assert!(
            stuck.try_recv().is_err(),
            "events past the bound are dropped, not queued"
        );
        assert_eq!(
            host.dropped_events("acme.stuck").await,
            Some(3),
            "drops are counted, not logged one by one"
        );

        // Draining frees room again, and the count resets once the worker recovers.
        host.emit_session_status_changed(&change).await;
        assert!(stuck.try_recv().is_ok());
        assert_eq!(host.dropped_events("acme.stuck").await, Some(0));
    }

    #[tokio::test]
    async fn emit_session_status_changed_reaches_only_flagged_live_workers() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut flagged = host.register_test_worker("acme.flagged", Some(8)).await;
        host.register_test_worker("acme.unflagged", None).await;
        // Closed inbound must not stop delivery to the others or panic.
        drop(host.register_test_worker("acme.dead", Some(8)).await);

        host.emit_session_status_changed(&status_change(Status::Running, Status::Idle))
            .await;

        let line = flagged.try_recv().expect("flagged worker gets a line");
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(msg["jsonrpc"], json!("2.0"));
        assert_eq!(msg["method"], json!("session.status.changed"));
        assert!(msg.get("id").is_none(), "must be a notification");
        assert_eq!(msg["params"]["to"], json!("Idle"));
        assert!(flagged.try_recv().is_err(), "exactly one line");
        // A worker that did not opt in has no event queue at all, so there is nothing to send to.
        assert!(host.has_event_queue("acme.flagged").await);
        assert!(!host.has_event_queue("acme.unflagged").await);
    }

    /// Only the user-chosen "off" state drops out of the WARN stream; a
    /// stale grant or any other inactive state stays a warning, because
    /// nobody asked for it.
    #[test]
    fn inactive_launch_diagnostic_warns_only_on_unchosen_states() {
        let cases = [
            (false, false, tracing::Level::DEBUG, "disabled"),
            (false, true, tracing::Level::DEBUG, "disabled"),
            (
                true,
                false,
                tracing::Level::WARN,
                "ungranted; awaiting reapproval",
            ),
            (true, true, tracing::Level::WARN, "inactive"),
        ];
        for (enabled, granted, level, reason) in cases {
            assert_eq!(
                inactive_launch_diagnostic(enabled, granted),
                (level, reason),
                "enabled={enabled} granted={granted}"
            );
        }
    }

    /// Spawn the single stdin-writer task `serve_connection` now expects, and
    /// return its sender (mirrors what `spawn_once` wires in production).
    fn stdin_writer(stdin: tokio::process::ChildStdin) -> mpsc::UnboundedSender<WorkerInput> {
        let (tx, mut rx) = mpsc::unbounded_channel::<WorkerInput>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(input) = rx.recv().await {
                if stdin.write_all(input.line().as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        tx
    }

    /// End-to-end over a real child process: a Node worker speaks ndjson
    /// JSON-RPC through `serve_connection`, hits the capability gate on a method
    /// it was not granted (`session.meta.set` with only `runtime.worker`), then
    /// publishes the refusal code over the granted events path. The test reads
    /// the event back, proving the wire, the capability gate, and the host
    /// dispatch all work through a genuine subprocess. Node-gated like the ACP
    /// fake-agent e2e; the capability refusal happens before any storage access,
    /// so this needs no profile isolation.
    #[tokio::test]
    #[serial_test::parallel]
    async fn worker_subprocess_round_trip_and_capability_gate() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let api = Arc::new(
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
        );
        // Granted only runtime.worker: events.* succeed, session.meta.set is
        // refused with FORBIDDEN.
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".to_string(),
            granted_capabilities: vec!["runtime.worker".to_string()],
            ui_contributions: std::collections::HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        });

        // The worker: request a forbidden method, then publish the error code it
        // got back over the granted events bus, then exit.
        const WORKER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let step = 0;
rl.on('line', (line) => {
  const resp = JSON.parse(line);
  if (step === 0) {
    step = 1;
    const code = resp.error ? resp.error.code : 0;
    process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:2,method:"events.publish",params:{topic:"result",payload:{forbidden_code:code}}}) + "\n");
  } else {
    process.exit(0);
  }
});
process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:1,method:"session.meta.set",params:{session_id:"x",key:"k",value:1}}) + "\n");
"#;

        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        let work = crate::runtime_work::RuntimeWork::default();
        serve_connection(
            &api,
            &ctx,
            stdout,
            stdin_writer(stdin),
            None,
            &work,
            HostRequests {
                pending: &Arc::new(PendingRequests::new()),
                generation: 1,
            },
        )
        .await;
        assert!(child.wait().await.unwrap().success());

        // Read the event the worker published: it carries the FORBIDDEN code the
        // host returned for the ungranted session.meta.set.
        let got = dispatch(
            &api,
            &ctx,
            "events.subscribe",
            &json!({ "topics": ["result"], "after_seq": 0 }),
        )
        .unwrap();
        let events = got["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "worker should have published one result");
        assert_eq!(
            events[0]["payload"]["forbidden_code"],
            json!(codes::FORBIDDEN)
        );
    }

    #[tokio::test]
    #[serial_test::parallel]
    async fn host_initiated_notification_reaches_worker() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let api = Arc::new(
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
        );
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".into(),
            granted_capabilities: vec!["runtime.worker".into()],
            ui_contributions: std::collections::HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        });

        const WORKER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  if (m.method === 'host.ping') {
    process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:1,method:"events.publish",params:{topic:"pinged",payload:{ok:true}}}) + "\n");
  } else if (m.id === 1) {
    process.exit(0);
  }
});
"#;

        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        let tx = stdin_writer(stdin);
        tx.send(WorkerInput::Reliable(
            json!({ "jsonrpc": "2.0", "method": "host.ping", "params": {} }).to_string() + "\n",
        ))
        .unwrap();

        let work = crate::runtime_work::RuntimeWork::default();
        serve_connection(
            &api,
            &ctx,
            stdout,
            tx,
            None,
            &work,
            HostRequests {
                pending: &Arc::new(PendingRequests::new()),
                generation: 1,
            },
        )
        .await;
        assert!(child.wait().await.unwrap().success());

        let published = dispatch(
            &api,
            &ctx,
            "events.subscribe",
            &json!({ "topics": ["pinged"], "after_seq": 0 }),
        )
        .unwrap();
        let events = &published["events"];
        let events = events.as_array().unwrap();
        assert_eq!(events.len(), 1, "worker should react to the host push");
        assert_eq!(events[0]["payload"]["ok"], json!(true));
    }

    #[tokio::test]
    #[serial_test::parallel]
    async fn host_request_gets_the_workers_reply() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let api = Arc::new(
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
        );
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".into(),
            granted_capabilities: vec!["runtime.worker".into()],
            ui_contributions: std::collections::HashSet::new(),
            ui_generation: 0,
            suggestions_spec: None,
            deep_link_pages: Default::default(),
        });
        let pending = Arc::new(PendingRequests::new());

        const WORKER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  if (m.method === 'mcp.rewrite') {
    process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:m.id,result:{drop:"*",echo:m.params.n}}) + "\n");
    process.exit(0);
  }
});
"#;
        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let tx = stdin_writer(stdin);

        let (id, rx) = pending.register(&ctx.plugin_id, 1);
        tx.send(WorkerInput::Reliable(
            json!({"jsonrpc":"2.0","id":id,"method":"mcp.rewrite","params":{"n":42}}).to_string()
                + "\n",
        ))
        .unwrap();
        let work = crate::runtime_work::RuntimeWork::default();
        serve_connection(
            &api,
            &ctx,
            stdout,
            tx,
            None,
            &work,
            HostRequests {
                pending: &pending,
                generation: 1,
            },
        )
        .await;
        assert!(child.wait().await.unwrap().success());

        let result = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result["drop"], "*");
        assert_eq!(result["echo"], 42);
    }

    /// A notification written right before the worker exits must still be handled: EOF may
    /// not discard requests already read. Repeated because the race is the select order.
    #[tokio::test]
    #[serial_test::parallel]
    async fn a_notification_written_just_before_the_worker_exits_is_still_handled() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        const WORKER: &str = r#"
process.stdout.write(JSON.stringify({jsonrpc:"2.0",method:"events.publish",params:{topic:"last",payload:{ok:true}}}) + "\n", () => process.exit(0));
"#;
        for round in 0..20 {
            let tmp = tempfile::tempdir().unwrap();
            let api = Arc::new(
                HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
            );
            let ctx = Arc::new(PluginRpcContext {
                plugin_id: "acme.worker".into(),
                granted_capabilities: vec!["runtime.worker".into()],
                ui_contributions: std::collections::HashSet::new(),
                deep_link_pages: Default::default(),
                ui_generation: 0,
                suggestions_spec: None,
            });
            let mut child = tokio::process::Command::new("node")
                .arg("-e")
                .arg(WORKER)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = child.stdout.take().unwrap();
            // The line and EOF are both in the pipe before the host reads, so the loop sees them together.
            assert!(child.wait().await.unwrap().success());
            let work = crate::runtime_work::RuntimeWork::default();
            serve_connection(
                &api,
                &ctx,
                stdout,
                stdin_writer(stdin),
                None,
                &work,
                HostRequests {
                    pending: &Arc::new(PendingRequests::new()),
                    generation: 1,
                },
            )
            .await;

            let published = dispatch(
                &api,
                &ctx,
                "events.subscribe",
                &json!({ "topics": ["last"], "after_seq": 0 }),
            )
            .unwrap();
            assert_eq!(
                published["events"].as_array().unwrap().len(),
                1,
                "round {round}: the notification was dropped at EOF"
            );
        }
    }

    async fn run_worker_script(
        script: &str,
        tmp: &std::path::Path,
        wait_for_exit_first: bool,
    ) -> (Arc<HostApiState>, Arc<PluginRpcContext>) {
        let api =
            Arc::new(HostApiState::open(&tmp.join("plugin_events.db"), "default", 100).unwrap());
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".into(),
            granted_capabilities: vec!["runtime.worker".into()],
            ui_contributions: std::collections::HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        });
        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        if wait_for_exit_first {
            assert!(child.wait().await.unwrap().success());
        }
        let work = crate::runtime_work::RuntimeWork::default();
        serve_connection(
            &api,
            &ctx,
            stdout,
            stdin_writer(stdin),
            None,
            &work,
            HostRequests {
                pending: &Arc::new(PendingRequests::new()),
                generation: 1,
            },
        )
        .await;
        assert!(child.wait().await.unwrap().success());
        (api, ctx)
    }

    /// The worker's stdin is gone before its requests are answered: the failed response
    /// writes must not cancel the accepted notification queued behind them.
    #[tokio::test]
    #[serial_test::parallel]
    async fn a_closed_worker_stdin_does_not_cancel_accepted_calls() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        const WORKER: &str = r#"
process.stdin.destroy();
const send = (m) => process.stdout.write(JSON.stringify({jsonrpc:"2.0",...m}) + "\n");
for (let id = 1; id <= 3; id++) send({id, method:"events.publish", params:{topic:"filler",payload:{id}}});
send({method:"events.publish", params:{topic:"last",payload:{ok:true}}});
"#;
        for round in 0..10 {
            let tmp = tempfile::tempdir().unwrap();
            let (api, ctx) = run_worker_script(WORKER, tmp.path(), true).await;
            let published = dispatch(
                &api,
                &ctx,
                "events.subscribe",
                &json!({ "topics": ["last"], "after_seq": 0 }),
            )
            .unwrap();
            assert_eq!(
                published["events"].as_array().unwrap().len(),
                1,
                "round {round}: the notification was cancelled"
            );
        }
    }

    /// A host request waiting on a worker that has exited fails at EOF, while an accepted call
    /// of that worker is still running, instead of waiting out its timeout.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pending_host_request_fails_at_eof_while_accepted_calls_finish() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let api = Arc::new(
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
        );
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".into(),
            granted_capabilities: vec!["runtime.worker".into()],
            ui_contributions: std::collections::HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 0,
            suggestions_spec: None,
        });
        let pending = Arc::new(PendingRequests::new());
        const WORKER: &str = r#"
process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:1,method:"test.hold",params:{}}) + "\n", () => process.exit(0));
"#;
        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (_id, rx) = pending.register(&ctx.plugin_id, 1);
        let work = crate::runtime_work::RuntimeWork::default();
        let serve = serve_connection(
            &api,
            &ctx,
            stdout,
            stdin_writer(stdin),
            None,
            &work,
            HostRequests {
                pending: &pending,
                generation: 1,
            },
        );
        let checked = async {
            let outcome = tokio::time::timeout(Duration::from_secs(10), rx).await;
            // The held call is still running here, so this registers during the drain.
            let (_late, late_rx) = pending.register(&ctx.plugin_id, 1);
            let late = tokio::time::timeout(Duration::from_secs(10), late_rx).await;
            // Release the one held call whatever happened, so the loop ends.
            TEST_HOLD.add_permits(1);
            (outcome, late)
        };
        let ((), (outcome, late)) = tokio::join!(serve, checked);
        assert!(child.wait().await.unwrap().success());
        assert!(
            outcome
                .expect("the waiter is woken at EOF, not at its timeout")
                .is_err(),
            "the waiter sees its worker gone"
        );
        assert!(
            late.expect("a request registered during the drain must not wait")
                .is_err(),
            "a request registered after the sweep sees its worker gone"
        );
    }

    /// Writes pipelined without waiting for replies commit in the order the worker sent them,
    /// because calls other than session RPCs never overlap.
    #[tokio::test]
    #[serial_test::serial]
    async fn pipelined_storage_writes_keep_the_workers_order() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        const WORKER: &str = r#"
const send = (m) => process.stdout.write(JSON.stringify({jsonrpc:"2.0",...m}) + "\n");
for (let id = 1; id <= 40; id++) send({id, method:"plugin.storage.set", params:{key:"k",value:id}});
let answered = 0;
require('readline').createInterface({ input: process.stdin }).on('line', () => {
  if (++answered === 40) process.exit(0);
});
"#;
        let tmp = tempfile::tempdir().unwrap();
        let (api, ctx) = run_worker_script(WORKER, tmp.path(), false).await;
        let stored = dispatch(&api, &ctx, "plugin.storage.get", &json!({ "key": "k" })).unwrap();
        assert_eq!(stored["value"], json!(40), "the last write sent wins");
        assert_eq!(
            LANE_MAX.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "ordered calls never overlap"
        );
    }

    /// A worker request still pending must not stop the host reading the worker's reply to a
    /// host-initiated one: a session RPC that waits on a launch needs the `mcp.rewrite`
    /// reply that same launch asks this worker for.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pending_worker_request_does_not_block_reading_a_host_request_reply() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if which::which("node").is_err() {
            crate::test_require::skip_or_fail("node not found on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let api = Arc::new(
            HostApiState::open(&tmp.path().join("plugin_events.db"), "default", 100).unwrap(),
        );
        let ctx = Arc::new(PluginRpcContext {
            plugin_id: "acme.worker".into(),
            granted_capabilities: vec!["runtime.worker".into()],
            ui_contributions: std::collections::HashSet::new(),
            ui_generation: 0,
            suggestions_spec: None,
            deep_link_pages: Default::default(),
        });
        let pending = Arc::new(PendingRequests::new());

        // One more held request than the dispatch cap is written first; the `mcp.rewrite` reply
        // follows on the same pipe, so a reader stalled by pending requests never sees it. The
        // worker ends once every held request is answered.
        const WORKER: &str = r#"
const rl = require('readline').createInterface({ input: process.stdin });
let answered = 0;
for (let id = 1; id <= HOLDS; id++) {
  process.stdout.write(JSON.stringify({jsonrpc:"2.0",id,method:"test.hold",params:{}}) + "\n");
}
rl.on('line', (line) => {
  const m = JSON.parse(line);
  if (m.method === 'mcp.rewrite') {
    process.stdout.write(JSON.stringify({jsonrpc:"2.0",id:m.id,result:{drop:"*"}}) + "\n");
  } else if (++answered === HOLDS) {
    process.exit(0);
  }
});
"#;
        let worker = WORKER.replace("HOLDS", &(MAX_INFLIGHT_WORKER_RPCS + 1).to_string());
        let mut child = tokio::process::Command::new("node")
            .arg("-e")
            .arg(worker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let tx = stdin_writer(stdin);

        let (id, rx) = pending.register(&ctx.plugin_id, 1);
        tx.send(WorkerInput::Reliable(
            json!({"jsonrpc":"2.0","id":id,"method":"mcp.rewrite","params":{}}).to_string() + "\n",
        ))
        .unwrap();
        let work = crate::runtime_work::RuntimeWork::default();
        let serve = serve_connection(
            &api,
            &ctx,
            stdout,
            tx,
            None,
            &work,
            HostRequests {
                pending: &pending,
                generation: 1,
            },
        );
        let checked = async {
            let reply = tokio::time::timeout(Duration::from_secs(10), rx).await;
            // Release the held request whatever happened, so the worker and the loop end.
            TEST_HOLD.add_permits(MAX_INFLIGHT_WORKER_RPCS + 1);
            reply
        };
        let ((), reply) = tokio::join!(serve, checked);
        assert!(child.wait().await.unwrap().success());
        let result = reply
            .expect("the reply is read while a worker request is still pending")
            .unwrap()
            .unwrap();
        assert_eq!(result["drop"], "*");
    }
    fn worker_ref<'a>(plugin_id: &'a str, manifest_hash: &'a str) -> WorkerRef<'a> {
        WorkerRef {
            plugin_id,
            manifest_hash,
        }
    }

    /// At EOF the generation is retired while its stdin channel is still published. A request
    /// arriving then must fail without a frame ever being queued for the dead worker.
    #[tokio::test]
    async fn a_request_after_retirement_queues_no_frame() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut stdin = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let generation = host.state.lock().await.running["acme.hook"].supervisor_id;
        host.pending.fail_worker("acme.hook", generation);

        let err = host
            .request_worker(
                worker_ref("acme.hook", "sha256:v1"),
                "mcp.rewrite",
                json!({}),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::WorkerGone), "{err}");
        assert!(
            stdin.try_recv().is_err(),
            "a frame was queued for a retired worker"
        );
    }

    /// A request chosen under one manifest is not delivered to a worker launched from
    /// another; the same manifest gets it.
    #[tokio::test]
    async fn a_request_reaches_only_a_worker_launched_from_the_chosen_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut stdin = host.register_test_inbound("acme.hook", "sha256:v1").await;

        let err = host
            .request_worker(
                worker_ref("acme.hook", "sha256:v2"),
                "mcp.rewrite",
                json!({ "secret": "credential-bearing" }),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::Superseded), "{err}");
        assert!(
            stdin.try_recv().is_err(),
            "the superseded worker must receive nothing"
        );

        let matching = host.request_worker(
            worker_ref("acme.hook", "sha256:v1"),
            "mcp.rewrite",
            json!({}),
            Duration::from_millis(200),
        );
        let received = tokio::time::timeout(Duration::from_secs(10), stdin.recv());
        let (reply, line) = tokio::join!(matching, received);
        assert!(matches!(reply.unwrap_err(), WorkerRequestError::Timeout));
        assert!(
            line.expect("the matching worker is asked before the deadline")
                .expect("the host keeps the channel open")
                .line()
                .contains("mcp.rewrite"),
            "the matching worker receives the request"
        );
    }

    #[tokio::test]
    async fn request_worker_without_a_worker_waits_then_reports_no_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let started = Instant::now();
        let err = host
            .request_worker(
                WorkerRef {
                    plugin_id: "acme.absent",
                    manifest_hash: "sha256:none",
                },
                "mcp.rewrite",
                json!({}),
                Duration::from_millis(300),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::NoWorker), "{err}");
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "must wait for a booting worker"
        );
    }

    #[tokio::test]
    async fn start_wait_bounds_the_wait_for_a_missing_worker_not_the_reply_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let id = host.next_request_id();
        let ticket = CallTicket::new(id);
        let request = host.request_worker_as(
            &ticket,
            worker_ref("acme.absent", "sha256:none"),
            "mcp.tools.list",
            json!({}),
            Duration::from_millis(300),
            Duration::from_secs(600),
        );
        let err = tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the start wait, not the 600 s deadline, bounds a missing worker")
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::NoWorker), "{err}");
    }

    /// A cancellation goes to the worker instance that received the call, never to a
    /// replacement and never for a call that was not queued.
    #[tokio::test]
    async fn a_notification_about_a_call_reaches_only_the_worker_that_got_it() {
        use crate::plugin::worker_call::WorkerCall;

        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut first = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let ticket = Arc::new(CallTicket::new("h-test-1".to_string()));
        let call = tokio::spawn({
            let host = host.clone();
            let ticket = ticket.clone();
            async move {
                host.request_worker_as(
                    &ticket,
                    worker_ref("acme.hook", "sha256:v1"),
                    "mcp.tools.call",
                    json!({}),
                    Duration::from_secs(5),
                    Duration::from_secs(60),
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), first.recv())
            .await
            .expect("the worker receives the call")
            .unwrap();
        assert!(ticket.queued_to().is_some(), "the dispatch is recorded");

        let mut second = host.register_test_inbound("acme.hook", "sha256:v1").await;
        // The first process ended; a new one runs in its place.
        drop(first);
        let params = json!({"request_id": "h-test-1"});
        assert!(
            !host
                .notify_sent(&ticket, "mcp.cancel", params.clone())
                .await,
            "the replaced worker is not notified"
        );
        assert!(
            second.try_recv().is_err(),
            "the replacement got a notification about a call it never saw"
        );
        let unsent = CallTicket::new("h-test-2".to_string());
        assert!(!host.notify_sent(&unsent, "mcp.cancel", params).await);
        assert!(
            second.try_recv().is_err(),
            "nothing for a call never queued"
        );
        call.abort();
    }

    /// An automatic restart keeps the supervisor id but publishes a new stdin channel; a
    /// cancellation for a call the old process received must not reach the new one.
    #[tokio::test]
    async fn a_cancellation_does_not_reach_a_restart_under_the_same_supervisor() {
        use crate::plugin::worker_call::WorkerCall;

        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let mut first = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let ticket = Arc::new(CallTicket::new("h-test-1".to_string()));
        let call = tokio::spawn({
            let host = host.clone();
            let ticket = ticket.clone();
            async move {
                host.request_worker_as(
                    &ticket,
                    worker_ref("acme.hook", "sha256:v1"),
                    "mcp.tools.call",
                    json!({}),
                    Duration::from_secs(5),
                    Duration::from_secs(60),
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), first.recv())
            .await
            .expect("the worker receives the call")
            .unwrap();

        // The old process ends; its supervisor starts another.
        drop(first);
        let mut restarted = host.replace_test_inbound("acme.hook").await;
        let sent = host
            .notify_sent(&ticket, "mcp.cancel", json!({"request_id": "h-test-1"}))
            .await;
        assert!(!sent, "the process that got the call has ended");
        assert!(
            restarted.try_recv().is_err(),
            "the restarted process got a cancellation for a call it never saw"
        );
        call.abort();
    }

    async fn worker_pid(host: &PluginHost, plugin_id: &str) -> Option<u32> {
        let table = host.state.lock().await;
        table
            .running
            .get(plugin_id)
            .map(|w| w.pid)
            .filter(|pid| *pid != 0)
    }

    async fn wait_until<F, Fut>(what: &str, mut done: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done().await {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Install and grant a plugin whose worker just sleeps.
    fn install_sleeper(plugin_id: &str) {
        install_worker(plugin_id, r#"["sleep", "600"]"#);
    }

    fn install_worker(plugin_id: &str, command: &str) {
        crate::plugin::install_test_plugin(plugin_id, 8, &["runtime.worker"], command);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn featured_follower_keeps_the_committed_worker_until_replacement_settles() {
        use crate::plugin::{
            featured_remote, fetch::test_gate, install, integrity, lockfile::Lockfile,
        };
        use crate::session::test_support::{isolate_app_dir, EnvGuard};

        const ID: &str = "acme.publication";
        const WITHDRAWN: &str = "agent-of-empires.grok";
        const DEADLINE: Duration = Duration::from_secs(10);
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = isolate_app_dir();
        let node = crate::plugin::write_fake_node(home.path(), "fixture-node");
        let _env = EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]).and_set("AOE_ACP_NODE", node);
        let source = tempfile::tempdir().unwrap();
        let manifest = |version| {
            format!(
                "id = \"{ID}\"\nname = \"Fixture\"\nversion = \"{version}\"\napi_version = 8\n\
             capabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\nsystem = true\n\
             command = [\"sleep\", \"600\"]\n"
            )
        };
        let old = manifest("1.0.0");
        let manifest_path = source.path().join("aoe-plugin.toml");
        std::fs::write(&manifest_path, &old).unwrap();
        install::install(source.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        let plugins = crate::plugin::plugins_dir().unwrap();
        let installed = plugins.join(ID);
        let prior = Lockfile::load().unwrap().get(ID).unwrap().clone();

        install_sleeper(WITHDRAWN);
        let official_source = "gh:agent-of-empires/plugin-grok";
        crate::session::update_config(|config| {
            config.plugins.get_mut(WITHDRAWN).unwrap().source = Some(official_source.into());
        })
        .unwrap();
        let pinned = integrity::tree_hash(&plugins.join(WITHDRAWN)).unwrap();
        let cache = featured_remote::test_support::Cache::new();
        let mut list =
            json!({(WITHDRAWN): {"source": official_source, "versions": {"1.0.0": pinned}}});
        cache.store(1, list.clone());
        let mut applied = None;
        assert!(featured_remote::apply_stored(&mut applied).await);
        assert_eq!(applied, Some(1));
        let host = PluginHost::new(home.path(), "default", None, Arc::default()).unwrap();
        host.reconcile().await;
        let live_workers = tokio::time::timeout(DEADLINE, async {
            loop {
                if let (Some(kept), Some(withdrawn)) = (
                    worker_pid(&host, ID).await,
                    worker_pid(&host, WITHDRAWN).await,
                ) {
                    break (kept, withdrawn);
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let Ok((kept_pid, withdrawn_pid)) = live_workers else {
            host.shutdown().await;
            panic!("both committed workers must start");
        };

        let next =
            manifest("2.0.0") + "[[runtime.build]]\ncommand = [\"sh\", \"-c\", \"exit 23\"]\n";
        std::fs::write(&manifest_path, &next).unwrap();
        let mut build = test_gate::install(&installed, "command-observe");
        let update = tokio::spawn(install::update(ID, true));
        let during = tokio::time::timeout(DEADLINE, async {
            (&mut build.entered).await.unwrap();
            let disk = std::fs::read_to_string(installed.join("aoe-plugin.toml")).unwrap();
            let locked = Lockfile::load().unwrap().get(ID).unwrap().clone();
            let grant = crate::session::Config::load().unwrap().plugins[ID]
                .grant
                .clone()
                .unwrap();
            list["agent-of-empires.cron"] = json!({
                "source": "gh:agent-of-empires/plugin-cron",
                "versions": {"80.0.0": prior.tree_hash},
            });
            cache.store(2, list.clone());
            let due = featured_remote::apply_stored(&mut applied).await;
            host.reconcile().await;
            let untouched = (
                due,
                applied,
                worker_pid(&host, ID).await,
                worker::is_pid_alive(kept_pid),
            );
            let registry = crate::plugin::registry();
            let committed = registry.get(ID).cloned();
            let candidate_unreadable = registry.hold_page_tree(ID).is_none();
            list[WITHDRAWN]["versions"] = json!({});
            list[WITHDRAWN]["revoked"] = json!(["1.0.0"]);
            cache.store(3, list.clone());
            let due = featured_remote::apply_stored(&mut applied).await;
            host.reconcile().await;
            let withdrawal = (
                due,
                applied,
                worker_pid(&host, WITHDRAWN).await,
                worker::is_process_group_alive(withdrawn_pid),
            );
            (
                disk,
                locked,
                grant,
                untouched,
                committed,
                candidate_unreadable,
                withdrawal,
            )
        })
        .await;
        build.release();
        let rolled_back = update.await.unwrap();
        let due = featured_remote::apply_stored(&mut applied).await;
        host.reconcile().await;
        let still_running =
            worker_pid(&host, ID).await == Some(kept_pid) && worker::is_pid_alive(kept_pid);
        host.shutdown().await;

        let (disk, locked, grant, untouched, committed, candidate_unreadable, withdrawal) =
            during.expect("follower must reconcile before the build is released");
        assert_eq!(disk, next);
        assert_eq!(locked, prior);
        assert_eq!(grant.manifest_hash, prior.manifest_hash);
        assert_eq!(untouched, (true, Some(1), Some(kept_pid), true));
        let committed = committed.expect("the committed plugin remains registered");
        assert!(committed.active());
        assert_eq!(committed.manifest_hash, prior.manifest_hash);
        assert!(
            candidate_unreadable,
            "the committed grant cannot authorize candidate bytes"
        );
        assert_eq!(withdrawal, (true, Some(1), None, false));
        assert!(format!("{:#}", rolled_back.unwrap_err()).contains("build step"));
        assert!(due);
        assert_eq!(applied, Some(3));
        assert!(still_running, "rollback must keep the original worker");
        assert_eq!(Lockfile::load().unwrap().get(ID), Some(&prior));
        assert_eq!(integrity::tree_hash(&installed).unwrap(), prior.tree_hash);
        assert_eq!(
            std::fs::read_to_string(installed.join("aoe-plugin.toml")).unwrap(),
            old
        );
        assert_eq!(
            crate::plugin::registry().get(ID).unwrap().manifest_hash,
            prior.manifest_hash
        );
        assert!(crate::plugin::registry().hold_page_tree(ID).is_some());
        assert!(!plugins.join(format!("{ID}.bak")).exists());
        assert!(install::begin_operation().is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn recovery_evidence_fences_external_worker_boot_and_restart() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "acme.fenced";
        install_sleeper(id);
        let before = crate::session::Config::load().unwrap().plugins;
        let registry = crate::plugin::reload_registry();
        let root = crate::session::get_app_dir().unwrap();
        let marker = root.join(".plugin-recovery-required");
        for persistence_fails in [false, true] {
            if persistence_fails {
                std::fs::create_dir(&marker).unwrap();
                let recovery: anyhow::Result<()> = Err(super::super::execution::RecoveryRequired(
                    "unsettled installation".into(),
                )
                .into());
                super::super::install::log_recovery(&recovery);
                std::fs::remove_dir(&marker).unwrap();
                assert_eq!(
                    std::fs::symlink_metadata(&marker).unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                );
                assert!(super::super::install::begin_operation().is_err());
            } else {
                std::fs::write(&marker, "unsettled installation").unwrap();
            }
            let host = PluginHost::new(
                &root,
                "default",
                None,
                std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
            )
            .unwrap();
            for restart in [false, true] {
                if restart {
                    host.restart_worker(id).await;
                } else {
                    host.start(&registry).await;
                }
                wait_until("recovery-fenced supervisor", || async {
                    !host.state.lock().await.running.contains_key(id)
                })
                .await;
                assert!(worker_pid(&host, id).await.is_none());
                assert_eq!(crate::session::Config::load().unwrap().plugins, before);
                assert!(
                    registry.get(id).unwrap().active(),
                    "fence must not revoke persisted intent"
                );
            }
            if !persistence_fails {
                std::fs::remove_file(&marker).unwrap();
                host.restart_worker(id).await;
                wait_until("worker after explicit recovery", || async {
                    worker_pid(&host, id).await.is_some()
                })
                .await;
            }
            host.shutdown().await;
        }
        drop(_home);
        let _home = crate::session::test_support::isolate_app_dir();
        install_sleeper(id);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &crate::session::get_app_dir().unwrap(),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        wait_until("worker in unrelated app root", || async {
            worker_pid(&host, id).await.is_some()
        })
        .await;
        host.shutdown().await;
    }

    /// An update replaces a plugin's tree under its live worker (#3552).
    /// Reconcile sees the plugin already running and keeps the old process;
    /// `restart_worker` reaps it and launches a fresh one in the same slot, even
    /// with another plugin waiting on the worker cap.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn restart_worker_replaces_the_running_worker_in_its_slot() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let registry = crate::plugin::reload_registry();

        let mut host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        Arc::get_mut(&mut host).unwrap().max_workers = 1;
        host.start(&registry).await;
        wait_until("the first worker", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;
        let first = worker_pid(&host, plugin_id).await.unwrap();

        host.reconcile().await;
        assert_eq!(worker_pid(&host, plugin_id).await, Some(first));

        // Sorts before the target, so it would win a slot the restart freed.
        let waiting = "acme.aaa";
        install_sleeper(waiting);
        crate::plugin::reload_registry();
        host.reconcile().await;
        assert!(!host.state.lock().await.running.contains_key(waiting));

        host.restart_worker(plugin_id).await;
        wait_until("a replacement worker", || async {
            worker_pid(&host, plugin_id)
                .await
                .is_some_and(|pid| pid != first)
        })
        .await;
        assert!(
            !host.state.lock().await.running.contains_key(waiting),
            "the waiting plugin must not take the restarted worker's slot"
        );
        wait_until("the old worker to exit", || async {
            !worker::is_pid_alive(first)
        })
        .await;

        host.shutdown().await;
    }

    /// A reply that names the request but lacks the JSON-RPC 2.0 envelope must fail the call,
    /// so a caller's failure path runs instead of applying its result.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_reply_without_the_jsonrpc_version_fails_the_request() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sloppy";
        install_worker(
            plugin_id,
            r#"["sh", "-c", "read line; echo '{\"id\":\"h-1\",\"result\":{\"drop\":\"*\"}}'; sleep 30"]"#,
        );
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        let hash = registry.get(plugin_id).unwrap().manifest_hash.clone();

        let started = Instant::now();
        let err = host
            .request_worker(
                worker_ref(plugin_id, &hash),
                "mcp.rewrite",
                json!({}),
                Duration::from_secs(20),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::Rejected), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn request_worker_fails_promptly_when_the_worker_exits_mid_request() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.quitter";
        install_worker(plugin_id, r#"["sh", "-c", "read line; exit 0"]"#);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        let hash = registry.get(plugin_id).unwrap().manifest_hash.clone();

        let started = Instant::now();
        let err = host
            .request_worker(
                worker_ref(plugin_id, &hash),
                "mcp.rewrite",
                json!({}),
                Duration::from_secs(20),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, WorkerRequestError::WorkerGone), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "must not wait for the timeout"
        );
        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn provider_calls_reach_a_real_worker_and_report_timeout_and_crash() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        // Replies to the first request, echoing its envelope id.
        let echo = r##"["sh", "-c", 'read line; id=${line#*\"id\":\"}; id=${id%%\"*}; echo "{\"jsonrpc\":\"2.0\",\"id\":\"$id\",\"result\":{\"ok\":true}}"; sleep 60']"##;
        install_worker("acme.echo", echo);
        let received = temp.path().join("silent-received");
        install_worker(
            "acme.silent",
            &toml::Value::Array(
                [
                    "sh",
                    "-c",
                    "read line; touch \"$1\"; sleep 60",
                    "sh",
                    received.to_str().unwrap(),
                ]
                .map(|arg| toml::Value::String(arg.into()))
                .into(),
            )
            .to_string(),
        );
        install_worker("acme.quitter", r#"["sh", "-c", "read line; exit 0"]"#);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;

        let declared = |id: &str, timeout_ms: u64| {
            aoe_plugin_api::PluginManifest::from_toml_str(&format!(
                "id = \"{id}\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 30\n\
                 capabilities = [\"runtime.worker\"]\n\n\
                 [runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n\
                 [[provider_calls]]\nname = \"status\"\ntimeout_ms = {timeout_ms}\n"
            ))
            .unwrap()
        };
        let call = |id: &'static str, timeout_ms: u64| {
            let manifest = declared(id, timeout_ms);
            let hash = registry.get(id).unwrap().manifest_hash.clone();
            let host = host.clone();
            async move {
                crate::plugin::provider_call::call(
                    &*host,
                    id,
                    Some((&manifest, &hash)),
                    "status",
                    json!({}),
                )
                .await
            }
        };

        assert_eq!(
            call("acme.echo", 10_000).await.unwrap(),
            json!({"ok": true})
        );
        let silent = tokio::spawn(call("acme.silent", 2_000));
        wait_until("the silent worker to receive the request", || async {
            received.exists()
        })
        .await;
        assert!(matches!(
            silent.await.unwrap(),
            Err(crate::plugin::provider_call::ProviderCallError::Worker(
                WorkerRequestError::Timeout
            ))
        ));
        assert!(matches!(
            call("acme.quitter", 10_000).await,
            Err(crate::plugin::provider_call::ProviderCallError::Worker(
                WorkerRequestError::WorkerGone
            ))
        ));
        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_worker_does_not_inherit_a_descriptor_that_was_open_when_it_started() {
        use nix::fcntl::{fcntl, FcntlArg};
        use std::os::fd::{FromRawFd, OwnedFd};

        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        // Inheritable, as every pipe is for a moment on macOS. The number is one no shell uses.
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = fcntl(&null, FcntlArg::F_DUPFD(200)).unwrap();
        // SAFETY: `fd` is new and owned here only.
        let _open = unsafe { OwnedFd::from_raw_fd(fd) };
        let report = temp.path().join("report");
        let command = [
            "sh",
            "-c",
            r#"if [ -e "/dev/fd/$1" ]; then echo inherited; else echo clean; fi > "$2"; sleep 60"#,
            "sh",
            &fd.to_string(),
            report.to_str().unwrap(),
        ]
        .map(|arg| toml::Value::String(arg.into()));
        install_worker("acme.fds", &toml::Value::Array(command.into()).to_string());
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        let read = || std::fs::read_to_string(&report).unwrap_or_default();
        wait_until("the worker's report", || async { read().ends_with('\n') }).await;
        assert_eq!(read(), "clean\n");
        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_worker_that_keeps_exiting_waits_the_grace_after_each_exit() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let id = "acme.flapping";
        install_worker(id, r#"["true"]"#);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &home.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        let started = Instant::now();
        host.start(&registry).await;
        wait_until("the host to give up", || async {
            host.crashed_workers().await.contains(id)
        })
        .await;
        assert!(started.elapsed() >= reap_grace() * MAX_RESPAWNS as u32);
        host.shutdown().await;
    }

    /// The registry was loaded while the script was still the approved one.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_worker_edited_since_its_approval_is_not_launched() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let id = "acme.edited";
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("worker.sh"), "exit 0\n").unwrap();
        install_worker(id, r#"["sh", "worker.sh"]"#);
        crate::plugin::reload_registry();
        let host = PluginHost::new(
            &home.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        std::fs::write(dir.join("worker.sh"), ": > ran\n").unwrap();
        let error = host.spawn_once(id, 0).await.unwrap_err().to_string();
        assert!(error.contains("not approved as it is"), "{error}");
        assert!(!dir.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn request_worker_fails_promptly_when_the_worker_is_torn_down() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        let hash = registry.get(plugin_id).unwrap().manifest_hash.clone();

        let waiter = tokio::spawn({
            let host = host.clone();
            async move {
                let started = Instant::now();
                let result = host
                    .request_worker(
                        worker_ref(plugin_id, &hash),
                        "mcp.rewrite",
                        json!({}),
                        Duration::from_secs(20),
                    )
                    .await;
                (result, started.elapsed())
            }
        });
        wait_until("the request to be pending", || async {
            host.pending.waiting(plugin_id) == 1
        })
        .await;

        host.restart_worker(plugin_id).await;
        let (result, elapsed) = waiter.await.unwrap();
        assert!(
            matches!(result, Err(WorkerRequestError::WorkerGone)),
            "{result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "must not wait for the timeout"
        );
        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn dropping_a_pending_request_forgets_it() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        let hash = registry.get(plugin_id).unwrap().manifest_hash.clone();

        let waiter = tokio::spawn({
            let host = host.clone();
            async move {
                host.request_worker(
                    worker_ref(plugin_id, &hash),
                    "mcp.rewrite",
                    json!({}),
                    Duration::from_secs(60),
                )
                .await
            }
        });
        wait_until("the request to be pending", || async {
            host.pending.waiting(plugin_id) == 1
        })
        .await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert_eq!(host.pending.waiting(plugin_id), 0);
        host.shutdown().await;
    }

    /// Replacing a worker clears what it published only when the new build
    /// declares another `[suggestions]` spec, and only once the old worker is
    /// stopped, so it cannot publish behind the clear.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn replacing_a_worker_clears_its_publication_only_when_the_spec_changed() {
        use crate::session::{update_config, CapabilityGrant, PluginConfig};

        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.suggester";
        let install = |version: &str, label: &str| {
            let manifest = format!(
                r#"
id = "{plugin_id}"
name = "Suggester"
version = "{version}"
api_version = 23
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
system = true
command = ["sleep", "600"]

[suggestions]

[[suggestions.sources]]
criterion = "assigned"
label = "{label}"
variables = []
"#
            );
            let dir = crate::plugin::plugins_dir().unwrap().join(plugin_id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
            update_config(|config| {
                config.plugins.insert(
                    plugin_id.to_string(),
                    PluginConfig {
                        grant: Some(CapabilityGrant {
                            manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                                manifest.as_bytes(),
                            ),
                            capabilities: vec!["runtime.worker".to_string()],
                            env_policy: None,
                            run_files: Default::default(),
                            takeover_policy: None,
                            adapter_digests: Default::default(),
                            granted_at: crate::time::Timestamp::now(),
                        }),
                        ..PluginConfig::default()
                    },
                );
            })
            .unwrap();
            crate::plugin::reload_registry()
        };
        let registry = install("1.0.0", "Assigned");
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        wait_until("the worker", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;
        // What the old worker published after the installer cleared, before the swap.
        host.api.with_suggestions_db(|conn, _| {
            conn.execute(
                "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', ?1, 0)",
                [plugin_id],
            )
            .unwrap();
        });
        let published = || {
            host.api.with_suggestions_db(|conn, _| {
                conn.query_row(
                    "SELECT COUNT(*) FROM suggestion_providers WHERE provider_id = ?1",
                    [plugin_id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
            })
        };

        let first = worker_pid(&host, plugin_id).await.unwrap();
        install("1.0.1", "Assigned");
        host.restart_worker(plugin_id).await;
        wait_until("the replacement", || async {
            worker_pid(&host, plugin_id)
                .await
                .is_some_and(|pid| pid != first)
        })
        .await;
        assert_eq!(published(), 1, "the same spec keeps what was published");

        let second = worker_pid(&host, plugin_id).await.unwrap();
        install("1.1.0", "Renamed");
        host.restart_worker(plugin_id).await;
        wait_until("the second replacement", || async {
            worker_pid(&host, plugin_id)
                .await
                .is_some_and(|pid| pid != second)
        })
        .await;
        assert_eq!(
            published(),
            0,
            "another spec clears it behind the old worker"
        );

        // An update that owes a clear keeps its marker through the installer's
        // own clear; the same spec is cleared behind the retired worker, which
        // then ends the obligation.
        crate::plugin::install::persist_suggestions_cleanup(plugin_id, true).unwrap();
        host.api.with_suggestions_db(|conn, _| {
            conn.execute(
                "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', ?1, 0)",
                [plugin_id],
            )
            .unwrap();
        });
        let third = worker_pid(&host, plugin_id).await.unwrap();
        install("1.1.1", "Renamed");
        host.restart_worker(plugin_id).await;
        wait_until("the third replacement", || async {
            worker_pid(&host, plugin_id)
                .await
                .is_some_and(|pid| pid != third)
        })
        .await;
        assert_eq!(published(), 0, "an owed clear runs for an unchanged spec");
        assert!(
            !crate::plugin::install::suggestions_cleanup_owed(plugin_id),
            "and ends the obligation"
        );
        host.shutdown().await;
    }

    /// A plugin that is gone from the registry has its published suggestions
    /// cleared once its worker stops; a merely disabled one keeps them.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn reconcile_clears_suggestions_of_an_uninstalled_plugin_only() {
        use crate::session::update_config;

        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&registry).await;
        wait_until("the worker", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;
        let published = || {
            host.api.with_suggestions_db(|conn, _| {
                conn.query_row(
                    "SELECT COUNT(*) FROM suggestion_providers WHERE provider_id = ?1",
                    [plugin_id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
            })
        };
        host.api.with_suggestions_db(|conn, _| {
            conn.execute(
                "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', ?1, 0)",
                [plugin_id],
            )
            .unwrap();
        });

        update_config(|config| config.plugins.get_mut(plugin_id).unwrap().enabled = false).unwrap();
        crate::plugin::reload_registry();
        host.reconcile().await;
        assert!(host.state.lock().await.running.is_empty());
        assert_eq!(published(), 1);

        update_config(|config| config.plugins.get_mut(plugin_id).unwrap().enabled = true).unwrap();
        crate::plugin::reload_registry();
        host.reconcile().await;
        wait_until("the worker again", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;

        // An uninstall while the daemon runs leaves its obligation until the
        // worker is retired and the clear behind it has succeeded.
        crate::plugin::install::persist_suggestions_cleanup(plugin_id, true).unwrap();
        update_config(|config| config.plugins.remove(plugin_id)).unwrap();
        std::fs::remove_dir_all(crate::plugin::plugins_dir().unwrap().join(plugin_id)).unwrap();
        crate::plugin::reload_registry();
        host.reconcile().await;
        assert!(host.state.lock().await.running.is_empty());
        assert_eq!(published(), 0);
        assert!(!crate::plugin::install::suggestions_cleanup_owed(plugin_id));
        host.shutdown().await;
    }

    /// Holds each stopped worker's teardown until the test lets it go.
    #[derive(Default)]
    struct GatedStop {
        stopping: tokio::sync::Notify,
        go: tokio::sync::Notify,
    }

    impl SessionRpc for GatedStop {
        fn call<'a>(
            self: Arc<Self>,
            _: &'a PluginRpcContext,
            _: &'a str,
            _: &'a Value,
        ) -> futures_util::future::BoxFuture<
            'a,
            Result<Value, crate::plugin::host_api::DispatchError>,
        > {
            unreachable!()
        }

        fn start_errors(&self) -> Arc<crate::acp::control_cache::ControlStateCache> {
            Default::default()
        }

        fn worker_stopped<'a>(&'a self, _: &'a str) -> futures_util::future::BoxFuture<'a, ()> {
            Box::pin(async {
                self.stopping.notify_one();
                self.go.notified().await;
            })
        }

        fn ask_user(&self) -> &dyn crate::plugin::ask_user::AskUser {
            unreachable!()
        }
    }

    /// A stopped worker's teardown clears sessions and suggestions by plugin id, so a replacement
    /// installed meanwhile launches only after it and keeps what it publishes.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_replacement_launches_only_after_the_withdrawn_workers_teardown() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let gate = Arc::new(GatedStop::default());
        let host = PluginHost::new(
            &home.path().join("host"),
            "default",
            Some(gate.clone()),
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&crate::plugin::reload_registry()).await;
        wait_until("the worker", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;

        let dir = crate::plugin::plugins_dir().unwrap().join(plugin_id);
        std::fs::remove_dir_all(dir).unwrap();
        crate::plugin::reload_registry();
        let reconcile = || {
            let host = host.clone();
            tokio::spawn(async move { host.reconcile().await })
        };
        let withdrawal = reconcile();
        gate.stopping.notified().await;

        install_sleeper(plugin_id);
        crate::plugin::reload_registry();
        let mut install = reconcile();
        let early = tokio::time::timeout(Duration::from_millis(300), &mut install).await;
        assert!(early.is_err(), "the install waits for the teardown");
        assert!(!host.state.lock().await.running.contains_key(plugin_id));

        gate.go.notify_one();
        withdrawal.await.unwrap();
        install.await.unwrap();
        wait_until("the replacement", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;
        gate.go.notify_one();
        host.shutdown().await;
    }

    /// A withdrawal stops its worker while the config cannot be read, and no other worker.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_withdrawal_applies_while_the_config_is_unreadable() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let index = home.path().join("featured.toml");
        let withdraw = |ids: &[&str]| {
            let entry = |id| {
                format!("[plugins.\"{id}\"]\nsource = \"gh:{id}\"\nversions = {{}}\nrevoked = [\"1.0.0\"]\n")
            };
            std::fs::write(&index, ids.iter().map(entry).collect::<String>()).unwrap();
        };
        withdraw(&[]);
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        let ids = ["acme.first", "acme.gone", "acme.kept"];
        ids.iter().for_each(|id| install_sleeper(id));
        let host = PluginHost::new(
            &home.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&crate::plugin::reload_registry()).await;
        for id in ids {
            wait_until("the worker", || async {
                worker_pid(&host, id).await.is_some()
            })
            .await;
        }
        let kept = worker_pid(&host, "acme.kept").await;

        // An update check publishes the first withdrawal before the follower sees it.
        withdraw(&["acme.first"]);
        crate::plugin::reload_registry();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::write(config, "not toml").unwrap();
        assert!(crate::session::Config::load().is_err());

        let mut applied = Some(1);
        let apply = crate::plugin::featured_remote::apply_stored;
        for withdrawn in [&ids[..1], &ids[..2]] {
            withdraw(withdrawn);
            let id = withdrawn[withdrawn.len() - 1];
            assert!(apply(&mut applied).await, "{id}");
            host.reconcile().await;
            assert_eq!(worker_pid(&host, id).await, None, "{id}");
            assert_eq!(worker_pid(&host, "acme.kept").await, kept);
            assert_eq!(applied, Some(1), "the full reload stays due");
        }
        host.shutdown().await;
    }

    /// An update whose worker restart failed leaves the old version's worker running.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_withdrawal_replaces_a_worker_that_an_update_left_running() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let id = "acme.sleeper";
        install_sleeper(id);
        let host = PluginHost::new(
            &home.path().join("host"),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&crate::plugin::reload_registry()).await;
        wait_until("the worker", || async {
            worker_pid(&host, id).await.is_some()
        })
        .await;
        let old = worker_pid(&host, id).await;

        let path = crate::plugin::plugins_dir().unwrap().join(id);
        let path = path.join("aoe-plugin.toml");
        let manifest = std::fs::read_to_string(&path).unwrap();
        let manifest = manifest.replace("1.0.0", "2.0.0");
        std::fs::write(&path, &manifest).unwrap();
        crate::session::update_config(|config| {
            let grant = config.plugins.get_mut(id).unwrap().grant.as_mut().unwrap();
            grant.manifest_hash = aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes());
        })
        .unwrap();
        crate::plugin::reload_registry();
        host.reconcile().await;
        assert_eq!(worker_pid(&host, id).await, old);

        let index = home.path().join("featured.toml");
        let entry = format!("[plugins.\"{id}\"]\nsource = \"gh:{id}\"\nversions = {{}}\n");
        std::fs::write(&index, entry + "revoked = [\"1.0.0\"]\n").unwrap();
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        host.reconcile().await;
        wait_until("the installed version's worker", || async {
            worker_pid(&host, id)
                .await
                .is_some_and(|pid| Some(pid) != old)
        })
        .await;
        let new = worker_pid(&host, id).await;
        host.reconcile().await;
        assert_eq!(worker_pid(&host, id).await, new);
        host.shutdown().await;
    }

    /// A daemon that starts with a persisted marker clears the old publication
    /// before any worker launches.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn start_settles_an_owed_cleanup_before_launching_workers() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        let registry = crate::plugin::reload_registry();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.api.with_suggestions_db(|conn, _| {
            conn.execute(
                "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', ?1, 0)",
                [plugin_id],
            )
            .unwrap();
        });
        crate::plugin::install::persist_suggestions_cleanup(plugin_id, true).unwrap();

        host.start(&registry).await;

        let left = host.api.with_suggestions_db(|conn, _| {
            conn.query_row(
                "SELECT COUNT(*) FROM suggestion_providers WHERE provider_id = ?1",
                [plugin_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        });
        assert_eq!(left, 0, "the old publication is gone");
        assert!(!crate::plugin::install::suggestions_cleanup_owed(plugin_id));
        host.shutdown().await;
    }

    /// A marker whose worker is not running is settled by the next reconcile:
    /// for an uninstalled provider that was disabled, and for a same-ID
    /// reinstall, before the fresh worker launches.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn reconcile_settles_an_owed_cleanup_that_no_worker_owns() {
        use crate::session::update_config;

        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let plugin_id = "acme.sleeper";
        install_sleeper(plugin_id);
        update_config(|config| config.plugins.get_mut(plugin_id).unwrap().enabled = false).unwrap();
        let host = PluginHost::new(
            &temp.path().join("host"),
            "default",
            None,
            std::sync::Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        host.start(&crate::plugin::reload_registry()).await;
        let publish_and_owe = || {
            host.api.with_suggestions_db(|conn, _| {
                conn.execute(
                    "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', ?1, 0)",
                    [plugin_id],
                )
                .unwrap();
            });
            crate::plugin::install::persist_suggestions_cleanup(plugin_id, true).unwrap();
        };
        let published = || {
            host.api.with_suggestions_db(|conn, _| {
                conn.query_row(
                    "SELECT COUNT(*) FROM suggestion_providers WHERE provider_id = ?1",
                    [plugin_id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
            })
        };

        // Uninstalled while disabled: no worker was ever retired for it.
        publish_and_owe();
        update_config(|config| config.plugins.remove(plugin_id)).unwrap();
        std::fs::remove_dir_all(crate::plugin::plugins_dir().unwrap().join(plugin_id)).unwrap();
        crate::plugin::reload_registry();
        host.reconcile().await;
        assert_eq!(published(), 0);
        assert!(!crate::plugin::install::suggestions_cleanup_owed(plugin_id));

        // Reinstalled under the same id while the daemon stays up.
        publish_and_owe();
        install_sleeper(plugin_id);
        crate::plugin::reload_registry();
        host.reconcile().await;
        wait_until("the fresh worker", || async {
            worker_pid(&host, plugin_id).await.is_some()
        })
        .await;
        assert_eq!(published(), 0, "the old rows were cleared first");
        assert!(!crate::plugin::install::suggestions_cleanup_owed(plugin_id));
        host.shutdown().await;
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// A desired plugin with no running worker is launched; nothing is torn down.
    #[test]
    fn plan_reconcile_launches_missing() {
        let (launch, teardown, truncated) =
            plan_reconcile(&set(&["a", "b"]), &set(&[]), &set(&[]), MAX_WORKERS);
        assert_eq!(launch, vec!["a".to_string(), "b".to_string()]);
        assert!(teardown.is_empty());
        assert!(!truncated);
    }

    /// A running worker whose plugin is no longer desired is torn down.
    #[test]
    fn plan_reconcile_tears_down_extras() {
        let (launch, teardown, truncated) =
            plan_reconcile(&set(&["a"]), &set(&["a", "b"]), &set(&[]), MAX_WORKERS);
        assert!(launch.is_empty());
        assert_eq!(teardown, vec!["b".to_string()]);
        assert!(!truncated);
    }

    /// Desired == running is a no-op: reconcile is idempotent.
    #[test]
    fn plan_reconcile_idempotent() {
        let (launch, teardown, truncated) =
            plan_reconcile(&set(&["a"]), &set(&["a"]), &set(&[]), MAX_WORKERS);
        assert!(launch.is_empty());
        assert!(teardown.is_empty());
        assert!(!truncated);
    }

    /// A crash-tombstoned plugin is not relaunched, even though it is desired.
    #[test]
    fn plan_reconcile_skips_crashed() {
        let (launch, teardown, truncated) =
            plan_reconcile(&set(&["a"]), &set(&[]), &set(&["a"]), MAX_WORKERS);
        assert!(launch.is_empty(), "crashed plugin must not be relaunched");
        assert!(teardown.is_empty());
        assert!(!truncated);
    }

    /// The cap bounds launches and flags truncation so the caller can warn.
    #[test]
    fn plan_reconcile_cap_truncates() {
        let (launch, teardown, truncated) =
            plan_reconcile(&set(&["a", "b", "c"]), &set(&[]), &set(&[]), 2);
        assert_eq!(launch, vec!["a".to_string(), "b".to_string()]);
        assert!(teardown.is_empty());
        assert!(truncated);
    }

    /// A disable clears the crash tombstone (reconcile's `crashed.retain` step),
    /// so a subsequent enable relaunches the plugin: an off then on is a retry.
    #[test]
    fn crash_tombstone_cleared_on_disable_allows_retry() {
        let mut crashed = set(&["a"]);

        // Disable: `a` leaves the desired set, so reconcile drops its tombstone.
        let desired_off = set(&[]);
        crashed.retain(|id| desired_off.contains(id));
        assert!(
            crashed.is_empty(),
            "disable must forget the crash tombstone"
        );

        // Re-enable: `a` is desired, no longer tombstoned, not running -> launch.
        let (launch, _, _) = plan_reconcile(&set(&["a"]), &set(&[]), &crashed, MAX_WORKERS);
        assert_eq!(launch, vec!["a".to_string()]);
    }

    fn queue_test_host() -> (tempfile::TempDir, Arc<PluginHost>) {
        let tmp = tempfile::tempdir().unwrap();
        let host = PluginHost::new(
            tmp.path(),
            "default",
            None,
            Arc::new(crate::runtime_work::RuntimeWork::default()),
        )
        .unwrap();
        (tmp, host)
    }

    async fn wait_queued(rx: &mpsc::UnboundedReceiver<WorkerInput>, len: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while rx.len() < len {
            assert!(Instant::now() < deadline, "frame never queued");
            tokio::task::yield_now().await;
        }
    }

    fn test_cli_worker() -> crate::plugin::registry::LoadedPlugin {
        crate::plugin::registry::LoadedPlugin {
            manifest: aoe_plugin_api::PluginManifest::from_toml_str(
                "id = \"acme.cli\"\nname = \"CLI\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 [[commands]]\nid = \"status\"\ncli = \"daemon\"\n",
            )
            .unwrap(),
            enabled: true,
            granted: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: "sha256:selection".into(),
        }
    }

    fn disable_test_cli_worker(mut plugin: crate::plugin::registry::LoadedPlugin) {
        plugin.enabled = false;
        *crate::plugin::REGISTRY
            .write()
            .unwrap_or_else(|e| e.into_inner()) =
            Some(Arc::new(PluginRegistry::from_test_plugins(vec![plugin])));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stale_cli_selection_does_not_queue_to_a_matching_live_worker() {
        let (_tmp, host) = queue_test_host();
        let plugin = test_cli_worker();
        let mut stdin = host
            .register_test_inbound(plugin.id(), &plugin.manifest_hash)
            .await;
        let _restore = crate::plugin::install_test_registry(vec![plugin.clone()]);
        let snapshot = crate::plugin::registry();
        let selected = snapshot.active().find(|p| p.id() == plugin.id()).unwrap();
        let table = host.state.lock().await;
        let call = host.request_active_worker(
            worker_ref(selected.id(), &selected.manifest_hash),
            "plugin.command.run",
            json!({"command_id":"status","argv":[]}),
            RequestInstant::now() + Duration::from_secs(30),
            std::future::ready(Ok(())),
        );
        tokio::pin!(call);
        assert!(futures_util::poll!(call.as_mut()).is_pending());

        disable_test_cli_worker(plugin);
        drop(table);
        tokio::select! {
            frame = stdin.recv() => panic!("stale selection queued: {frame:?}"),
            result = &mut call => assert!(matches!(result, Err(WorkerRequestError::Superseded))),
        }
        assert!(matches!(
            stdin.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn writer_refuses_a_cli_request_disabled_after_enqueue() {
        let (_tmp, host) = queue_test_host();
        let plugin = test_cli_worker();
        let stdin = host
            .register_test_inbound(plugin.id(), &plugin.manifest_hash)
            .await;
        let _restore = crate::plugin::install_test_registry(vec![plugin.clone()]);
        let snapshot = crate::plugin::registry();
        let selected = snapshot.active().find(|p| p.id() == plugin.id()).unwrap();
        let call = host.request_active_worker(
            worker_ref(selected.id(), &selected.manifest_hash),
            "plugin.command.run",
            json!({"command_id":"status","argv":[]}),
            RequestInstant::now() + Duration::from_secs(30),
            std::future::ready(Ok(())),
        );
        tokio::pin!(call);
        assert!(futures_util::poll!(call.as_mut()).is_pending());
        assert_eq!(stdin.len(), 1);
        disable_test_cli_worker(plugin);

        let sender = host.state.lock().await.running[selected.id()]
            .inbound
            .clone()
            .unwrap();
        sender
            .send(WorkerInput::Reliable("fence\n".into()))
            .unwrap();
        let (writer, reader) = tokio::io::duplex(128);
        let (_status_tx, status_rx) = mpsc::channel(1);
        let task = tokio::spawn(write_stdin(writer, stdin, status_rx, host.pending.clone()));
        assert!(matches!(call.await, Err(WorkerRequestError::Superseded)));
        let line = BufReader::new(reader).lines().next_line().await.unwrap();
        assert_eq!(line.as_deref(), Some("fence"));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn writer_skips_an_expired_request_still_registered_by_its_caller() {
        let (_tmp, host) = queue_test_host();
        let stdin = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let expired = CallTicket::new(host.next_request_id());
        let live = CallTicket::new(host.next_request_id());
        let call = |ticket, seconds| {
            host.request_worker_as(
                ticket,
                worker_ref("acme.hook", "sha256:v1"),
                "plugin.command.run",
                json!({}),
                Duration::ZERO,
                Duration::from_secs(seconds),
            )
        };
        let short = call(&expired, 1);
        let long = call(&live, 30);
        tokio::pin!(short, long);
        assert!(futures_util::poll!(short.as_mut()).is_pending());
        assert!(futures_util::poll!(long.as_mut()).is_pending());
        assert_eq!(stdin.len(), 2);

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(host.pending.is_registered(expired.id()));
        let (writer, reader) = tokio::io::duplex(128);
        let (_status_tx, status_rx) = mpsc::channel(1);
        let task = tokio::spawn(write_stdin(writer, stdin, status_rx, host.pending.clone()));
        let mut lines = BufReader::new(reader).lines();
        let line = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["id"], live.id());
        assert!(host.pending.is_registered(expired.id()));
        task.abort();
    }

    /// A request whose caller timed out while the worker was not reading never reaches stdin,
    /// but live requests queued around it do.
    #[tokio::test]
    async fn abandoned_request_is_not_written_once_stdin_drains() {
        let (_tmp, host) = queue_test_host();
        let rx = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let call = |method: &'static str, timeout: Duration| {
            let host = host.clone();
            tokio::spawn(async move {
                host.request_worker(
                    worker_ref("acme.hook", "sha256:v1"),
                    method,
                    json!({}),
                    timeout,
                )
                .await
            })
        };
        let live_a = call("test.a", Duration::from_secs(60));
        wait_queued(&rx, 1).await;
        let abandoned = call("test.b", Duration::from_millis(50)).await.unwrap();
        assert!(matches!(abandoned, Err(WorkerRequestError::Timeout)));
        let live_c = call("test.c", Duration::from_secs(60));
        wait_queued(&rx, 3).await;

        // The pipe holds less than one frame, so the writer stalls until the reader drains.
        let (writer, reader) = tokio::io::duplex(8);
        let (_status_tx, status_rx) = mpsc::channel(1);
        tokio::spawn(write_stdin(writer, rx, status_rx, host.pending.clone()));

        let mut lines = BufReader::new(reader).lines();
        let mut read = Vec::new();
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("a live request is written")
                .unwrap()
                .expect("the writer keeps the pipe open");
            read.push(serde_json::from_str::<Value>(&line).unwrap()["method"].clone());
        }
        assert_eq!(read, [json!("test.a"), json!("test.c")]);
        live_a.abort();
        live_c.abort();
    }

    /// Timed-out requests keep their frame queued behind a stalled worker, so the count of
    /// queued requests is capped instead of growing with every abandoned call.
    #[tokio::test]
    async fn queued_requests_are_capped_but_reliable_frames_are_not() {
        let (_tmp, host) = queue_test_host();
        let mut stalled = host.register_test_inbound("acme.hook", "sha256:v1").await;
        let call = || {
            host.request_worker(
                worker_ref("acme.hook", "sha256:v1"),
                "mcp.rewrite",
                json!({}),
                Duration::from_millis(20),
            )
        };
        for _ in 0..MAX_QUEUED_HOST_REQUESTS {
            assert!(matches!(call().await, Err(WorkerRequestError::Timeout)));
        }
        assert!(matches!(call().await, Err(WorkerRequestError::QueueFull)));

        assert!(
            host.notify_worker("acme.hook", "ping", json!({})).await,
            "a notification is accepted with the request cap exhausted"
        );
        let mut frames = Vec::new();
        while let Ok(frame) = stalled.try_recv() {
            frames.push(frame);
        }
        assert_eq!(frames.len(), MAX_QUEUED_HOST_REQUESTS + 1);
        assert!(matches!(frames.last(), Some(WorkerInput::Reliable(_))));
    }
}
