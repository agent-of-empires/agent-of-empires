//! Native runtime identity, immutable snapshots, and stream delivery.

use std::{
    collections::HashMap,
    future::Future,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::{IntoResponse, Response},
    Extension, Json,
};
use tokio::{
    sync::{oneshot, watch, Mutex, Notify},
    task::JoinSet,
};
use tracing::Instrument;

use super::{
    principal::{authorize, Capability, Principal},
    AppState,
};
use crate::daemon::{
    CreationProgress, RuntimeCapabilities, RuntimeContents, RuntimeCursor, RuntimeFrame,
    RuntimeHealth, RuntimeInfo, RuntimeSnapshot, RUNTIME_PROTOCOL_VERSION,
};

pub(crate) struct NativeRuntime {
    epoch: String,
    namespace: String,
    tmux_socket: Option<String>,
    snapshots: watch::Sender<Option<Arc<PublishedSnapshot>>>,
    /// Latest advisory creation progress. Only local-owner streams are sent
    /// it, so it stays a `watch` full-state value rather than a log.
    creation_progress: watch::Sender<Arc<Vec<CreationProgress>>>,
    sandbox_progress: watch::Sender<Vec<crate::daemon::SandboxProgress>>,
    owner_diagnostics: watch::Sender<Arc<Vec<crate::daemon::OwnerLoadDiagnostic>>>,
    purge_namespace: watch::Sender<std::sync::Weak<tokio::sync::OwnedRwLockReadGuard<()>>>,
    publish_lane: Mutex<()>,
    wake: Notify,
    terminal_wake: Notify,
    /// Completed `project_sessions` runs, for tests and benches.
    projection_runs: std::sync::atomic::AtomicU64,
    /// Bumped by writers of projection inputs that do not wake the publisher.
    projection_generation: std::sync::atomic::AtomicU64,
    /// Inputs the last projection started from, and when.
    projected: std::sync::Mutex<Option<(ProjectionInputs, Instant)>>,
    hooks: crate::status_hooks::StatusHooks,
    /// Boot seed corrections since the last publish: the boot status and the seeded one.
    boot_seeded:
        std::sync::Mutex<HashMap<String, (crate::session::Status, crate::session::Status)>>,
    pub(crate) work: Arc<RuntimeWork>,
}

/// A timer tick re-projects at least this often even when no input changed.
const PROJECTION_SAFETY_NET: Duration = Duration::from_secs(30);

/// What `project_sessions` reads that changes without waking the publisher.
/// The rest (disk config, wall-clock expiry) is covered by [`PROJECTION_SAFETY_NET`].
#[derive(Clone, PartialEq)]
struct ProjectionInputs {
    generation: u64,
    mutation_epoch: u64,
    events: u64,
    workers: HashMap<
        String,
        (
            crate::daemon::AcpWorkerState,
            Option<crate::daemon::AcpWorkerStart>,
        ),
    >,
    /// Plugin report prompt identity for pane sessions, so a new approval
    /// republishes without waiting for the safety net.
    pane_prompts: HashMap<String, Option<String>>,
}

/// Whether a timer tick must project. Wake-driven ticks always do.
fn should_project_on_tick(
    last: Option<&(ProjectionInputs, Instant)>,
    current: &ProjectionInputs,
    now: Instant,
) -> bool {
    last.is_none_or(|(inputs, at)| {
        inputs != current || now.saturating_duration_since(*at) >= PROJECTION_SAFETY_NET
    })
}

pub(crate) struct PublishedSnapshot {
    pub value: RuntimeSnapshot,
    frame: Message,
    mutation_epoch: u64,
}

#[derive(Default)]
pub(crate) struct RuntimeWork {
    tasks: std::sync::Mutex<JoinSet<()>>,
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
}

#[derive(Debug)]
pub(crate) enum RuntimeWorkError {
    ShuttingDown,
    Interrupted,
}

impl RuntimeWork {
    pub(crate) fn with_shutdown(shutdown: tokio_util::sync::CancellationToken) -> Self {
        Self {
            tasks: std::sync::Mutex::new(JoinSet::new()),
            shutdown,
        }
    }

    fn enqueue_work<F>(work: &mut JoinSet<()>, name: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        while let Some(result) = work.try_join_next() {
            if let Err(error) = result {
                tracing::error!(target: "task.panic", %error, "runtime work failed");
            }
        }
        work.spawn(crate::task_util::supervise(
            name,
            crate::task_util::PanicPolicy::Log,
            future.instrument(tracing::Span::current()),
        ));
    }

    pub(crate) fn spawn<F>(&self, name: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        Self::enqueue_work(
            &mut self.tasks.lock().expect("runtime work registry poisoned"),
            name,
            future,
        );
    }

    pub(crate) async fn run<F, R>(
        &self,
        name: &'static str,
        future: F,
    ) -> Result<R, RuntimeWorkError>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        let response = {
            let mut work = self.tasks.lock().expect("runtime work registry poisoned");
            if self.shutdown.is_cancelled() {
                return Err(RuntimeWorkError::ShuttingDown);
            }
            let (sender, receiver) = oneshot::channel();
            Self::enqueue_work(&mut work, name, async move {
                let result = future.await;
                let _ = sender.send(result);
            });
            receiver
        };
        response.await.map_err(|_| RuntimeWorkError::Interrupted)
    }

    // Stop admissions first. Descendants may enqueue while their parents drain.
    pub(crate) async fn drain(&self) {
        loop {
            let mut pending = {
                let mut work = self.tasks.lock().expect("runtime work registry poisoned");
                if work.is_empty() {
                    return;
                }
                std::mem::take(&mut *work)
            };
            while let Some(result) = pending.join_next().await {
                if let Err(error) = result {
                    tracing::error!(target: "task.panic", %error, "runtime work failed");
                }
            }
        }
    }
}

struct SandboxProgressGuard {
    state: Arc<AppState>,
    operation_id: String,
}

impl Drop for SandboxProgressGuard {
    fn drop(&mut self) {
        self.state.runtime.sandbox_progress.send_modify(|progress| {
            progress.retain(|item| item.operation_id != self.operation_id);
        });
    }
}

pub(crate) fn sandbox_reporter(
    state: Arc<AppState>,
    session_id: &str,
    profile: &str,
) -> (crate::migrations::progress::Reporter, impl Drop) {
    let operation_id = uuid::Uuid::new_v4().to_string();
    state.runtime.sandbox_progress.send_modify(|progress| {
        progress.push(crate::daemon::SandboxProgress {
            operation_id: operation_id.clone(),
            session_id: session_id.to_owned(),
            profile: profile.to_owned(),
            activity: "starting".into(),
        });
    });
    let guard = SandboxProgressGuard {
        state: state.clone(),
        operation_id: operation_id.clone(),
    };
    let console = std::sync::Mutex::new(crate::migrations::progress::ConsoleProgress::default());
    let log = crate::migrations::progress::tracing_reporter();
    let reporter = Arc::new(move |event: crate::migrations::progress::Event| {
        log(event.clone());
        update_sandbox_progress(
            &state.runtime.sandbox_progress,
            &operation_id,
            &console,
            event,
        );
    });
    (reporter, guard)
}

fn update_sandbox_progress(
    progress: &watch::Sender<Vec<crate::daemon::SandboxProgress>>,
    operation_id: &str,
    console: &std::sync::Mutex<crate::migrations::progress::ConsoleProgress>,
    event: crate::migrations::progress::Event,
) {
    let Ok(mut console) = console.lock() else {
        return;
    };
    console.apply(event);
    let activity = console.activity().unwrap_or_else(|| "finishing".into());
    progress.send_modify(|progress| {
        if let Some(item) = progress
            .iter_mut()
            .find(|item| item.operation_id == operation_id)
        {
            item.activity = activity.chars().take(512).collect();
        }
    });
}

impl NativeRuntime {
    pub(crate) fn new(
        namespace: String,
        tmux_socket: Option<String>,
        work: Arc<RuntimeWork>,
    ) -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            namespace,
            tmux_socket,
            snapshots: watch::channel(None).0,
            creation_progress: watch::channel(Arc::new(Vec::new())).0,
            sandbox_progress: watch::channel(Vec::new()).0,
            owner_diagnostics: watch::channel(Arc::new(Vec::new())).0,
            purge_namespace: watch::channel(std::sync::Weak::new()).0,
            publish_lane: Mutex::new(()),
            wake: Notify::new(),
            terminal_wake: Notify::new(),
            projection_runs: std::sync::atomic::AtomicU64::new(0),
            projection_generation: std::sync::atomic::AtomicU64::new(0),
            projected: std::sync::Mutex::new(None),
            hooks: Default::default(),
            boot_seeded: Default::default(),
            work,
        }
    }

    pub(crate) async fn purge_namespace_lease(
        &self,
        namespace: &Arc<tokio::sync::RwLock<()>>,
    ) -> Arc<tokio::sync::OwnedRwLockReadGuard<()>> {
        let mut fresh = Some(namespace.clone().read_owned().await);
        let mut lease = None;
        self.purge_namespace.send_if_modified(|current| {
            if let Some(active) = current.upgrade() {
                lease = Some(active);
                false
            } else {
                let active = Arc::new(fresh.take().expect("fresh namespace guard"));
                *current = Arc::downgrade(&active);
                lease = Some(active);
                true
            }
        });
        lease.expect("namespace lease initialized")
    }

    pub(crate) fn active_purge_namespace_lease(
        &self,
    ) -> Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>> {
        self.purge_namespace.borrow().upgrade()
    }

    // A fresh read can wait behind a writer blocked by the purge being abandoned.
    pub(crate) async fn abandon_namespace_lease(
        &self,
        namespace: &Arc<tokio::sync::RwLock<()>>,
    ) -> Arc<tokio::sync::OwnedRwLockReadGuard<()>> {
        let mut leases = self.purge_namespace.subscribe();
        let acquire = self.purge_namespace_lease(namespace);
        tokio::pin!(acquire);
        loop {
            if let Some(active) = leases.borrow_and_update().upgrade() {
                return active;
            }
            tokio::select! {
                acquired = &mut acquire => return acquired,
                _ = leases.changed() => {}
            }
        }
    }

    fn capabilities(&self, state: &AppState, health: &RuntimeHealth) -> RuntimeCapabilities {
        let mutations = !state.read_only && *health == RuntimeHealth::Healthy;
        RuntimeCapabilities {
            mutations,
            native_interaction: mutations && !state.cityhall_mode && self.tmux_socket.is_some(),
        }
    }

    // Call only after releasing commit guards. Capture never acquires storage or identity locks.
    pub(crate) async fn publish(
        &self,
        state: &Arc<AppState>,
    ) -> anyhow::Result<Arc<PublishedSnapshot>> {
        let _lane = self.publish_lane.lock().await;
        let _publication = state.publication.read().await;
        let boot_seeded = std::mem::take(
            &mut *self
                .boot_seeded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let inputs = self.projection_inputs(state).await;
        let mutation_epoch = inputs.mutation_epoch;
        let health = state.canonical_health.read().await.clone();
        let project_started = std::time::Instant::now();
        let mut sessions = super::api::sessions::project_sessions(state, &inputs.workers).await;
        let project_ms = project_started.elapsed().as_secs_f64() * 1000.0;
        self.projection_runs.fetch_add(1, Ordering::Relaxed);
        let metadata = state.canonical_metadata.read().await;
        let workspace_ordering =
            super::api::sessions::compute_merged_ordering(&sessions, &metadata.workspace_ordering);
        super::api::sessions::rank_by_workspace(&mut sessions, &workspace_ordering);
        let contents = RuntimeContents {
            capabilities: self.capabilities(state, &health),
            health,
            default_profile: metadata.default_profile.clone(),
            sessions,
            profiles: metadata.profiles.clone(),
            workspace_ordering,
            placed_workspaces: metadata.workspace_ordering.clone(),
            repository_order: metadata.repository_order.clone(),
            global_projects: metadata.global_projects.clone(),
            sidebar_view: crate::session::config::SidebarView {
                web_plugin_sort: state
                    .web_plugin_sort
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                ..metadata.sidebar_view.clone()
            },
        };
        if contents.health == RuntimeHealth::Healthy {
            self.owner_diagnostics.send_if_modified(|current| {
                if current.is_empty() {
                    return false;
                }
                *current = Arc::new(Vec::new());
                true
            });
        } else {
            let diagnostics = state
                .canonical_diagnostics
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.owner_diagnostics.send_if_modified(|current| {
                if current.as_ref() == &*diagnostics {
                    return false;
                }
                *current = Arc::new(diagnostics.clone());
                true
            });
        }
        let previous = self.snapshots.borrow().clone();
        if let Some(previous) = &previous {
            if previous.mutation_epoch == mutation_epoch && previous.value.contents == contents {
                tracing::debug!(target: "server.runtime", project_ms, changed = false, "projected");
                self.hooks
                    .reconcile(&contents.sessions, &metadata.status_hooks);
                self.record_projected(inputs);
                return Ok(previous.clone());
            }
        }
        tracing::debug!(target: "server.runtime", project_ms, changed = true, "projected");
        let revision = previous
            .as_ref()
            .map_or(Some(1), |previous| {
                previous.value.cursor.revision.checked_add(1)
            })
            .ok_or_else(|| anyhow::anyhow!("runtime revision exhausted"))?;
        let value = RuntimeSnapshot {
            cursor: RuntimeCursor {
                epoch: self.epoch.clone(),
                revision,
            },
            contents,
        };
        let frame = Message::Text(serde_json::to_string(&RuntimeFrame::Snapshot(&value))?.into());
        let published = Arc::new(PublishedSnapshot {
            value,
            frame,
            mutation_epoch,
        });
        self.snapshots.send_replace(Some(published.clone()));
        self.record_projected(inputs);
        self.hooks
            .reconcile(&published.value.contents.sessions, &metadata.status_hooks);
        let mut hooks = Vec::new();
        if let Some(previous) =
            previous.filter(|_| metadata.status_hooks.values().any(|config| config.enabled))
        {
            let old_statuses: std::collections::HashMap<_, _> = previous
                .value
                .contents
                .sessions
                .iter()
                .map(|row| (row.id.as_str(), row.status.as_str()))
                .collect();
            let changed_at = crate::time::Timestamp::now();
            for row in &published.value.contents.sessions {
                let Some(config) = metadata
                    .status_hooks
                    .get(&row.profile)
                    .filter(|config| config.enabled)
                else {
                    continue;
                };
                let Some(old) = old_statuses
                    .get(row.id.as_str())
                    .and_then(|status| crate::session::Status::from_api_str(status))
                else {
                    continue;
                };
                let Some(new) =
                    crate::session::Status::from_api_str(&row.status).filter(|new| *new != old)
                else {
                    continue;
                };
                if boot_seeded.get(&row.id) == Some(&(old, new)) {
                    continue;
                }
                let context = crate::status_hooks::StatusHookContext {
                    session_id: row.id.clone(),
                    session_title: row.title.clone(),
                    project_path: row.project_path.clone(),
                    profile: row.profile.clone(),
                    tool: row.tool.clone(),
                    group_path: row.group_path.clone(),
                    old_status: old,
                    new_status: new,
                    changed_at,
                };
                if let Some(hook) =
                    self.hooks
                        .prepare_transition(context, config, self.work.shutdown.clone())
                {
                    hooks.push(hook);
                }
            }
        }
        drop(metadata);
        drop(_publication);
        drop(_lane);
        for hook in hooks {
            self.work.spawn("status.hook", hook);
        }
        Ok(published)
    }

    /// Read before projecting, so a change during the projection is seen by the next tick.
    /// `publish` projects from `workers` itself, so the recorded snapshot is what was published.
    async fn projection_inputs(&self, state: &AppState) -> ProjectionInputs {
        let instances: Vec<crate::session::Instance> = {
            let instances = state.instances.read().await;
            instances
                .iter()
                .filter(|inst| {
                    !inst.is_structured()
                        && !inst.is_archived()
                        && !inst.is_trashed()
                        && crate::plugin::agent_integration::replies_configured(inst)
                })
                .cloned()
                .collect()
        };
        let pane_prompts = tokio::task::spawn_blocking(move || {
            instances
                .into_iter()
                .map(|inst| {
                    let identity =
                        crate::plugin::agent_integration::snapshot(&inst).and_then(|snapshot| {
                            snapshot.prompt.as_ref().map(|prompt| {
                                crate::plugin::agent_integration::prompt_nonce(&snapshot, prompt)
                            })
                        });
                    (inst.id, identity)
                })
                .collect()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(target: "server.runtime", %error, "pane prompt projection input failed");
            HashMap::new()
        });
        ProjectionInputs {
            generation: self.projection_generation.load(Ordering::SeqCst),
            mutation_epoch: state.mutation_epoch.load(Ordering::SeqCst),
            events: state.acp_event_store.revision(),
            workers: state.acp_supervisor.worker_states_snapshot().await,
            pane_prompts,
        }
    }

    fn record_projected(&self, inputs: ProjectionInputs) {
        *self
            .projected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((inputs, Instant::now()));
    }

    /// Mark a projection input changed by a writer that does not request a publish.
    /// Current writers: `set_dormant_in_memory`, the identity poller drain, the smart-rename
    /// sets (`InflightGuard`, `try_smart_rename`, manual rename), and a pane approval's
    /// accepted answer. A new writer of state `project_sessions` reads must call this, or the
    /// change waits for the safety net.
    pub(crate) fn bump_projection(&self) {
        self.projection_generation.fetch_add(1, Ordering::SeqCst);
    }

    async fn timer_tick_projects(&self, state: &AppState, now: Instant) -> bool {
        let current = self.projection_inputs(state).await;
        let last = self
            .projected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        should_project_on_tick(last.as_ref(), &current, now)
    }

    pub(crate) async fn snapshot(
        &self,
        state: &Arc<AppState>,
    ) -> anyhow::Result<Arc<PublishedSnapshot>> {
        let snapshot = self.snapshots.borrow().clone();
        match snapshot {
            Some(snapshot) => Ok(snapshot),
            None => self.publish(state).await,
        }
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.snapshots.receiver_count() != 0
    }

    /// Replace the advisory creation progress. Never fails and never blocks:
    /// the owning creation is mid-flight and the value is display-only.
    pub(crate) fn publish_creation_progress(&self, progress: Vec<CreationProgress>) {
        self.creation_progress.send_replace(Arc::new(progress));
    }

    /// Keep a boot seed's status correction out of status hooks. Call under the
    /// `publication` write guard, so the next publish projects the seeded row.
    pub(crate) fn note_boot_seed(
        &self,
        id: String,
        boot: crate::session::Status,
        seeded: crate::session::Status,
    ) {
        self.boot_seeded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, (boot, seeded));
    }

    pub(crate) fn request_publish(&self) {
        self.wake.notify_one();
    }

    /// Test-only: whether a publish was requested since the last call. Nothing else may be
    /// waiting on the wake, as `publish_loop` would be.
    #[cfg(test)]
    pub(crate) async fn take_publish_request(&self) -> bool {
        tokio::time::timeout(Duration::ZERO, self.wake.notified())
            .await
            .is_ok()
    }

    pub(super) async fn wait_for_terminal_subscriber(&self) {
        self.terminal_wake.notified().await;
    }

    fn info(
        &self,
        state: &AppState,
        local: Option<&Principal>,
        snapshot: &RuntimeSnapshot,
    ) -> RuntimeInfo {
        let profiles = snapshot
            .contents
            .profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect();
        let local_owner = local.is_some_and(Principal::is_local_peer);
        let owner_detail = authorize(local, Capability::OwnerDiagnostics);
        let mut interaction_capabilities = snapshot.contents.capabilities.clone();
        interaction_capabilities.native_interaction &=
            authorize(local, Capability::NativeInteraction);
        RuntimeInfo {
            protocol_version: RUNTIME_PROTOCOL_VERSION,
            app_version: Some(env!("CARGO_PKG_VERSION").into()),
            cli_creation: true,
            cli_set_base_selection: true,
            cli_set_worktree_name: true,
            cli_no_sandbox: true,
            cli_terminal_stop: true,
            epoch: self.epoch.clone(),
            namespace: self.namespace.clone(),
            tmux_socket: self.tmux_socket.clone(),
            local_owner,
            profiles,
            read_only: state.read_only,
            cityhall_mode: state.cityhall_mode,
            health: snapshot.contents.health.clone(),
            interaction_capabilities,
            owner_diagnostics: if owner_detail && snapshot.contents.health != RuntimeHealth::Healthy
            {
                state
                    .canonical_diagnostics
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            } else {
                Vec::new()
            },
            owner_instance_id: if owner_detail {
                std::env::var("AOE_SERVE_INSTANCE_ID").ok()
            } else {
                None
            },
        }
    }
}

pub(super) async fn mutation_scope(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    match state
        .runtime
        .work
        .run("server.mutation", next.run(request))
        .await
    {
        Ok(response) => response,
        Err(RuntimeWorkError::ShuttingDown) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "runtime_shutting_down",
        )
            .into_response(),
        Err(RuntimeWorkError::Interrupted) => {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A native request cannot cross daemon lifetimes.
pub(super) async fn epoch_gate(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut epochs = request
        .headers()
        .get_all(crate::daemon::RUNTIME_EPOCH_HEADER)
        .iter();
    if let Some(epoch) = epochs.next() {
        if epochs.next().is_some() || epoch.as_bytes() != state.runtime.epoch.as_bytes() {
            let code = crate::daemon::ApiErrorCode::RuntimeEpochMismatch;
            return (
                code.status(),
                code.header(),
                Json(serde_json::json!({
                    "error": code.as_str(),
                    "message": "Reconnect before sending changes to this daemon.",
                })),
            )
                .into_response();
        }
    }
    next.run(request).await
}

/// Flush only after releasing namespace, identity and publication guards.
pub(crate) async fn session_mutation_response<T: serde::Serialize>(
    state: &Arc<AppState>,
    id: &str,
    outcome: Option<T>,
) -> Response {
    #[derive(serde::Serialize)]
    struct Body<'a, T> {
        #[serde(flatten)]
        session: &'a crate::daemon::SessionResponse,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<T>,
    }
    published_session_response(state, id, |session| {
        Json(Body { session, outcome }).into_response()
    })
    .await
}

/// Return `202 Accepted` with the published session row and cursor headers.
/// Flush only after releasing namespace, identity and publication guards.
pub(crate) async fn accepted_session_mutation_response(
    state: &Arc<AppState>,
    id: &str,
) -> Response {
    published_session_response(state, id, |session| {
        (axum::http::StatusCode::ACCEPTED, Json(session)).into_response()
    })
    .await
}

async fn published_session_response(
    state: &Arc<AppState>,
    id: &str,
    respond: impl FnOnce(&crate::daemon::SessionResponse) -> Response,
) -> Response {
    let snapshot = match state.runtime.publish(state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let Some(row) = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
    else {
        return super::api::session_gone_after_persist();
    };
    mutation_response(&snapshot.value.cursor, respond(row))
}

/// Whether `If-None-Match` names `etag`; weak comparison, so an intermediary's `W/` prefix does not matter.
pub(crate) fn if_none_match(headers: &axum::http::HeaderMap, etag: &str) -> bool {
    headers
        .get_all(axum::http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(entity_tags)
        .any(|tag| tag == "*" || tag.trim_start_matches("W/") == etag)
}

/// Splits a header value at the commas outside quoted tags, which may themselves contain commas.
fn entity_tags(value: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    value
        .split(move |c| {
            quoted ^= c == '"';
            c == ',' && !quoted
        })
        .map(str::trim)
}

pub(crate) fn mutation_response(cursor: &RuntimeCursor, body: impl IntoResponse) -> Response {
    let revision = cursor.revision.to_string();
    (
        [
            (crate::daemon::RUNTIME_EPOCH_HEADER, cursor.epoch.as_str()),
            (crate::daemon::RUNTIME_REVISION_HEADER, revision.as_str()),
        ],
        body,
    )
        .into_response()
}

pub(crate) async fn get_runtime_info(
    State(state): State<Arc<AppState>>,
    local: Option<Extension<Principal>>,
) -> Response {
    match state.runtime.publish(&state).await {
        Ok(snapshot) => mutation_response(
            &snapshot.value.cursor,
            Json(
                state
                    .runtime
                    .info(&state, local.as_deref(), &snapshot.value),
            ),
        ),
        Err(_) => axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(crate) async fn get_runtime_snapshot(State(state): State<Arc<AppState>>) -> Response {
    match state.runtime.publish(&state).await {
        Ok(snapshot) => Json(&snapshot.value).into_response(),
        Err(_) => axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(crate) async fn runtime_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    local: Option<Extension<Principal>>,
) -> Response {
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| follow_runtime(socket, state, local.map(|local| local.0)))
}

async fn send_frame(socket: &mut WebSocket, state: &AppState, frame: Message) -> bool {
    tokio::select! {
        _ = state.shutdown.cancelled() => false,
        result = tokio::time::timeout(Duration::from_secs(15), socket.send(frame)) => matches!(result, Ok(Ok(()))),
    }
}

/// Encode and send one creation-progress frame; false when the socket is gone.
async fn send_creation_progress(
    socket: &mut WebSocket,
    state: &AppState,
    progress: &Arc<Vec<CreationProgress>>,
) -> bool {
    // One copy is inherent: the frame owns its payload. The caller's second
    // copy is not, and the watch channel already holds the vector behind an
    // `Arc` precisely so subscribers can share it.
    let frame = RuntimeFrame::<RuntimeSnapshot>::Creation(progress.as_ref().clone());
    let Ok(frame) = serde_json::to_string(&frame) else {
        return false;
    };
    send_frame(socket, state, Message::Text(frame.into())).await
}

/// Creation progress carries hook output, which is the documented secret
/// channel for session environment values, so only a peer the daemon
/// authorized as the local owner may receive it. A loopback TCP bearer client
/// is deliberately excluded: it is the same machine, not the same identity.
fn creation_progress_granted(local: Option<&Principal>) -> bool {
    authorize(local, Capability::CreationProgress)
}

async fn follow_runtime(mut socket: WebSocket, state: Arc<AppState>, local: Option<Principal>) {
    let first_subscriber = !state.runtime.has_subscribers();
    let mut snapshots = state.runtime.snapshots.subscribe();
    let progress_granted = creation_progress_granted(local.as_ref());
    let mut creation_progress = state.runtime.creation_progress.subscribe();
    let mut owner_diagnostics = state.runtime.owner_diagnostics.subscribe();
    let mut sandbox_progress = state.runtime.sandbox_progress.subscribe();
    if first_subscriber {
        state.runtime.terminal_wake.notify_one();
    }
    if let Err(error) = state.runtime.publish(&state).await {
        tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
        return;
    }
    let Some(initial) = snapshots.borrow_and_update().clone() else {
        return;
    };
    let hello = RuntimeFrame::<RuntimeSnapshot>::Hello(state.runtime.info(
        &state,
        local.as_ref(),
        &initial.value,
    ));
    let Ok(hello) = serde_json::to_string(&hello) else {
        return;
    };
    if !send_frame(&mut socket, &state, Message::Text(hello.into())).await
        || !send_frame(&mut socket, &state, initial.frame.clone()).await
    {
        return;
    }
    if progress_granted {
        let current = creation_progress.borrow_and_update().clone();
        if !send_creation_progress(&mut socket, &state, &current).await {
            return;
        }
    }
    if progress_granted {
        let frame = RuntimeFrame::<RuntimeSnapshot>::Sandbox {
            epoch: state.runtime.epoch.clone(),
            progress: sandbox_progress.borrow_and_update().clone(),
        };
        let Ok(frame) = serde_json::to_string(&frame) else {
            return;
        };
        if !send_frame(&mut socket, &state, Message::Text(frame.into())).await {
            return;
        }
    }
    if progress_granted {
        let current = owner_diagnostics.borrow_and_update().clone();
        let frame = RuntimeFrame::<RuntimeSnapshot>::OwnerDiagnostics {
            epoch: state.runtime.epoch.clone(),
            diagnostics: current.as_ref().clone(),
        };
        let Ok(frame) = serde_json::to_string(&frame) else {
            return;
        };
        if !send_frame(&mut socket, &state, Message::Text(frame.into())).await {
            return;
        }
    }
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_pong = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            changed = snapshots.changed() => {
                if changed.is_err() { break; }
                let snapshot = snapshots.borrow_and_update().clone();
                if let Some(snapshot) = snapshot {
                    if !send_frame(&mut socket, &state, snapshot.frame.clone()).await { break; }
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Pong(_))) => last_pong = tokio::time::Instant::now(),
                Some(Ok(Message::Ping(payload))) => {
                    if !send_frame(&mut socket, &state, Message::Pong(payload)).await { break; }
                }
                _ => break,
            },
            changed = creation_progress.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let current = creation_progress.borrow_and_update().clone();
                if !send_creation_progress(&mut socket, &state, &current).await { break; }
            }
            changed = sandbox_progress.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let frame = RuntimeFrame::<RuntimeSnapshot>::Sandbox {
                    epoch: state.runtime.epoch.clone(),
                    progress: sandbox_progress.borrow_and_update().clone(),
                };
                let Ok(frame) = serde_json::to_string(&frame) else { break; };
                if !send_frame(&mut socket, &state, Message::Text(frame.into())).await { break; }
            }
            changed = owner_diagnostics.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let current = owner_diagnostics.borrow_and_update().clone();
                let frame = RuntimeFrame::<RuntimeSnapshot>::OwnerDiagnostics {
                    epoch: state.runtime.epoch.clone(), diagnostics: current.as_ref().clone(),
                };
                let Ok(frame) = serde_json::to_string(&frame) else { break; };
                if !send_frame(&mut socket, &state, Message::Text(frame.into())).await { break; }
            }
            _ = heartbeat.tick() => {
                if last_pong.elapsed() >= Duration::from_secs(90)
                    || !send_frame(&mut socket, &state, Message::Ping(Vec::new().into())).await { break; }
            }
        }
    }
}

pub(crate) async fn publish_loop(state: Arc<AppState>) {
    loop {
        let period = if state.runtime.has_subscribers() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        let woken = tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = tokio::time::sleep(period) => false,
            _ = state.runtime.wake.notified() => true,
        };
        if !woken
            && !state
                .runtime
                .timer_tick_projects(&state, Instant::now())
                .await
        {
            continue;
        }
        if let Err(error) = state.runtime.publish(&state).await {
            tracing::error!(target: "server.runtime", %error, "runtime publication failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn cached_status_poll_publishes_disk_change_on_the_next_tick() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let storage = crate::session::Storage::new_unwatched("test").unwrap();
        let mut row = crate::session::Instance::new("before", "/repo");
        row.source_profile = "test".into();
        row.status = crate::session::Status::Stopped;
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let (_health_tx, health_rx) = tokio::sync::watch::channel(Arc::default());
        let mut snapshots = state.runtime.snapshots.subscribe();
        let (completed_tx, mut completed_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut polling = Box::pin(super::super::status_poll::status_poll_loop_observed(
            state.clone(),
            health_rx,
            Some(completed_tx),
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut polling => panic!("poll loop stopped"),
                result = completed_rx.recv() => result.unwrap(),
            }
        })
        .await
        .unwrap();
        // The tick only requests a publish; publish_loop performs it.
        tokio::time::timeout(Duration::ZERO, state.runtime.wake.notified())
            .await
            .expect("tick left a publish request");
        let publisher = tokio::spawn(publish_loop(state.clone()));
        let title = published_title(&mut snapshots, "before").await;
        assert_eq!(title, "before");
        storage
            .update(|rows, _| {
                rows[0].title = "after".into();
                rows[0].status = crate::session::Status::Creating;
                Ok(())
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut polling => panic!("poll loop stopped"),
                result = completed_rx.recv() => result.unwrap(),
            }
        })
        .await
        .unwrap();
        assert!(
            completed_rx.try_recv().is_err(),
            "exactly one tick ran after the write"
        );
        published_title(&mut snapshots, "after").await;
        let snapshot = snapshots.borrow().clone().unwrap();
        assert_eq!(snapshot.value.contents.sessions[0].status, "Creating");
        state.shutdown.cancel();
        polling.await;
        publisher.await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn status_changing_ticks_each_publish_behind_a_held_lane() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let storage = crate::session::Storage::new_unwatched("test").unwrap();
        let mut row = crate::session::Instance::new("moves", "/repo");
        row.source_profile = "test".into();
        row.status = crate::session::Status::Stopped;
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let set_status = |status| {
            storage
                .update(|rows, _| {
                    rows[0].status = status;
                    Ok(())
                })
                .unwrap()
        };
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let (_health_tx, health_rx) = tokio::sync::watch::channel(Arc::default());
        let (completed_tx, mut completed_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut polling = Box::pin(super::super::status_poll::status_poll_loop_observed(
            state.clone(),
            health_rx,
            Some(completed_tx),
        ));
        let deadline = Duration::from_secs(10);
        let mut next_tick = async |polling: &mut std::pin::Pin<Box<_>>| {
            tokio::time::timeout(deadline, async {
                tokio::select! {
                    _ = polling => panic!("poll loop stopped"),
                    result = completed_rx.recv() => result.unwrap(),
                }
            })
            .await
            .unwrap()
        };
        next_tick(&mut polling).await;
        let base = state
            .runtime
            .publish(&state)
            .await
            .unwrap()
            .value
            .cursor
            .revision;

        // Two status-changing ticks while a publication is in flight must not collapse.
        let lane = state.runtime.publish_lane.lock().await;
        set_status(crate::session::Status::Creating);
        state.runtime.terminal_wake.notify_one();
        tokio::time::timeout(deadline, async {
            tokio::select! {
                _ = &mut polling => panic!("poll loop stopped"),
                _ = async {
                    while state.instances.read().await[0].status
                        != crate::session::Status::Creating
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        set_status(crate::session::Status::Stopped);
        state.runtime.terminal_wake.notify_one();
        drop(lane);
        next_tick(&mut polling).await;
        next_tick(&mut polling).await;
        let revision = state
            .runtime
            .snapshots
            .borrow()
            .clone()
            .unwrap()
            .value
            .cursor
            .revision;
        assert_eq!(
            revision,
            base + 2,
            "each status move needs its own publication"
        );
        state.shutdown.cancel();
        polling.await;
    }

    async fn published_title(
        snapshots: &mut tokio::sync::watch::Receiver<Option<Arc<PublishedSnapshot>>>,
        want: &str,
    ) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(snapshot) = snapshots.borrow_and_update().as_ref() {
                    let title = &snapshot.value.contents.sessions[0].title;
                    if title == want {
                        return title.clone();
                    }
                }
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap()
    }

    #[test]
    fn sandbox_progress_poison_keeps_last_activity_without_publishing() {
        use crate::migrations::progress::{ConsoleProgress, Event};

        let initial = crate::daemon::SandboxProgress {
            operation_id: "copy".into(),
            session_id: "session".into(),
            profile: "test".into(),
            activity: "starting".into(),
        };
        let (progress, mut receiver) = watch::channel(vec![initial]);
        let console = std::sync::Mutex::new(ConsoleProgress::default());
        update_sandbox_progress(
            &progress,
            "copy",
            &console,
            Event::Started {
                version: 27,
                name: "isolate_sandbox_stores",
                position: 1,
                total: 1,
            },
        );
        update_sandbox_progress(
            &progress,
            "copy",
            &console,
            Event::Step("copying store".into()),
        );
        let previous = receiver.borrow_and_update().clone();
        assert!(previous[0].activity.starts_with("copying store ("));
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = console.lock().unwrap();
            panic!("poison progress renderer");
        });
        assert!(poisoned.is_err());
        assert!(console.is_poisoned());

        for event in [
            Event::Progress("discarded update".into()),
            Event::Finished {
                version: 27,
                elapsed: Duration::from_secs(1),
            },
        ] {
            update_sandbox_progress(&progress, "copy", &console, event);
            assert_eq!(*receiver.borrow(), previous);
            assert!(!receiver.has_changed().unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_drains_an_abandoned_routed_native_commit() -> anyhow::Result<()> {
        use crate::session::{Instance, Storage};
        use anyhow::Context;
        use fs2::FileExt;
        use tower::ServiceExt;

        let _guard = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("retained-commit", "/repo");
        row.source_profile = "test".into();
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        let storage = Storage::new("test", state.file_watch.clone())?;
        let (_, committed, _) = storage.update_with_snapshot(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.instances.write().await = committed;
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let router = crate::server::test_support::build_router_for_test(state.clone());
        let work = &state.runtime.work;
        assert!(
            work.tasks.lock().unwrap().is_empty(),
            "the isolated fixture must not register background producers"
        );
        let transition_probe = std::fs::OpenOptions::new().read(true).write(true).open(
            crate::session::get_app_dir()?
                .join(crate::migrations::v027_isolate_sandbox_stores::LOCK),
        )?;
        transition_probe.try_lock_exclusive()?;
        fs2::FileExt::unlock(&transition_probe)?;
        let request = |pinned: bool| {
            axum::http::Request::builder()
                .method(axum::http::Method::PATCH)
                .uri(format!("/api/sessions/{id}/pin"))
                .header(axum::http::header::HOST, "localhost")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .extension(axum::extract::ConnectInfo(
                    crate::server::peer::ConnectionPeer::UnixOwner {
                        uid: nix::unistd::geteuid().as_raw(),
                    },
                ))
                .body(axum::body::Body::from(
                    serde_json::json!({ "pinned": pinned }).to_string(),
                ))
                .unwrap()
        };
        let publication = state.publication.write().await;
        let mut requester = tokio::spawn(router.clone().oneshot(request(true)));
        // The native writer takes the shared migration transition before
        // publication, but the profile flock only afterwards. Observe that
        // physical transition rather than inferring admission from a read.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if requester.is_finished() {
                    let response = (&mut requester)
                        .await
                        .context("pin PATCH requester failed before native admission")??;
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                    anyhow::bail!(
                        "pin PATCH completed before native transition admission: status {status}, body {}",
                        String::from_utf8_lossy(&body)
                    );
                }
                match transition_probe.try_lock_exclusive() {
                    Ok(()) => fs2::FileExt::unlock(&transition_probe)?,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert_eq!(
                            work.tasks.lock().unwrap().len(),
                            1,
                            "the real mutation middleware must own the sole producer"
                        );
                        return Ok::<_, anyhow::Error>(());
                    }
                    Err(error) => return Err(error.into()),
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .context("native pin writer did not acquire its shared storage transition")??;
        requester.abort();
        let cancelled = tokio::time::timeout(Duration::from_secs(3), requester)
            .await
            .context("aborted HTTP requester did not finish cancellation")?;
        assert!(matches!(cancelled, Err(error) if error.is_cancelled()));
        work.shutdown.cancel();
        let mut drain = Box::pin(work.drain());
        assert!(
            futures_util::poll!(&mut drain).is_pending(),
            "shutdown must retain the admitted writer while publication is held"
        );
        let refused = tokio::time::timeout(Duration::from_secs(3), router.oneshot(request(false)))
            .await
            .context("shutdown admission fence did not answer the second pin PATCH")??;
        assert_eq!(
            refused.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "shutdown must close the actual mutation admission path"
        );
        drop(publication);
        tokio::time::timeout(Duration::from_secs(3), drain)
            .await
            .context("admitted native pin writer did not drain after publication was released")?;
        assert!(storage
            .load()?
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .is_pinned());
        assert!(state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .is_pinned());
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn net_zero_commits_do_not_acknowledge_an_older_snapshot() -> anyhow::Result<()> {
        use crate::session::{Instance, Storage};
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("receipt", "/repo");
        row.source_profile = "test".into();
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let storage = Storage::new("test", state.file_watch.clone())?;
        let (_, committed, _) = storage.update_with_snapshot(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.instances.write().await = committed;
        *state.canonical_metadata.write().await =
            super::super::reload::load_all_profiles(&state.file_watch)?.metadata;
        let before = state.runtime.publish(&state).await?;
        let delayed = state.runtime.publish_lane.lock().await;
        let send_pin = |pinned| {
            let state = state.clone();
            let id = id.clone();
            tokio::spawn(async move {
                crate::server::api::update_session_pin(
                    State(state),
                    axum::extract::Path(id),
                    axum::http::HeaderMap::new(),
                    Ok(Json(crate::daemon::UpdatePinBody::Unscoped { pinned })),
                )
                .await
                .into_response()
            })
        };
        async fn wait_for_pin(storage: &Storage, id: &str, pinned: bool) -> anyhow::Result<()> {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if storage
                        .load()?
                        .iter()
                        .any(|row| row.id == id && row.pinned_at.is_some() == pinned)
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            Ok(())
        }
        let pin = send_pin(true);
        wait_for_pin(&storage, &id, true).await?;
        let unpin = send_pin(false);
        wait_for_pin(&storage, &id, false).await?;
        drop(delayed);
        for response in [pin.await?, unpin.await?] {
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let revision = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
                .to_str()?
                .parse::<u64>()?;
            assert!(
                revision > before.value.cursor.revision,
                "a completed mutation acknowledged a snapshot predating both commits"
            );
        }
        assert_eq!(
            state.runtime.snapshot(&state).await?.value.contents,
            before.value.contents
        );
        Ok(())
    }

    /// Only kernel-authenticated Unix owners receive hook output.
    #[test]
    fn if_none_match_compares_weakly_across_a_list() {
        let etag = "\"e.1.None\"";
        for (header, expected) in [
            ("\"e.1.None\"", true),
            ("W/\"e.1.None\"", true),
            ("\"x\", W/\"e.1.None\"", true),
            ("*", true),
            ("\"a,*,b\"", false),
            ("\"a,e.1.None\"", false),
            ("\"e.2.None\"", false),
            ("", false),
        ] {
            let mut headers = axum::http::HeaderMap::new();
            headers.append(
                axum::http::header::IF_NONE_MATCH,
                axum::http::HeaderValue::from_str(header).unwrap(),
            );
            assert_eq!(if_none_match(&headers, etag), expected, "{header:?}");
        }
        assert!(!if_none_match(&axum::http::HeaderMap::new(), etag));
    }

    #[test]
    fn creation_progress_is_granted_only_to_the_local_owner() {
        assert!(creation_progress_granted(Some(&Principal::LocalPeer {
            uid: 501
        })));
        assert!(!creation_progress_granted(None));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn owner_diagnostics_name_actual_source_without_parser_contents() {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir().unwrap();
        crate::session::get_profile_dir("test").unwrap();
        crate::session::config::update_config(|config| config.default_profile = "test".into())
            .unwrap();
        let storage = crate::session::Storage::new_unwatched("test").unwrap();
        storage.update(|_, _| Ok(())).unwrap();
        let state = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        for relative in [
            "config.toml",
            "projects.json",
            "profiles/test/config.toml",
            "profiles/test/projects.json",
            "profiles/test/groups.json",
            "profiles/test/sessions.json",
        ] {
            let path = app.join(relative);
            let previous = std::fs::read(&path).ok();
            std::fs::write(&path, b"{{SECRET_DIAGNOSTIC_PAYLOAD_DO_NOT_RENDER\n").unwrap();
            let failure = crate::server::reload::load_all_profiles(&state.file_watch)
                .err()
                .expect("actual source must fail");
            let diagnostics = failure.owner_diagnostics();
            assert_eq!(diagnostics.len(), 1, "{relative}");
            assert_eq!(diagnostics[0].path, path.to_string_lossy(), "{relative}");
            *state.canonical_health.write().await = failure.health;
            *state.canonical_diagnostics.write().unwrap() = diagnostics;
            let snapshot = state.runtime.publish(&state).await.unwrap();
            for owner in [false, true] {
                let authorization = owner.then(|| Principal::LocalPeer {
                    uid: nix::unistd::geteuid().as_raw(),
                });
                let info = state
                    .runtime
                    .info(&state, authorization.as_ref(), &snapshot.value);
                let encoded = serde_json::to_string(&info).unwrap();
                assert_eq!(info.app_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
                assert!(!encoded.contains("SECRET_DIAGNOSTIC_PAYLOAD_DO_NOT_RENDER"));
                assert_eq!(!info.owner_diagnostics.is_empty(), owner);
                if !owner {
                    assert!(!encoded.contains(path.to_str().unwrap()));
                }
            }
            match previous {
                Some(bytes) => std::fs::write(&path, bytes).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_copy_stream_preserves_owner_privacy_and_long_launch_ownership(
    ) -> anyhow::Result<()> {
        use crate::daemon::{RuntimeConnection, RuntimeEvent};
        use crate::session::{Instance, Storage};
        use anyhow::Context;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WireMessage};

        async fn read_progress(
            connection: &mut RuntimeConnection,
            ready: impl Fn(&[crate::daemon::SandboxProgress]) -> bool,
        ) -> anyhow::Result<Vec<crate::daemon::SandboxProgress>> {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let RuntimeEvent::Sandbox(progress) = connection.next_event().await? {
                        if ready(&progress) {
                            return Ok(progress);
                        }
                    }
                }
            })
            .await
            .context("sandbox progress did not reach the owner stream")?
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let home = dirs::home_dir().unwrap();
        let tmux_socket = home.join("private-tmux.sock");
        let _env = crate::session::test_support::EnvGuard::unset(&["TMUX", "TMUX_PANE"])
            .and_set("AOE_TMUX_SOCKET", &tmux_socket);
        let project = home.join("project");
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(home.join(".gemini/sandbox/history"))?;
        std::fs::write(home.join(".gemini/sandbox/history/owned.json"), b"legacy")?;
        let storage = Storage::new_unwatched("test")?;
        let mut raw = serde_json::to_value(Instance::new("legacy", project.to_str().unwrap()))?;
        raw["source_profile"] = "test".into();
        raw["tool"] = "gemini".into();
        raw["sandbox_store_generation"] = 0.into();
        raw["sandbox_info"] = serde_json::json!({
            "enabled": true, "image": "test-image", "container_name": "legacy"
        });
        let mut row: Instance = serde_json::from_value(raw)?;
        row.status = crate::session::Status::Starting;
        let generation = row.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now() - crate::time::Duration::minutes(11),
        )?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let original = crate::server::test_support::build_test_app_state_with_policy(
            vec![row.clone()],
            vec!["localhost".into(), "127.0.0.1".into()],
            Vec::new(),
            Some("sandbox-progress-token".into()),
        );
        let app = crate::session::get_app_dir()?.canonicalize()?;
        let mut owned = Arc::try_unwrap(original)
            .ok()
            .expect("fixture has one strong state owner");
        let work = owned.runtime.work.clone();
        owned.runtime = NativeRuntime::new(
            app.to_string_lossy().into_owned(),
            Some(tmux_socket.to_string_lossy().into_owned()),
            work,
        );
        let state = Arc::new(owned);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (_other_reporter, other_guard) = sandbox_reporter(state.clone(), "other", "test");
        let socket = app.join("daemon/api.sock");
        let router = crate::server::test_support::build_router_for_test(state.clone());
        let server =
            crate::server::test_support::serve_owner_router_for_test(&socket, router.clone()).await;
        let endpoint = crate::daemon::local_unix_endpoint(socket.clone(), None);
        let mut connection = RuntimeConnection::connect(&endpoint, Some("test")).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let tcp_server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = reqwest::Client::builder()
            .unix_socket(socket)
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?;
        let (entered, copying) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let id = row.id.clone();
        let task = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let store = crate::server::session_store::NativeSessionStore::open(
                worker_state.clone(),
                "test",
                None,
            )?;
            let (reporter, _guard) = sandbox_reporter(worker_state, &id, "test");
            let entered = std::cell::RefCell::new(Some(entered));
            crate::migrations::v027_isolate_sandbox_stores::COPY_GATE.set(Some(Box::new(
                move |_| {
                    if let Some(entered) = entered.borrow_mut().take() {
                        entered.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(10)).unwrap();
                    }
                },
            )));
            let _installed = crate::migrations::progress::install(Some(reporter));
            let result = crate::migrations::v027_isolate_sandbox_stores::migrate_instance_with(
                &id,
                &|_| Ok(false),
                &|_| Ok(true),
                Some(&store),
            );
            crate::migrations::v027_isolate_sandbox_stores::COPY_GATE.set(None);
            result
        });
        tokio::time::timeout(Duration::from_secs(10), copying).await??;
        let source = home.join(".gemini/sandbox").to_string_lossy().into_owned();
        let progress = read_progress(&mut connection, |progress| {
            progress
                .iter()
                .any(|item| item.session_id == row.id && item.activity.contains(&source))
        })
        .await?;
        let current = progress
            .iter()
            .find(|item| item.session_id == row.id)
            .unwrap();
        let operation = current.operation_id.clone();
        let activity = current.activity.clone();
        assert!(!task.is_finished(), "progress must precede copy completion");
        let response = http
            .post(format!("http://localhost/api/sessions/{}/stop", row.id))
            .header(crate::daemon::RUNTIME_EPOCH_HEADER, &state.runtime.epoch)
            .send()
            .await?;
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(
            response.json::<serde_json::Value>().await?["error"],
            "lifecycle_busy"
        );
        assert!(storage.load()?[0].lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Launch,
            generation
        ));

        let mut request = format!("ws://{address}/api/runtime/ws").into_client_request()?;
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            "Bearer sandbox-progress-token".parse()?,
        );
        let (mut remote, _) = tokio_tungstenite::connect_async(request).await?;
        let nonce = b"sandbox-owner-only".to_vec();
        remote.send(WireMessage::Ping(nonce.clone().into())).await?;
        let mut hello_seen = false;
        let mut snapshot_seen = false;
        // Initial advisory sends precede the receive loop, so Pong fences their absence.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match remote.next().await.context("non-owner stream closed")?? {
                    WireMessage::Text(text) => {
                        assert!(
                            !text.contains(&activity),
                            "non-owner received private copy activity"
                        );
                        let frame: RuntimeFrame = serde_json::from_str(&text)?;
                        match frame {
                            RuntimeFrame::Hello(info) => {
                                assert!(!info.local_owner);
                                hello_seen = true;
                            }
                            RuntimeFrame::Snapshot(_) => snapshot_seen = true,
                            RuntimeFrame::Sandbox { .. } => {
                                anyhow::bail!("non-owner received a sandbox progress frame");
                            }
                            _ => {}
                        }
                    }
                    WireMessage::Pong(payload) if payload.as_ref() == nonce.as_slice() => break,
                    WireMessage::Ping(payload) => remote.send(WireMessage::Pong(payload)).await?,
                    other => anyhow::bail!("unexpected non-owner frame: {other:?}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("non-owner never passed the initial advisory-send boundary")??;
        assert!(hello_seen && snapshot_seen);
        remote.close(None).await?;
        release.send(())?;
        task.await??;
        let progress = read_progress(&mut connection, |progress| {
            progress.iter().all(|item| item.operation_id != operation)
        })
        .await?;
        assert_eq!(
            progress
                .iter()
                .map(|item| item.session_id.as_str())
                .collect::<Vec<_>>(),
            ["other"]
        );
        assert_eq!(storage.load()?[0].sandbox_store_generation, 2);
        assert_eq!(state.instances.read().await[0].sandbox_store_generation, 2);
        assert_eq!(
            std::fs::read(
                home.join(".gemini/sandbox-v2")
                    .join(&row.id)
                    .join("history/owned.json")
            )?,
            b"legacy"
        );
        drop(other_guard);
        assert!(state.runtime.sandbox_progress.borrow().is_empty());
        connection.close().await;
        state.shutdown.cancel();
        server.abort();
        let _ = server.await;
        tcp_server.abort();
        let _ = tcp_server.await;
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn diagnostic_only_source_change_reaches_existing_owner_stream_without_new_cursor() {
        use crate::daemon::{RuntimeConnection, RuntimeEvent};
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()
            .unwrap()
            .canonicalize()
            .unwrap();
        crate::session::get_profile_dir("test").unwrap();
        crate::session::config::update_config(|config| config.default_profile = "test".into())
            .unwrap();
        let storage = crate::session::Storage::new_unwatched("test").unwrap();
        storage.update(|_, _| Ok(())).unwrap();
        let original = crate::server::test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&original).await;
        let mut owned = Arc::try_unwrap(original)
            .ok()
            .expect("fixture has one strong state owner");
        let work = owned.runtime.work.clone();
        owned.runtime = NativeRuntime::new(app.to_string_lossy().into_owned(), None, work);
        let state = Arc::new(owned);
        let socket = app.join("daemon/api.sock");
        let router = crate::server::test_support::build_router_for_test(state.clone());
        let server =
            crate::server::test_support::serve_owner_router_for_test(&socket, router).await;
        let endpoint = crate::daemon::local_unix_endpoint(socket, None);
        let mut connection = RuntimeConnection::connect(&endpoint, Some("test"))
            .await
            .unwrap();
        let profile = crate::session::get_profile_dir("test").unwrap();
        let groups = profile.join("groups.json");
        let projects = profile.join("projects.json");
        std::fs::write(&groups, "[]").unwrap();
        let valid_groups = std::fs::read(&groups).unwrap();
        std::fs::write(&groups, "{ SECRET_GROUP_CONTENT").unwrap();
        let first = crate::server::reload::load_all_profiles(&state.file_watch)
            .err()
            .unwrap();
        *state.canonical_diagnostics.write().unwrap() = first.owner_diagnostics();
        *state.canonical_health.write().await = first.health;
        let degraded = state.runtime.publish(&state).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut source_seen = false;
            loop {
                if let RuntimeEvent::OwnerDiagnostics(diagnostics) =
                    connection.next_event().await.unwrap()
                {
                    source_seen = diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.path == groups.to_string_lossy());
                }
                if source_seen && connection.snapshot().cursor == degraded.value.cursor {
                    break;
                }
            }
        })
        .await
        .expect("first degraded source and canonical frame arrive on existing stream");
        std::fs::write(&projects, "{ SECRET_PROJECT_CONTENT").unwrap();
        std::fs::write(&groups, valid_groups).unwrap();
        let second = crate::server::reload::load_all_profiles(&state.file_watch)
            .err()
            .unwrap();
        *state.canonical_diagnostics.write().unwrap() = second.owner_diagnostics();
        *state.canonical_health.write().await = second.health;
        let same = state.runtime.publish(&state).await.unwrap();
        assert_eq!(same.value.cursor, degraded.value.cursor);
        assert_eq!(same.value.contents, degraded.value.contents);
        let diagnostics = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match connection.next_event().await.unwrap() {
                    RuntimeEvent::OwnerDiagnostics(diagnostics)
                        if diagnostics
                            .iter()
                            .any(|diagnostic| diagnostic.path == projects.to_string_lossy()) =>
                    {
                        break diagnostics
                    }
                    RuntimeEvent::Snapshot(_) => panic!(
                        "diagnostic-only source switch must not manufacture a canonical revision"
                    ),
                    _ => {}
                }
            }
        })
        .await
        .expect("diagnostic source switch cannot wait for another row mutation or reconnect");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].path, projects.to_string_lossy());
        let serialized = serde_json::to_string(&diagnostics).unwrap();
        assert!(
            !serialized.contains("SECRET_GROUP_CONTENT")
                && !serialized.contains("SECRET_PROJECT_CONTENT")
        );
        connection.close().await;
        state.shutdown.cancel();
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn timer_ticks_project_only_on_changed_inputs_or_after_the_safety_net() {
        let base = Instant::now();
        let inputs = ProjectionInputs {
            generation: 1,
            mutation_epoch: 1,
            events: 1,
            workers: HashMap::new(),
            pane_prompts: HashMap::new(),
        };
        let last = Some((inputs.clone(), base));
        let at = |secs| base + Duration::from_secs(secs);
        let changed = |change: fn(&mut ProjectionInputs)| {
            let mut changed = inputs.clone();
            change(&mut changed);
            changed
        };
        let cases = [
            ("never projected", None, &inputs, at(0), true),
            ("nothing changed", last.as_ref(), &inputs, at(29), false),
            ("safety net", last.as_ref(), &inputs, at(30), true),
            (
                "generation bumped",
                last.as_ref(),
                &changed(|i| i.generation += 1),
                at(1),
                true,
            ),
            (
                "mutation epoch moved",
                last.as_ref(),
                &changed(|i| i.mutation_epoch += 1),
                at(1),
                true,
            ),
            (
                "event appended",
                last.as_ref(),
                &changed(|i| i.events += 1),
                at(1),
                true,
            ),
            (
                "worker state changed",
                last.as_ref(),
                &changed(|i| {
                    i.workers
                        .insert("s".into(), (crate::daemon::AcpWorkerState::Running, None));
                }),
                at(1),
                true,
            ),
        ];
        for (name, last, current, now, want) in cases {
            assert_eq!(should_project_on_tick(last, current, now), want, "{name}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn event_log_and_bump_changes_make_the_next_timer_tick_project() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut row = crate::session::Instance::new("planned", "/repo");
        row.source_profile = "test".into();
        row.view = crate::session::View::Structured;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        let runtime = &state.runtime;
        let runs = || runtime.projection_runs.load(Ordering::Relaxed);
        let first = runtime.publish(&state).await.unwrap();
        assert!(first.value.contents.sessions[0].plan_summary.is_none());
        assert!(!runtime.timer_tick_projects(&state, Instant::now()).await);

        let plan = crate::acp::state::Plan {
            plan_id: "p".into(),
            version: 1,
            steps: Vec::new(),
        };
        state
            .acp_event_store
            .record(&id, 1, &crate::acp::state::Event::PlanUpdated { plan })
            .unwrap();
        assert!(runtime.timer_tick_projects(&state, Instant::now()).await);
        let before = runs();
        let second = runtime.publish(&state).await.unwrap();
        assert_eq!(runs(), before + 1);
        assert!(second.value.contents.sessions[0].plan_summary.is_some());
        assert!(!runtime.timer_tick_projects(&state, Instant::now()).await);

        runtime.bump_projection();
        assert!(runtime.timer_tick_projects(&state, Instant::now()).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_reload_requests_a_publish_only_when_it_changed_something() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("before", "/repo");
        row.source_profile = "test".into();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let wake_pending = || async {
            tokio::time::timeout(Duration::ZERO, state.runtime.wake.notified())
                .await
                .is_ok()
        };
        let reload = |rows: Vec<crate::session::Instance>| {
            let state = state.clone();
            async move {
                let read_epoch = state.mutation_epoch.load(Ordering::SeqCst);
                let metadata = state.canonical_metadata.read().await.clone();
                crate::server::reload::reload_state_instances_from_disk(
                    &state,
                    rows.into(),
                    Vec::new(),
                    crate::server::state::StatusSource::DiskOnly,
                    read_epoch,
                    Ok(metadata),
                    Default::default(),
                )
                .await;
            }
        };
        reload(vec![row.clone()]).await;
        wake_pending().await;
        reload(vec![row.clone()]).await;
        assert!(
            !wake_pending().await,
            "an unchanged reload requested a publish"
        );

        let mut renamed = row;
        renamed.title = "after".into();
        reload(vec![renamed]).await;
        assert!(wake_pending().await, "a changed row requested no publish");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_poll_that_only_restamps_detection_requests_no_publish() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("hooked", "/repo");
        row.source_profile = "test".into();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let wake_pending = || async {
            tokio::time::timeout(Duration::ZERO, state.runtime.wake.notified())
                .await
                .is_ok()
        };
        // A poll of an idle terminal restamps the capture time and nothing else.
        let poll = |row: crate::session::Instance, captured_at: i64| {
            let state = state.clone();
            async move {
                let mut polled = row;
                polled.detection.captured_at = Some(captured_at);
                polled.detection.activity = Some(captured_at);
                let read_epoch = state.mutation_epoch.load(Ordering::SeqCst);
                let metadata = state.canonical_metadata.read().await.clone();
                crate::server::reload::reload_state_instances_from_disk(
                    &state,
                    vec![polled].into(),
                    Vec::new(),
                    crate::server::state::StatusSource::TmuxApplied,
                    read_epoch,
                    Ok(metadata),
                    Default::default(),
                )
                .await;
            }
        };
        poll(row.clone(), 100).await;
        wake_pending().await;
        poll(row.clone(), 101).await;
        poll(row.clone(), 102).await;
        assert!(
            !wake_pending().await,
            "a poll that only restamped detection requested a publish"
        );

        let mut renamed = row;
        renamed.title = "after".into();
        poll(renamed, 103).await;
        assert!(wake_pending().await, "a changed row requested no publish");
    }

    /// Idle-daemon cost of the publish loop with a subscriber: 3 simulated minutes of 500ms ticks over 300
    /// sessions (200 terminal, 100 of them archived, and 100 structured). The status poll restamps
    /// `detection.captured_at` on every live terminal each tick, as a hooked idle terminal does.
    /// `cargo test --profile dev-release --lib bench_runtime_idle_publish -- --ignored --nocapture`
    #[tokio::test]
    #[serial_test::serial]
    #[ignore = "bench"]
    async fn bench_runtime_idle_publish() {
        const TICKS: u32 = 360;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let rows: Vec<_> = (0..300)
            .map(|i| {
                let mut row = crate::session::Instance::new(&format!("s{i}"), "/repo");
                row.source_profile = "test".into();
                match i {
                    0..100 => row.archive(),
                    100..200 => {}
                    _ => row.view = crate::session::View::Structured,
                }
                row
            })
            .collect();
        let state = crate::server::test_support::build_test_app_state(rows.clone());
        for row in rows.iter().filter(|row| row.is_structured()) {
            let plan = crate::acp::state::Plan {
                plan_id: "p".into(),
                version: 1,
                steps: Vec::new(),
            };
            state
                .acp_event_store
                .record(&row.id, 1, &crate::acp::state::Event::PlanUpdated { plan })
                .unwrap();
        }
        state.runtime.publish(&state).await.unwrap();
        // The status poll reloads every tick. Before the gate each reload woke the publisher;
        // gated, an unchanged reload leaves the timer gate to decide.
        for (name, gated) in [("reload wakes every tick", false), ("gated reload", true)] {
            let runs_before = state.runtime.projection_runs.load(Ordering::Relaxed);
            let started = std::time::Instant::now();
            let mut now = started;
            let mut reload_time = Duration::ZERO;
            state.runtime.projected.lock().unwrap().as_mut().unwrap().1 = now;
            for tick in 1..=TICKS {
                now += Duration::from_millis(500);
                {
                    let reload_started = std::time::Instant::now();
                    let mut fresh = state.instances.read().await.clone();
                    for row in fresh.iter_mut().filter(|row| !row.is_structured()) {
                        row.detection.captured_at = Some(i64::from(tick));
                    }
                    let metadata = state.canonical_metadata.read().await.clone();
                    let read_epoch = state.mutation_epoch.load(Ordering::SeqCst);
                    crate::server::reload::reload_state_instances_from_disk(
                        &state,
                        fresh.into(),
                        Vec::new(),
                        crate::server::state::StatusSource::TmuxApplied,
                        read_epoch,
                        Ok(metadata),
                        Default::default(),
                    )
                    .await;
                    reload_time += reload_started.elapsed();
                }
                let pending = tokio::time::timeout(Duration::ZERO, state.runtime.wake.notified())
                    .await
                    .is_ok();
                if !gated || pending || state.runtime.timer_tick_projects(&state, now).await {
                    state.runtime.publish(&state).await.unwrap();
                    // Simulated time: the projection happened at `now`, not at wall time.
                    state.runtime.projected.lock().unwrap().as_mut().unwrap().1 = now;
                }
            }
            let total_ms = started.elapsed().as_secs_f64() * 1000.0;
            let runs = state.runtime.projection_runs.load(Ordering::Relaxed) - runs_before;
            println!(
                "BENCH {name}: ticks={TICKS} projections={runs} mean_ms={:.3} total_ms={total_ms:.1} reload_ms={:.1}",
                total_ms / f64::from(runs.max(1) as u32),
                reload_time.as_secs_f64() * 1000.0
            );
        }
    }
}
