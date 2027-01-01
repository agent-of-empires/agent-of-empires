//! Native runtime identity, immutable snapshots, and stream delivery.

use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use crate::session::status_change::PublicationFence;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::{IntoResponse, Response},
    Extension, Json,
};
use tokio::sync::{watch, Mutex, Notify};

use super::{
    login::SocketStop,
    principal::{authorize, Capability, Principal},
    AppState,
};
use crate::daemon::{
    CreationProgress, RuntimeCapabilities, RuntimeContents, RuntimeCursor, RuntimeFrame,
    RuntimeHealth, RuntimeInfo, RuntimeSnapshot, RUNTIME_PROTOCOL_VERSION,
};
pub(crate) use crate::runtime_work::{RuntimeWork, RuntimeWorkError};

pub(crate) struct NativeRuntime {
    epoch: String,
    namespace: String,
    tmux_socket: Option<String>,
    pub(crate) restart_batch: Mutex<()>,
    pub(super) orphan_session_plans:
        super::orphan_session_cleanup::Plans<super::orphan_session_cleanup::Plan>,
    pub(super) session_import_plans: super::orphan_session_cleanup::Plans<super::api::ImportPlan>,
    pub(super) worktree_cleanup_plans:
        super::orphan_session_cleanup::Plans<super::api::CleanupPlan>,
    snapshots: watch::Sender<Option<Arc<PublishedSnapshot>>>,
    /// Latest advisory creation progress. Only local-owner streams are sent
    /// it, so it stays a `watch` full-state value rather than a log.
    creation_progress: watch::Sender<Arc<Vec<CreationProgress>>>,
    sandbox_progress: watch::Sender<Vec<crate::daemon::SandboxProgress>>,
    owner_diagnostics: watch::Sender<Arc<Vec<crate::daemon::OwnerLoadDiagnostic>>>,
    purge_namespace: watch::Sender<std::sync::Weak<tokio::sync::OwnedRwLockReadGuard<()>>>,
    /// Most recent successful projection, including unchanged snapshots, and its start fence.
    publish_lane: Mutex<Option<(PublicationFence, Arc<PublishedSnapshot>)>>,
    publish_requested: std::sync::Mutex<Option<PublicationFence>>,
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
/// Watcher failures and wall-clock expiry are covered by [`PROJECTION_SAFETY_NET`].
#[derive(Clone, PartialEq)]
struct ProjectionInputs {
    generation: u64,
    mutation_epoch: u64,
    events: u64,
    workers: HashMap<String, crate::acp::supervisor::WorkerSnapshot>,
    /// Plugin report prompt identity for pane sessions, so a new approval
    /// republishes without waiting for the safety net.
    pane_prompts: HashMap<String, Option<String>>,
}

/// Whether a timer tick must project. Wake-driven ticks use their requested fence instead.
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
            restart_batch: Mutex::new(()),
            orphan_session_plans: Default::default(),
            session_import_plans: Default::default(),
            worktree_cleanup_plans: Default::default(),
            snapshots: watch::channel(None).0,
            creation_progress: watch::channel(Arc::new(Vec::new())).0,
            sandbox_progress: watch::channel(Vec::new()).0,
            owner_diagnostics: watch::channel(Arc::new(Vec::new())).0,
            purge_namespace: watch::channel(std::sync::Weak::new()).0,
            publish_lane: Mutex::new(None),
            publish_requested: std::sync::Mutex::new(None),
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

    pub(crate) fn tmux_socket(&self) -> Option<&str> {
        self.tmux_socket.as_deref()
    }

    pub(in crate::server) fn epoch(&self) -> &str {
        &self.epoch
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
        self.publish_after(state, PublicationFence::capture()).await
    }

    /// Reuse only a completed projection that began after the caller's committed change.
    /// Call after releasing commit guards.
    pub(crate) async fn publish_after(
        &self,
        state: &Arc<AppState>,
        since: PublicationFence,
    ) -> anyhow::Result<Arc<PublishedSnapshot>> {
        let mut lane = self.publish_lane.lock().await;
        if let Some((started, published)) = &*lane {
            if *started > since {
                return Ok(published.clone());
            }
        }
        // Queue controls are part of the projection but must be read outside the publication guard.
        let started = PublicationFence::capture();
        let queue_controls = super::api::sessions::queue_control_states(state).await;
        let publication = state.publication.read().await;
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
        let mut sessions =
            super::api::sessions::project_sessions(state, &inputs.workers, &queue_controls).await?;
        let project_ms = project_started.elapsed().as_secs_f64() * 1000.0;
        self.projection_runs.fetch_add(1, Ordering::Relaxed);
        let metadata = state.canonical_metadata.read().await;
        for session in &mut sessions {
            super::api::sessions::overlay_hidden(session, &metadata.profiles);
        }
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
                *lane = Some((started, previous.clone()));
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
        *lane = Some((started, published.clone()));
        drop(metadata);
        drop(publication);
        drop(lane);
        for hook in hooks {
            self.work.spawn("status.hook", hook);
        }
        Ok(published)
    }

    /// `publish` for one connection: once started it finishes even if that connection ends, as
    /// its status hooks and the other connections depend on it.
    pub(crate) async fn publish_detached(
        &self,
        state: &Arc<AppState>,
    ) -> anyhow::Result<Arc<PublishedSnapshot>> {
        self.publish_after_detached(state, PublicationFence::capture())
            .await
    }

    /// Retain the caller's fence across queueing and connection cancellation.
    pub(crate) async fn publish_after_detached(
        &self,
        state: &Arc<AppState>,
        since: PublicationFence,
    ) -> anyhow::Result<Arc<PublishedSnapshot>> {
        let state = state.clone();
        let publish = async move { state.runtime.publish_after(&state, since).await };
        self.work
            .run("server.runtime_publish", publish)
            .await
            .map_err(|error| anyhow::anyhow!("runtime publication stopped: {error:?}"))?
    }

    /// Read before projecting, so a change during the projection is seen by the next tick.
    /// `publish` projects from `workers` itself, so the recorded snapshot is what was published.
    async fn projection_inputs(&self, state: &AppState) -> ProjectionInputs {
        let instances: Vec<_> = state
            .instances
            .read()
            .await
            .iter()
            .filter(|inst| {
                !inst.is_structured()
                    && !inst.is_archived()
                    && !inst.is_trashed()
                    && crate::plugin::agent_integration::replies_configured(inst)
            })
            .cloned()
            .collect();
        let pane_prompts = if instances.is_empty() {
            HashMap::new()
        } else {
            tokio::task::spawn_blocking(move || {
                instances
                    .into_iter()
                    .map(|inst| {
                        let identity = crate::plugin::agent_integration::snapshot(&inst)
                            .and_then(|snapshot| {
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
            })
        };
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

    /// Call when changing a projection input that does not trigger a publish.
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

    pub(super) fn subscribe_snapshots(&self) -> watch::Receiver<Option<Arc<PublishedSnapshot>>> {
        self.snapshots.subscribe()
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
        self.request_publish_after(PublicationFence::capture());
    }

    /// Preserve a producer's commit fence, including when its notification arrives late.
    pub(crate) fn request_publish_after(&self, fence: PublicationFence) {
        let mut requested = self
            .publish_requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *requested = Some(requested.map_or(fence, |pending| pending.max(fence)));
        drop(requested);
        self.wake.notify_one();
    }

    /// Whether a publish was requested since the last call, consuming the request.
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
            cli_rename: true,
            cli_set_worktree_name: true,
            cli_attach_project: true,
            cli_no_sandbox: true,
            cli_terminal_stop: true,
            cli_terminal_start: true,
            cli_terminal_attach: true,
            cli_terminal_restart_all: true,
            cli_orphan_session_cleanup: true,
            cli_session_import_per_target: true,
            cli_set_session_id: true,
            cli_worktree_cleanup_guarded: true,
            cli_acp_prune: true,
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
    session_mutation_response_with(state, id, |_| Ok(outcome)).await
}

pub(crate) async fn session_mutation_response_with<T: serde::Serialize>(
    state: &Arc<AppState>,
    id: &str,
    outcome: impl FnOnce(&crate::daemon::SessionResponse) -> Result<Option<T>, Response>,
) -> Response {
    #[derive(serde::Serialize)]
    struct Body<'a, T> {
        #[serde(flatten)]
        session: &'a crate::daemon::SessionResponse,
        #[serde(skip_serializing_if = "Option::is_none")]
        outcome: Option<T>,
    }
    published_session_response(state, id, |session| match outcome(session) {
        Ok(outcome) => Json(Body { session, outcome }).into_response(),
        Err(response) => response,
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

impl NativeRuntime {
    pub(super) fn committed_outcome_response(&self, body: impl IntoResponse) -> Response {
        (
            [(crate::daemon::RUNTIME_EPOCH_HEADER, self.epoch.as_str())],
            body,
        )
            .into_response()
    }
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
    stop: SocketStop,
) -> Response {
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| async move {
            stop.run(follow_runtime(socket, state, local.map(|local| local.0)))
                .await;
        })
}

async fn send_frame(socket: &mut WebSocket, frame: Message) -> bool {
    let sent = tokio::time::timeout(Duration::from_secs(15), socket.send(frame)).await;
    matches!(sent, Ok(Ok(())))
}

/// Encode and send one creation-progress frame; false when the socket is gone.
async fn send_creation_progress(
    socket: &mut WebSocket,
    progress: &Arc<Vec<CreationProgress>>,
) -> bool {
    // One copy is inherent: the frame owns its payload. The caller's second
    // copy is not, and the watch channel already holds the vector behind an
    // `Arc` precisely so subscribers can share it.
    let frame = RuntimeFrame::<RuntimeSnapshot>::Creation(progress.as_ref().clone());
    let Ok(frame) = serde_json::to_string(&frame) else {
        return false;
    };
    send_frame(socket, Message::Text(frame.into())).await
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
    if let Err(error) = state.runtime.publish_detached(&state).await {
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
    if !send_frame(&mut socket, Message::Text(hello.into())).await
        || !send_frame(&mut socket, initial.frame.clone()).await
    {
        return;
    }
    if progress_granted {
        let current = creation_progress.borrow_and_update().clone();
        if !send_creation_progress(&mut socket, &current).await {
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
        if !send_frame(&mut socket, Message::Text(frame.into())).await {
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
        if !send_frame(&mut socket, Message::Text(frame.into())).await {
            return;
        }
    }
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_pong = tokio::time::Instant::now();
    loop {
        tokio::select! {
            changed = snapshots.changed() => {
                if changed.is_err() { break; }
                let snapshot = snapshots.borrow_and_update().clone();
                if let Some(snapshot) = snapshot {
                    if !send_frame(&mut socket, snapshot.frame.clone()).await { break; }
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Pong(_))) => last_pong = tokio::time::Instant::now(),
                Some(Ok(Message::Ping(payload))) => {
                    if !send_frame(&mut socket, Message::Pong(payload)).await { break; }
                }
                _ => break,
            },
            changed = creation_progress.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let current = creation_progress.borrow_and_update().clone();
                if !send_creation_progress(&mut socket, &current).await { break; }
            }
            changed = sandbox_progress.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let frame = RuntimeFrame::<RuntimeSnapshot>::Sandbox {
                    epoch: state.runtime.epoch.clone(),
                    progress: sandbox_progress.borrow_and_update().clone(),
                };
                let Ok(frame) = serde_json::to_string(&frame) else { break; };
                if !send_frame(&mut socket, Message::Text(frame.into())).await { break; }
            }
            changed = owner_diagnostics.changed(), if progress_granted => {
                if changed.is_err() { break; }
                let current = owner_diagnostics.borrow_and_update().clone();
                let frame = RuntimeFrame::<RuntimeSnapshot>::OwnerDiagnostics {
                    epoch: state.runtime.epoch.clone(), diagnostics: current.as_ref().clone(),
                };
                let Ok(frame) = serde_json::to_string(&frame) else { break; };
                if !send_frame(&mut socket, Message::Text(frame.into())).await { break; }
            }
            _ = heartbeat.tick() => {
                if last_pong.elapsed() >= Duration::from_secs(90)
                    || !send_frame(&mut socket, Message::Ping(Vec::new().into())).await { break; }
            }
        }
    }
}

pub(crate) async fn publish_loop(state: Arc<AppState>) {
    // Keep ownership here: shutdown drops subscriptions and aborts their receivers.
    let (config_changes, mut changed_configs) = tokio::sync::mpsc::channel(1);
    let mut config_receivers = tokio::task::JoinSet::new();
    let mut config_watches = HashMap::new();
    loop {
        reconcile_config_watches(
            &state,
            &config_changes,
            &mut config_receivers,
            &mut config_watches,
        )
        .await;
        let period = if state.runtime.has_subscribers() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        let woken = tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = tokio::time::sleep(period) => false,
            _ = state.runtime.wake.notified() => true,
            Some(()) = changed_configs.recv() => true,
        };
        let since = if woken {
            let requested = state
                .runtime
                .publish_requested
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let Some(since) = requested else { continue };
            since
        } else {
            if !state
                .runtime
                .timer_tick_projects(&state, Instant::now())
                .await
            {
                continue;
            }
            PublicationFence::capture()
        };
        if let Err(error) = state.runtime.publish_after(&state, since).await {
            tracing::error!(target: "server.runtime", %error, "runtime publication failed");
        }
    }
}

/// Watch the resolver's actual sources, not session paths (linked worktrees
/// share the main repository). Parent watches notice config-directory creation
/// and replacement; child watches notice file edits and atomic renames.
async fn reconcile_config_watches(
    state: &AppState,
    changes: &tokio::sync::mpsc::Sender<()>,
    receivers: &mut tokio::task::JoinSet<()>,
    watches: &mut HashMap<
        std::path::PathBuf,
        (
            crate::file_watch::WatchIdentity,
            crate::file_watch::SubscriptionHandle,
            tokio::task::AbortHandle,
        ),
    >,
) {
    use crate::file_watch::{capture_watch_identity, FileMatcher, WatchSpec};
    let projects: std::collections::HashSet<_> = state
        .instances
        .read()
        .await
        .iter()
        .map(|instance| instance.project_path.clone())
        .collect();
    let sources: std::collections::HashSet<_> = state
        .session_cfg_store
        .lock()
        .await
        .watch_sources
        .iter()
        .filter(|(project, _)| projects.contains(*project))
        .map(|(_, source)| source.clone())
        .collect();
    let mut desired = HashMap::new();
    for project in projects.iter().filter(|project| !project.is_empty()) {
        let project = std::fs::canonicalize(project).unwrap_or_else(|_| project.as_str().into());
        desired.insert(project.clone(), vec![project.join(".git")]);
    }
    for source in sources {
        let source = std::fs::canonicalize(&source).unwrap_or(source);
        desired.insert(
            source.clone(),
            vec![
                source.join(".agent-of-empires"),
                source.join(".aoe"),
                source.join(".git"),
            ],
        );
        for name in [".agent-of-empires", ".aoe"] {
            let dir = source.join(name);
            desired.insert(dir.clone(), vec![dir.join("config.toml")]);
        }
    }
    watches.retain(|dir, (identity, _, receiver)| {
        let retain = desired.contains_key(dir)
            && capture_watch_identity(dir).is_ok_and(|current| current == *identity);
        if !retain {
            receiver.abort();
        }
        retain
    });
    // Reap completed receivers without waiting on active subscriptions.
    while receivers.try_join_next().is_some() {}
    for (dir, paths) in desired {
        if watches.contains_key(&dir) {
            continue;
        }
        let Ok(identity) = capture_watch_identity(&dir) else {
            continue;
        };
        let spec = WatchSpec {
            dir: dir.clone(),
            matcher: FileMatcher::AnyOf(paths),
            debounce: None,
        };
        match state.file_watch.subscribe_channel_deferred(spec, 1) {
            Ok((mut events, subscription)) => {
                let changes = changes.clone();
                let receiver = receivers.spawn(async move {
                    while events.recv().await.is_some() {
                        // Full means another event already scheduled a projection.
                        _ = changes.try_send(());
                    }
                });
                watches.insert(dir, (identity, subscription, receiver));
                // Close the read/install gap, including a new config directory.
                state.runtime.request_publish();
            }
            Err(error) => {
                tracing::warn!(target: "server.runtime", %error, "repository config watch unavailable; using projection safety net");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    type TestSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn start_test_streams(
        state: &Arc<AppState>,
        login_id: String,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let router = axum::Router::new()
            .route(
                "/status",
                axum::routing::get(crate::server::session_status_ws::session_status_ws),
            )
            .route("/runtime", axum::routing::get(runtime_ws))
            .layer(Extension(crate::server::auth::AuthenticatedBrowserSession(
                login_id,
            )))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (address, server)
    }

    async fn next_status_frame(socket: &mut TestSocket) -> serde_json::Value {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            if let Ok(text) = message.into_text() {
                // Ignore pings, but a resync or other text frame must not pass as status.
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn repository_config_events_republish_provider_rows() -> anyhow::Result<()> {
        use crate::file_watch::test_support::{
            dispatch_barrier, manual_filewatch_dispatching, notify_local_change,
        };
        let _home = crate::session::test_support::isolate_app_dir();
        // Canonical metadata refuses an empty profile catalogue.
        crate::session::get_profile_dir("default")?;
        crate::session::config::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("wrapper".into(), "work-wrapper".into());
            config
                .session
                .agent_acp_cmd
                .insert("wrapper".into(), " ".into());
        })?;
        let repo = tempfile::tempdir()?;
        // The removed directory cannot be canonicalized at dispatch time.
        let repo_root = repo.path().canonicalize()?;
        let config_dir = repo_root.join(".agent-of-empires");
        let legacy_dir = repo_root.join(".aoe");
        std::fs::create_dir(&legacy_dir)?;
        std::fs::write(
            legacy_dir.join("config.toml"),
            "[session.agent_detect_as]\nwrapper = \"claude\"\n",
        )?;
        let mut row = crate::session::Instance::new("routed", repo_root.to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "wrapper".into();
        row.runtime = crate::session::View::Structured;
        let linked = tempfile::tempdir()?;
        let linked_root = linked.path().canonicalize()?;
        let gitdir = repo_root.join(".git/worktrees/linked");
        let gitfile = linked_root.join(".git");
        std::fs::create_dir_all(&gitdir)?;
        std::fs::write(&gitfile, format!("gitdir: {}\n", gitdir.display()))?;
        // The worktree admin directory must vouch for the linked checkout.
        std::fs::write(gitdir.join("gitdir"), format!("{}\n", gitfile.display()))?;
        let mut linked_row = row.clone();
        linked_row.id = uuid::Uuid::new_v4().to_string();
        linked_row.project_path = linked_root.to_str().unwrap().into();
        let (filewatch, backend) = manual_filewatch_dispatching();
        let state = crate::server::test_support::build_test_app_state_configured(
            vec![row, linked_row],
            |state| crate::server::test_support::replace_file_watch(state, filewatch.clone()),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let initial = state.runtime.publish(&state).await?;
        let [main, linked] = initial.value.contents.sessions.as_slice() else {
            panic!("expected a row for both checkouts");
        };
        let inherited = main.acp_providers.clone();
        assert!(!inherited.is_empty());
        assert_eq!(linked.acp_providers, inherited);
        let mut snapshots = state.runtime.subscribe_snapshots();
        let _shutdown = state.shutdown.clone().drop_guard();
        let publisher = tokio::spawn(publish_loop(state.clone()));
        // Source, linked-worktree metadata, and the legacy directory are live
        // before any mutation; no kernel delivery timing is involved.
        let installed: std::collections::HashSet<_> =
            (0..3).map(|_| backend.complete_watch(Ok(()))).collect();
        assert_eq!(
            installed,
            std::collections::HashSet::from([repo_root, linked_root, legacy_dir.clone()])
        );
        for (case, expected) in [("create", false), ("replace", true), ("remove", false)] {
            match case {
                "create" => {
                    std::fs::create_dir(&config_dir)?;
                    std::fs::write(
                        config_dir.join("config.toml"),
                        "[session.agent_detect_as]\nwrapper = \"codex\"\n",
                    )?;
                    notify_local_change(&filewatch, &config_dir);
                }
                "replace" => {
                    let replacement = config_dir.join("replacement");
                    std::fs::write(
                        &replacement,
                        "[session.agent_detect_as]\nwrapper = \"claude\"\n",
                    )?;
                    std::fs::rename(replacement, config_dir.join("config.toml"))?;
                    notify_local_change(&filewatch, &config_dir.join("config.toml"));
                }
                _ => {
                    std::fs::write(
                        legacy_dir.join("config.toml"),
                        "[session.agent_detect_as]\nwrapper = \"codex\"\n",
                    )?;
                    std::fs::remove_dir_all(&config_dir)?;
                    notify_local_change(&filewatch, &config_dir);
                }
            }
            dispatch_barrier(&filewatch).await;
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let matches = snapshots
                        .borrow_and_update()
                        .as_ref()
                        .is_some_and(|snapshot| {
                            let rows = &snapshot.value.contents.sessions;
                            rows.len() == 2
                                && rows.iter().all(|row| {
                                    if expected {
                                        row.acp_providers == inherited
                                    } else {
                                        row.acp_providers.is_empty()
                                    }
                                })
                        });
                    if matches {
                        break;
                    }
                    snapshots.changed().await.unwrap();
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("no updated provider rows after config {case}"))?;
            if case == "create" {
                assert_eq!(backend.complete_watch(Ok(())), config_dir);
            }
        }
        state.shutdown.cancel();
        publisher.await?;
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_login_that_ends_closes_a_stream_but_not_the_publication_it_waits_for() {
        let _home = crate::session::test_support::isolate_app_dir();
        let limit = Duration::from_secs(10);
        for path in ["/status", "/runtime"] {
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            let logins = &state.login_manager;
            let id = logins.create_session(&[7; 32], "127.0.0.1", "").await;
            let (address, server) = start_test_streams(&state, id.clone()).await;

            let mut snapshots = state.runtime.snapshots.subscribe();
            let publication = state.publication.write().await;
            let url = format!("ws://{address}{path}");
            let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            if path == "/status" {
                socket.next().await.expect("ready").unwrap();
                let change = crate::server::push::StatusChange {
                    instance_id: "s-1".into(),
                    instance_title: String::new(),
                    effective_profile: "default".into(),
                    old: crate::session::Status::Running,
                    new: crate::session::Status::Waiting,
                    at: crate::time::Timestamp::now(),
                    publication_fence: PublicationFence::capture(),
                    restores_prior: false,
                    boot_seed: false,
                };
                state.status_tx.send(change).unwrap();
            }
            let publishing = async {
                while state.runtime.publish_lane.try_lock().is_ok() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(limit, publishing).await.expect(path);

            assert!(logins.revoke_session(&id).await);
            let closed = async { while let Some(Ok(_)) = socket.next().await {} };
            tokio::time::timeout(limit, closed).await.expect(path);
            drop(publication);
            let published = tokio::time::timeout(limit, snapshots.changed()).await;
            published.expect(path).unwrap();
            server.abort();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn three_status_sockets_and_a_delayed_wake_share_one_projection() {
        use crate::session::Status;

        let _home = crate::session::test_support::isolate_app_dir();
        let limit = Duration::from_secs(10);
        let mut row = crate::session::Instance::new("shared", "/repo");
        row.status = Status::Stopped;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        state.runtime.publish(&state).await.unwrap();
        let before = state.runtime.projection_runs.load(Ordering::Relaxed);
        let login_id = state
            .login_manager
            .create_session(&[7; 32], "127.0.0.1", "")
            .await;
        let (address, server) = start_test_streams(&state, login_id).await;
        let mut sockets = Vec::new();
        for _ in 0..3 {
            let (mut socket, _) =
                tokio_tungstenite::connect_async(format!("ws://{address}/status"))
                    .await
                    .unwrap();
            let ready = tokio::time::timeout(limit, next_status_frame(&mut socket))
                .await
                .unwrap();
            assert_eq!(ready["kind"], "ready");
            sockets.push(socket);
        }
        let change = {
            let mut rows = state.instances.write().await;
            rows[0].status = Status::Waiting;
            crate::server::push::StatusChange {
                instance_id: id.clone(),
                instance_title: "shared".into(),
                effective_profile: "default".into(),
                old: Status::Stopped,
                new: Status::Waiting,
                at: crate::time::Timestamp::now(),
                publication_fence: PublicationFence::capture(),
                restores_prior: false,
                boot_seed: false,
            }
        };
        let fence = change.publication_fence;
        let mut publisher = Box::pin(publish_loop(state.clone()));
        let mut cursor = None;
        // Replay the same committed move only after all sockets received it once.
        // A fresh per-connection fence must then re-project, regardless of how the
        // first three handlers happened to be scheduled.
        for delivery in [change.clone(), change] {
            assert_eq!(state.status_tx.send(delivery).unwrap(), 3);
            state.runtime.request_publish_after(fence);
            for socket in &mut sockets {
                let frame = tokio::time::timeout(limit, async {
                    tokio::select! {
                        _ = &mut publisher => panic!("publisher stopped before status delivery"),
                        frame = next_status_frame(socket) => frame,
                    }
                })
                .await
                .expect("status delivery");
                assert_eq!(frame["kind"], "status");
                assert_eq!(frame["id"], id);
                assert_eq!(frame["status"], "Waiting");
                let actual = (frame["epoch"].clone(), frame["revision"].clone());
                assert_eq!(*cursor.get_or_insert_with(|| actual.clone()), actual);
            }
        }

        // A listener can wake only after the sockets already projected its move. The publisher
        // finishes the publication it took before it sees the shutdown.
        state.runtime.request_publish_after(fence);
        assert!(futures_util::poll!(&mut publisher).is_pending());
        assert!(state.runtime.publish_requested.lock().unwrap().is_none());
        state.shutdown.cancel();
        publisher.await;

        let published = state.runtime.snapshot(&state).await.unwrap();
        let (epoch, revision) = cursor.unwrap();
        assert_eq!(epoch, published.value.cursor.epoch);
        assert_eq!(revision, published.value.cursor.revision.to_string());
        assert_eq!(published.value.contents.sessions[0].status, "Waiting");
        assert_eq!(
            state.runtime.projection_runs.load(Ordering::Relaxed) - before,
            1
        );
        drop(sockets);
        server.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_older_queued_request_cannot_hide_a_newer_committed_change() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("shared", "/repo");
        row.status = crate::session::Status::Stopped;
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        let older = PublicationFence::capture();
        state.runtime.publish(&state).await.unwrap();
        let publication = state.publication.write().await;
        state.instances.write().await[0].status = crate::session::Status::Waiting;
        let newer = PublicationFence::capture();
        drop(publication);
        state.runtime.request_publish_after(newer);
        state.runtime.request_publish_after(older);
        let mut publisher = Box::pin(publish_loop(state.clone()));
        assert!(futures_util::poll!(&mut publisher).is_pending());
        assert!(state.runtime.publish_requested.lock().unwrap().is_none());
        state.shutdown.cancel();
        publisher.await;
        let published = state.runtime.snapshot(&state).await.unwrap();
        assert_eq!(published.value.contents.sessions[0].status, "Waiting");
        assert_eq!(state.runtime.projection_runs.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_projection_started_before_a_change_cannot_satisfy_it() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = crate::session::Instance::new("before", "/repo");
        row.status = crate::session::Status::Stopped;
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        // The row projection is captured before metadata. ACP can commit under instances alone.
        let metadata = state.canonical_metadata.write().await;
        let mut publishing = Box::pin(state.runtime.publish(&state));
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut publishing => panic!("publication finished while metadata was locked"),
                _ = async {
                    while state.runtime.projection_runs.load(Ordering::Relaxed) == 0 {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        let since = {
            let mut rows = state.instances.write().await;
            rows[0].status = crate::session::Status::Waiting;
            PublicationFence::capture()
        };
        drop(metadata);
        let before = publishing.await.unwrap();
        let after = state.runtime.publish_after(&state, since).await.unwrap();
        assert_eq!(before.value.contents.sessions[0].status, "Stopped");
        assert_eq!(
            after.value.contents.sessions[0].status, "Waiting",
            "the later status must be reprojected"
        );
        assert_eq!(
            after.value.cursor.revision,
            before.value.cursor.revision + 1
        );
        assert_eq!(state.runtime.projection_runs.load(Ordering::Relaxed), 2);
    }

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

    #[cfg(unix)]
    async fn report_degraded(state: &Arc<AppState>, tag: &str) {
        *state.canonical_health.write().await = RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec![tag.into()],
        };
        *state.canonical_diagnostics.write().unwrap() = vec![crate::daemon::OwnerLoadDiagnostic {
            path: format!("/{tag}"),
            message: tag.into(),
        }];
        state
            .runtime
            .publish_creation_progress(vec![CreationProgress {
                session_id: "s".into(),
                request_key: None,
                title: tag.into(),
                profile: "test".into(),
                phase: crate::daemon::CreationPhase::CreateHooks,
                command: None,
                output: vec!["HOOK_SECRET".into()],
                cancelled: false,
            }]);
        state
            .runtime
            .sandbox_progress
            .send_replace(vec![crate::daemon::SandboxProgress {
                operation_id: tag.into(),
                session_id: "s".into(),
                profile: "test".into(),
                activity: tag.into(),
            }]);
        state.runtime.publish(state).await.unwrap();
    }

    #[cfg(unix)]
    async fn next_runtime_frame(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>,
    ) -> RuntimeFrame {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Wire;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match ws.next().await {
                    Some(Ok(Wire::Text(text))) => {
                        return serde_json::from_str(text.as_str()).unwrap()
                    }
                    Some(Ok(_)) => {}
                    other => panic!("runtime stream ended: {other:?}"),
                }
            }
        })
        .await
        .expect("runtime frame before deadline")
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn runtime_ws_sends_progress_and_owner_diagnostics_only_to_the_local_owner() {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()
            .unwrap()
            .canonicalize()
            .unwrap();
        for (n, owner) in [false, true].into_iter().enumerate() {
            let state = crate::server::test_support::build_test_app_state(Vec::new());
            report_degraded(&state, "initial").await;
            let mut router = axum::Router::new()
                .route("/api/runtime/ws", axum::routing::get(runtime_ws))
                .with_state(state.clone());
            if owner {
                router = router.layer(Extension(Principal::LocalPeer {
                    uid: nix::unistd::geteuid().as_raw(),
                }));
            }
            let socket = app.join(format!("daemon/rt{n}.sock"));
            let server =
                crate::server::test_support::serve_owner_router_for_test(&socket, router).await;
            let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let (mut ws, _) =
                tokio_tungstenite::client_async("ws://localhost/api/runtime/ws", stream)
                    .await
                    .unwrap();
            let mut seen = Vec::new();
            // Each round leaves a leaked watch frame ready beside the Snapshot, and select picks
            // at random, so a missing guard slips through all rounds with chance (1/4)^rounds.
            let tags = std::iter::once(None).chain(('a'..='h').map(|c| Some(c.to_string())));
            for tag in tags {
                if let Some(tag) = &tag {
                    report_degraded(&state, tag).await;
                }
                loop {
                    let frame = next_runtime_frame(&mut ws).await;
                    let barrier = matches!(frame, RuntimeFrame::Snapshot(_));
                    seen.push(frame);
                    if barrier {
                        break;
                    }
                }
            }
            // Initial owner frames carry "initial"; only a live update carries the last tag.
            let live = |seen: &[RuntimeFrame]| {
                let mut live = [false; 3];
                for frame in seen {
                    match frame {
                        RuntimeFrame::Creation(p) => live[0] |= p[0].title == "h",
                        RuntimeFrame::Sandbox { progress, .. } => {
                            live[1] |= progress[0].activity == "h"
                        }
                        RuntimeFrame::OwnerDiagnostics { diagnostics, .. } => {
                            live[2] |= diagnostics[0].message == "h"
                        }
                        _ => {}
                    }
                }
                live
            };
            while owner && live(&seen) != [true; 3] {
                seen.push(next_runtime_frame(&mut ws).await);
            }
            for frame in &seen {
                match frame {
                    RuntimeFrame::Hello(info) => {
                        assert_eq!(!info.owner_diagnostics.is_empty(), owner)
                    }
                    RuntimeFrame::Snapshot(_) => {}
                    RuntimeFrame::Creation(_)
                    | RuntimeFrame::Sandbox { .. }
                    | RuntimeFrame::OwnerDiagnostics { .. } => assert!(owner, "leaked {frame:?}"),
                }
            }
            state.shutdown.cancel();
            server.abort();
        }
    }

    #[test]
    fn timer_ticks_project_only_on_changed_inputs_or_after_the_safety_net() {
        let base = Instant::now();
        let inputs = ProjectionInputs {
            generation: 1,
            mutation_epoch: 1,
            events: 1,
            workers: HashMap::from([(
                "s".into(),
                crate::acp::supervisor::WorkerSnapshot {
                    state: crate::daemon::AcpWorkerState::Running,
                    start: None,
                    native_session_id: Some("root".into()),
                },
            )]),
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
                    i.workers.get_mut("s").unwrap().state = crate::daemon::AcpWorkerState::Stopping;
                }),
                at(1),
                true,
            ),
            (
                "worker native root changed",
                last.as_ref(),
                &changed(|i| {
                    i.workers.get_mut("s").unwrap().native_session_id = Some("new-root".into());
                }),
                at(1),
                true,
            ),
        ];
        for (name, last, current, now, want) in cases {
            assert_eq!(should_project_on_tick(last, current, now), want, "{name}");
        }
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
                    _ => row.runtime = crate::session::View::Structured,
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
                .record(
                    &row.id,
                    1,
                    &crate::acp::state::Event::PlanUpdated { plan },
                    &crate::acp::event_sender::EventMetadata::history(),
                )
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
