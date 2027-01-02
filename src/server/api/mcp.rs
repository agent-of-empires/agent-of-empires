//! REST handlers for the unified MCP management surface (#1996).
//!
//! `GET /api/mcp/servers` resolves the effective MCP set for an agent and
//! returns the redaction-safe view the dashboard renders. The mutating routes
//! resolve a conflict and keep or drop a server removed from a native config,
//! and create, edit or delete AoE-owned global servers.
//! All values are redacted; AoE never writes an agent-native config.

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Extension, Json,
};
use serde::Deserialize;

use super::mutation_guard::{mutation_gate, ElevatedMutationGuard};
use super::{api_error, api_error_with_code_header, AppState};
use crate::daemon::{
    ApiErrorCode, McpPluginListStatus, McpPluginListing, McpToggleInherited, McpToggleLayer,
    McpToggleList, McpToggleQuery, McpToggleRow, McpToggleTarget, McpToggleWrite,
};
use crate::plugin::mcp_serve::PluginListStatus;
use crate::plugin::native_data::{self, NativeCall};
use crate::server::auth::AuthenticatedBrowserSession;
use crate::server::principal::{authorize, Capability, Principal};
use crate::session::config::profile_config;
use crate::session::mcp::mcp_model::{
    self, McpProvenance, ResolvedMcpServer, ToggleRow, ToggleRowKind, ToggleScope,
};
use crate::session::mcp::mcp_overrides::{self, McpServerInput, McpWriteError};
use crate::session::mcp::mcp_state::{self, ConflictWinner};
use crate::session::mcp::mcp_toggle::{self, McpToggles, ToggleLayer};
use crate::session::mcp::project_mcp::ProjectMcpServer;

#[derive(Debug, Deserialize)]
pub struct AgentQuery {
    /// Agent whose effective set to resolve; defaults to the configured tool.
    agent: Option<String>,
    /// Profile whose set to resolve; defaults to the served profile.
    profile: Option<String>,
    /// Probe eligible servers that were never checked or whose answer is unknown. Without it the list never probes.
    refresh: Option<bool>,
    /// With `refresh`, probe only the server with this `loginId`; the others answer from the cache.
    only: Option<String>,
}

/// Resolve the agent to inspect: explicit query value, else the profile's
/// configured default tool, else the first available agent.
pub(super) fn resolve_agent(profile: &str, requested: Option<String>) -> String {
    requested.unwrap_or_else(|| {
        crate::agents::session_default_or_configured(
            &profile_config::resolve_config_or_warn(profile).session,
        )
    })
}

/// `GET /api/mcp/servers?agent=<a>`: the effective set plus drift, redacted.
pub async fn get_mcp_servers(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AgentQuery>,
) -> impl IntoResponse {
    // The effective MCP surface is read out of the agents' own config files on
    // this host, so it is admin state this mode has no business seeing.
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let refresh = query.refresh.unwrap_or(false);
    let only = query.only.clone();
    let request = McpSettingsRequest {
        profile: query.profile,
        agent: query.agent,
    };
    let result = request.run(&state, true, |selected, provider, _| {
        let agent = &selected.agent;
        let view = mcp_model::resolve_surface(
            agent, Some(&selected.profile), &selected.cwd, None, provider.as_ref(),
        );
        let known = crate::session::list_profiles()
            .map(|listed| listed.contains(&selected.profile))
            .unwrap_or(false);
        let targets = [("effective", &view.effective), ("disabled", &view.disabled)]
            .into_iter()
            .flat_map(|(section, servers)| {
                servers.iter().enumerate().filter_map(move |(index, s)| {
                    super::mcp_auth::login_target(s).map(|target| (section, index, target))
                })
            })
            .collect::<Vec<_>>();
        (targets, serde_json::json!({
            "agent": agent,
            "profile": known.then_some(&selected.profile),
            "effective": view.effective.iter().map(|s| s.redacted()).collect::<Vec<_>>(),
            "keptOnRemoval": view.kept_on_removal.iter().map(|s| {
                let mut row = serde_json::json!(s.redacted());
                row["globalEntry"] = serde_json::json!(mcp_overrides::global_entry(&s.def));
                row
            }).collect::<Vec<_>>(),
            "disabled": view.disabled.iter().map(|s| s.redacted()).collect::<Vec<_>>(),
            "conflicts": view
                .conflicts
                .iter()
                .map(|c| serde_json::json!({
                    "name": c.current.name,
                    "agent": c.agent,
                    "previous": c.previous.redacted_summary(),
                    "current": c.current.redacted_summary(),
                    // Optimistic-concurrency token for the resolve endpoint.
                    "fingerprint": c.fingerprint(),
                    // Whether keeping AoE's version can write the global mcp.json.
                    "globalEntry": mcp_overrides::global_entry(&c.previous),
                    // The layer above the native file that has this name, seen from the Daemon's cwd.
                    "shadowedBy": view
                        .effective
                        .iter()
                        .find(|s| s.def.name == c.current.name)
                        .filter(|s| !matches!(s.provenance, McpProvenance::AgentNative { .. }))
                        .map(|s| s.provenance.label()),
                }))
                .collect::<Vec<_>>(),
            "driftPaused": view.drift_paused,
            "nativePluginFailed": provider
                .as_ref()
                .and_then(|read| read.as_ref().err())
                .and_then(native_data::PluginFailed::of)
                .map(|failed| &failed.plugin),
            "nativeStore": view.native_store,
        }))
    }).await;

    match result {
        Ok((targets, mut body)) => {
            super::mcp_auth::annotate_login_state(
                &state,
                &mut body,
                targets,
                refresh,
                only.as_deref(),
            )
            .await;
            Json(body).into_response()
        }
        Err(refused) => refused,
    }
}

fn resolve_failed() -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "resolve_failed"})),
    )
        .into_response()
}

fn surface_cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

const MCP_STORE_LOOKUP_LIMIT: Duration = Duration::from_secs(2);
static MCP_STORE_LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

type NativeAnswer = Option<anyhow::Result<mcp_model::NativeRead>>;

#[derive(Clone, Default)]
struct McpSettingsRequest {
    profile: Option<String>,
    agent: Option<String>,
}

#[derive(PartialEq, Eq)]
struct McpSelection {
    profile: String,
    identity: Option<(u64, u64)>,
    agent: String,
    cwd: PathBuf,
    provider: Option<native_data::McpSnapshot>,
}

impl McpSettingsRequest {
    fn for_agent(agent: String) -> Self {
        Self {
            profile: None,
            agent: Some(agent),
        }
    }

    fn capture(&self, served: &str) -> (McpSelection, Option<crate::session::Storage>) {
        let profile =
            crate::session::config::effective_profile(self.profile.as_deref().unwrap_or(served));
        let storage = crate::session::Storage::open_reference(&profile).ok();
        let identity = storage
            .as_ref()
            .and_then(|store| store.bound_profile_identity().ok());
        let agent = resolve_agent(&profile, self.agent.clone());
        let cwd = surface_cwd();
        let provider = native_data::surface_mcp_snapshot(&agent, Some(&profile), Some(&cwd));
        (
            McpSelection {
                profile,
                identity,
                agent,
                cwd,
                provider,
            },
            storage,
        )
    }

    /// Provider lookups and dispatch run outside the namespace. Keep the profile handle alive
    /// across that gap so a replacement cannot reuse the old directory's identity.
    async fn run<T: Send + 'static>(
        self,
        state: &AppState,
        read: bool,
        use_route: impl FnOnce(McpSelection, NativeAnswer, Option<String>) -> T + Send + 'static,
    ) -> Result<T, axum::response::Response> {
        let request = self.clone();
        let route = state
            .blocking_on_served_profile(move |served| {
                if let Some(profile) = request.profile.as_deref() {
                    require_listed_profile(profile)?;
                }
                let (selected, binding) = request.capture(served);
                // The built-in reader needs no unlocked provider phase. Use the selection
                // under the same guard so a queued rename can't split capture from use.
                let route = if selected.provider.is_none() {
                    ControlFlow::Break(use_route(selected, None, None))
                } else {
                    ControlFlow::Continue((selected, binding, use_route))
                };
                Ok::<_, axum::response::Response>(route)
            })
            .await
            .map_err(|_| resolve_failed())??;
        let (selected, binding, use_route) = match route {
            ControlFlow::Break(result) => return Ok(result),
            ControlFlow::Continue(provider) => provider,
        };
        let current = resolve_mcp_store(selected.provider.clone()).await?;
        let (selected, answer, key) = if read && current.is_some() {
            let selected = self
                .with_current(state, selected, None, |selected| selected)
                .await?;
            let read = native_data::read_mcp(current).await;
            let current = resolve_mcp_store(selected.provider.clone()).await?;
            let key = current
                .as_ref()
                .and_then(|call| call.as_ref().ok())
                .map(|call| call.drift_key.clone());
            let answer = read.if_resolved(current);
            if matches!(&answer, Some(Err(error)) if error.is::<native_data::SettingsChanged>()) {
                return Err(stale());
            }
            (selected, answer, key)
        } else {
            let key = current
                .transpose()
                .map_err(|_| resolve_failed())?
                .map(|call| call.drift_key);
            (selected, None, key)
        };
        self.with_current(state, selected, binding, move |selected| {
            use_route(selected, answer, key)
        })
        .await
    }

    async fn with_current<T: Send + 'static>(
        &self,
        state: &AppState,
        selected: McpSelection,
        binding: Option<crate::session::Storage>,
        work: impl FnOnce(McpSelection) -> T + Send + 'static,
    ) -> Result<T, axum::response::Response> {
        let request = self.clone();
        state
            .blocking_on_served_profile(move |served| {
                let _binding = binding;
                if request.capture(served).0 != selected {
                    return Err(stale());
                }
                Ok(work(selected))
            })
            .await
            .map_err(|_| resolve_failed())?
    }
}

pub(super) async fn resolve_mcp_store(
    snapshot: Option<native_data::McpSnapshot>,
) -> Result<Option<anyhow::Result<NativeCall>>, axum::response::Response> {
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    // Timed-out syscalls may still be running. Hold the permit in the worker until it exits.
    let permit = MCP_STORE_LOOKUPS
        .try_acquire()
        .map_err(|_| resolve_failed())?;
    let mut work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        snapshot.resolve()
    });
    match tokio::time::timeout(MCP_STORE_LOOKUP_LIMIT, &mut work).await {
        Ok(result) => result.map(Some).map_err(|_| resolve_failed()),
        Err(_) => {
            work.abort(); // Cancels queued work, not a blocking syscall that already started.
            Err(resolve_failed())
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ResolveConflictBody {
    agent: String,
    /// The `nativeStore` the surface showed.
    store: String,
    /// "aoe" keeps AoE's last-seen definition (promoted to global mcp.json);
    /// "native" accepts the native config's current definition.
    winner: String,
    /// The token the surface captured when it opened the modal; the resolution
    /// is rejected as stale if the snapshot changed since.
    fingerprint: String,
}

/// Only the built-in reader needs to look up its path here. Plugin routes already have a
/// resolved key, which may name a different config file than the built-in reader would open.
fn builtin_store_path(selected: &McpSelection, store: &str) -> anyhow::Result<Option<PathBuf>> {
    let profile = Some(selected.profile.as_str());
    let session_env = mcp_model::session_env_for_discovery(profile);
    let path = mcp_model::served_native_path(&selected.agent, profile, &session_env, None)?;
    Ok((mcp_model::store_key(&path) == store).then_some(path))
}

fn drift_read(
    selected: &McpSelection,
    store: &str,
    provider: NativeAnswer,
    key: Option<String>,
) -> anyhow::Result<NativeAnswer> {
    let read = if let Some(read) = provider {
        if key.as_deref() != Some(store) {
            return Ok(None);
        }
        read
    } else {
        let Some(path) = builtin_store_path(selected, store)? else {
            return Ok(None);
        };
        mcp_model::read_native_at(&selected.agent, path, None)
    };
    // The built-in path can change between the check above and this read.
    Ok((!read.as_ref().is_ok_and(|read| read.store != store)).then_some(read))
}

fn stale() -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({"status": "stale"})),
    )
        .into_response()
}

/// `POST /api/mcp/servers/{name}/resolve`: resolve a conflict (feature C).
pub async fn resolve_mcp_conflict(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    session: Option<Extension<AuthenticatedBrowserSession>>,
    principal: Option<Extension<Principal>>,
    body: Result<Json<ResolveConflictBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    // CityHall renders the MCP servers tab read-only (display only).
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Ok(Json(body)) = body else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_body"})),
        )
            .into_response();
    };
    let winner = match body.winner.as_str() {
        "aoe" => ConflictWinner::Aoe,
        "native" => ConflictWinner::Native,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_winner"})),
            )
                .into_response()
        }
    };

    // Keeping AoE's version writes the global mcp.json, so it needs what creating a server does.
    if winner == ConflictWinner::Aoe {
        let local_owner = authorize(principal.as_deref(), Capability::SkipElevation);
        if let Err(resp) = mutation_gate(&state, session.as_deref(), local_owner).await {
            return resp;
        }
    }

    let (agent, winner_label, server) = (body.agent.clone(), body.winner.clone(), name.clone());
    let supervisor = state.acp_supervisor.clone();
    let result = McpSettingsRequest::for_agent(agent.clone())
        .run(&state, true, move |selected, provider, key| {
            let writing = supervisor.mcp_write();
            let result = (|| {
                let Some(read) = drift_read(&selected, &body.store, provider, key)? else {
                    return Ok(mcp_state::ResolveStatus::Stale);
                };
                let reconcile = mcp_state::reconcile_agent(&body.agent, &read?)?;
                let Some(conflict) = reconcile
                    .conflicts
                    .into_iter()
                    .find(|c| c.current.name == name)
                else {
                    return Ok(mcp_state::ResolveStatus::Stale);
                };
                mcp_state::resolve_conflict(&conflict, winner, &body.fingerprint)
            })();
            let stored = match &result {
                Ok(status) => matches!(status, mcp_state::ResolveStatus::Applied),
                Err(e) => promoted(e),
            };
            if !stored {
                writing.stored_nothing();
            }
            result
        })
        .await;

    match result {
        Ok(Ok(mcp_state::ResolveStatus::Applied)) => {
            tracing::info!(target: "http.api", name = %server, %agent, winner = %winner_label, "mcp server resolved");
            Json(serde_json::json!({"status": "applied"})).into_response()
        }
        Ok(Ok(mcp_state::ResolveStatus::Stale)) => stale(),
        Ok(Err(e)) => refusal_or_internal(e),
        Err(refused) => refused,
    }
}

/// The global write landed although the request failed.
fn promoted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<mcp_state::ChoiceNotRecorded>()
        .is_some()
}

#[derive(Debug, Deserialize)]
pub struct KeptServerBody {
    agent: String,
    /// The `nativeStore` the surface showed. Compared with the served one, never opened.
    store: String,
}

/// `POST /api/mcp/servers/{name}/keep`: keep a removed server, promoting it
/// into the global `mcp.json`.
pub async fn keep_mcp_server(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(name): Path<String>,
    body: Result<Json<KeptServerBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    let Ok(Json(body)) = body else {
        return bad_body();
    };
    let (agent, server) = (body.agent.clone(), name.clone());
    let supervisor = state.acp_supervisor.clone();
    let result = McpSettingsRequest::for_agent(agent.clone())
        .run(&state, true, move |selected, provider, key| {
            let writing = supervisor.mcp_write();
            let result = (|| {
                // A list with this row can't be current while its servers can't be read.
                let Some(Ok(read)) = drift_read(&selected, &body.store, provider, key)? else {
                    return Ok(None);
                };
                // Keeping a server added back since the list was shown would promote the old
                // definition over the new one.
                if mcp_state::is_added_back(&read, &name) {
                    return Ok(None);
                }
                mcp_state::keep_removed(&body.agent, &body.store, &name).map(Some)
            })();
            let stored = match &result {
                Ok(kept) => *kept == Some(true),
                Err(e) => promoted(e),
            };
            if !stored {
                writing.stored_nothing();
            }
            result
        })
        .await;
    match result {
        Ok(Ok(Some(true))) => {
            tracing::info!(target: "http.api", name = %server, %agent, "mcp server kept");
            Json(serde_json::json!({"status": "kept"})).into_response()
        }
        Ok(Ok(None)) => stale(),
        Ok(Ok(Some(false))) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"status": "not_found"})),
        )
            .into_response(),
        Ok(Err(e)) => refusal_or_internal(e),
        Err(refused) => refused,
    }
}

/// `POST /api/mcp/servers/{name}/drop`: drop a kept-on-removal server without
/// promoting it (feature D).
pub async fn drop_mcp_server(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Result<Json<KeptServerBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    // CityHall renders the MCP servers tab read-only (display only).
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Ok(Json(body)) = body else {
        return bad_body();
    };
    let (agent, server) = (body.agent.clone(), name.clone());
    let supervisor = state.acp_supervisor.clone();
    let result = McpSettingsRequest::for_agent(agent.clone())
        .run(&state, false, move |selected, _, key| {
            let writing = supervisor.mcp_write();
            let result = (|| {
                let current = match key {
                    Some(key) => key == body.store,
                    None => builtin_store_path(&selected, &body.store)?.is_some(),
                };
                if !current {
                    return Ok::<_, anyhow::Error>(None);
                }
                mcp_state::forget_native(&body.agent, &body.store, &name).map(Some)
            })();
            if !matches!(result, Ok(Some(()))) {
                writing.stored_nothing();
            }
            result
        })
        .await;
    match result {
        Ok(Ok(None)) => stale(),
        Ok(Ok(Some(()))) => {
            tracing::info!(target: "http.api", name = %server, %agent, "mcp server dropped");
            Json(serde_json::json!({"status": "dropped"})).into_response()
        }
        Ok(Err(_)) => internal_error(),
        Err(refused) => refused,
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateMcpServerBody {
    name: String,
    #[serde(flatten)]
    input: McpServerInput,
}

pub(super) type JsonBody<T> = Result<Json<T>, axum::extract::rejection::JsonRejection>;

fn write_error(error: McpWriteError) -> axum::response::Response {
    match error {
        McpWriteError::Invalid(m) => api_error(StatusCode::BAD_REQUEST, "invalid_mcp_server", m),
        McpWriteError::Exists(name) => api_error(
            StatusCode::CONFLICT,
            "mcp_server_exists",
            format!("an AoE-owned server named \"{name}\" already exists"),
        ),
        McpWriteError::NotFound(m) => api_error(StatusCode::NOT_FOUND, "mcp_server_not_found", m),
        McpWriteError::ReadOnly(m) => api_error(StatusCode::FORBIDDEN, "mcp_read_only", m),
        McpWriteError::Io(e) => {
            tracing::warn!(target: "acp.mcp", error = %e, "global mcp.json write failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "could not write the global mcp.json",
            )
        }
    }
}

fn redacted_global(server: ProjectMcpServer) -> serde_json::Value {
    let resolved = ResolvedMcpServer {
        def: server,
        provenance: McpProvenance::Global,
        shadowed: Vec::new(),
    };
    serde_json::json!(resolved.redacted())
}

/// Runs a blocking global write, mapping a miss to read-only when another layer owns the name.
pub(crate) async fn run_write<R: Send + 'static>(
    state: &AppState,
    write: impl FnOnce() -> Result<R, McpWriteError> + Send + 'static,
) -> Result<R, McpWriteError> {
    let io = |e: tokio::task::JoinError| McpWriteError::Io(e.into());
    let writing = state.acp_supervisor.mcp_write();
    let missing = match state
        .blocking_on_served_profile(move |_| {
            let result = write();
            if result.is_err() {
                writing.stored_nothing();
            }
            result
        })
        .await
        .map_err(io)?
    {
        Err(e @ McpWriteError::NotFound(_)) => e,
        result => return result,
    };
    Err(McpSettingsRequest::default()
        .run(state, true, move |selected, provider, _| {
            mcp_overrides::classify_missing(
                missing,
                &selected.agent,
                Some(&selected.profile),
                &selected.cwd,
                provider.as_ref(),
            )
        })
        .await
        .map_err(|_| McpWriteError::Io(native_data::SettingsChanged.into()))?)
}

fn bad_json() -> axum::response::Response {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_body",
        "request body is not a valid MCP server definition",
    )
}

/// `POST /api/mcp/servers`: add an AoE-owned global server.
pub async fn create_mcp_server(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: JsonBody<CreateMcpServerBody>,
) -> impl IntoResponse {
    let Ok(Json(body)) = body else {
        return bad_json();
    };
    let name = body.name.clone();
    match run_write(&state, move || {
        mcp_overrides::create_global_server(&body.name, &body.input)
    })
    .await
    {
        Ok(server) => {
            tracing::info!(target: "http.api", %name, scope = "global", "mcp server created");
            (StatusCode::CREATED, Json(redacted_global(server))).into_response()
        }
        Err(e) => write_error(e),
    }
}

/// `PUT /api/mcp/servers/{name}`: replace an AoE-owned global server. Secret entries without a
/// value keep their stored value.
pub async fn edit_mcp_server(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(name): Path<String>,
    body: JsonBody<McpServerInput>,
) -> impl IntoResponse {
    let Ok(Json(input)) = body else {
        return bad_json();
    };
    let server = name.clone();
    match run_write(&state, move || {
        mcp_overrides::update_global_server(&name, &input)
    })
    .await
    {
        Ok(server_def) => {
            tracing::info!(target: "http.api", name = %server, scope = "global", "mcp server edited");
            Json(redacted_global(server_def)).into_response()
        }
        Err(e) => write_error(e),
    }
}

/// `DELETE /api/mcp/servers/{name}`: remove an AoE-owned global server.
pub async fn delete_mcp_server(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let server = name.clone();
    match run_write(&state, move || mcp_overrides::delete_global_server(&name)).await {
        Ok(()) => {
            tracing::info!(target: "http.api", name = %server, scope = "global", "mcp server removed");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => write_error(e),
    }
}

fn bad_body() -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": "invalid_body"})),
    )
        .into_response()
}

/// A bundle-owned name is refused with 403 and a taken global name with 409; a
/// half-applied promotion says so, and any other failure is an opaque 500.
fn refusal_or_internal(error: anyhow::Error) -> axum::response::Response {
    if let Some(mcp_state::ChoiceNotRecorded(name)) = error.downcast_ref() {
        tracing::warn!(target: "http.api", error = ?error, "mcp choice not recorded");
        return api_error_with_code_header(
            ApiErrorCode::McpChoiceNotRecorded,
            format!(
                "\"{name}\" may already be a global server, but AoE could not record your choice. Try again."
            ),
        );
    }
    match error.downcast::<McpWriteError>() {
        Ok(refused @ McpWriteError::ReadOnly(_)) => write_error(refused),
        Ok(McpWriteError::Exists(name)) => api_error_with_code_header(
            ApiErrorCode::McpServerExists,
            format!(
                "A global server named \"{name}\" already exists with different settings. Nothing was changed. Remove that global server first, then try again."
            ),
        ),
        _ => internal_error(),
    }
}

pub(super) fn internal_error() -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "internal"})),
    )
        .into_response()
}

pub(super) fn invalid_toggle_key(key: &str) -> axum::response::Response {
    api_error_with_code_header(
        ApiErrorCode::InvalidMcpToggleKey,
        format!(
            "\"{}\" is neither an MCP server name nor plugin:<plugin id>/<server name>",
            key.escape_debug()
        ),
    )
}

pub(super) fn project_not_found() -> axum::response::Response {
    api_error_with_code_header(
        ApiErrorCode::ProjectNotFound,
        "No project is registered at that path",
    )
}

fn session_not_found() -> axum::response::Response {
    api_error_with_code_header(ApiErrorCode::SessionNotFound, "Session not found")
}

pub(super) fn profile_not_found(name: &str) -> axum::response::Response {
    api_error_with_code_header(
        ApiErrorCode::ProfileNotFound,
        format!("Profile '{}' does not exist", name.escape_debug()),
    )
}

pub(super) fn require_listed_profile(name: &str) -> Result<(), axum::response::Response> {
    match crate::session::list_profiles() {
        Ok(known) if known.iter().any(|p| p == name) => Ok(()),
        Ok(_) => Err(profile_not_found(name)),
        Err(e) => {
            tracing::warn!(target: "http.api", error = %e, "listing profiles failed");
            Err(internal_error())
        }
    }
}

pub(super) fn registered_project(
    profile: Option<&str>,
    path: &str,
) -> Result<crate::session::Project, axum::response::Response> {
    let profile = crate::session::config::effective_profile(profile.unwrap_or_default());
    match crate::session::projects::find_by_canonical_path_strict(
        &profile,
        std::path::Path::new(path),
    ) {
        Ok(Some(project)) => Ok(project),
        Ok(None) => Err(project_not_found()),
        Err(e) => {
            tracing::warn!(target: "http.api", error = %e, "reading the project registry failed");
            Err(internal_error())
        }
    }
}

pub(super) fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

async fn toggle_scope(
    state: &AppState,
    query: McpToggleQuery,
) -> Result<ToggleScope, axum::response::Response> {
    if let Some(id) = query.session {
        let (
            profile,
            session_agent,
            project_path,
            launch_cwd,
            repo_config,
            session_toggles,
            sandbox_info,
            workspace_info,
            launch_dir,
        ) = {
            let instances = state.instances.read().await;
            let inst = instances
                .iter()
                .find(|i| i.id == id)
                .ok_or_else(session_not_found)?;
            (
                non_empty(inst.source_profile.clone()),
                inst.agent_name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| inst.tool.clone()),
                (!inst.scratch).then(|| std::path::PathBuf::from(inst.project_registry_path())),
                (!inst.scratch).then(|| std::path::PathBuf::from(&inst.project_path)),
                (!inst.scratch).then(|| inst.repo_config_path().to_path_buf()),
                inst.mcp_toggles.clone(),
                inst.sandbox_info.clone().filter(|info| info.enabled),
                inst.workspace_info.clone(),
                std::path::PathBuf::from(&inst.project_path),
            )
        };
        let agent = query.agent.unwrap_or(session_agent);
        return tokio::task::spawn_blocking(move || ToggleScope {
            toggles: mcp_toggle::load_toggle_layers(
                &session_toggles,
                profile.as_deref(),
                project_path.as_deref(),
            ),
            sandbox: sandbox_info.map(|info| {
                crate::acp::mcp_rewrite::McpSandbox::resolve(
                    &info,
                    &launch_dir,
                    workspace_info.as_ref(),
                    &id,
                    crate::acp::mcp_rewrite::RuntimeUse::Skip,
                )
            }),
            agent,
            profile,
            project_path,
            launch_cwd,
            repo_config,
            session_id: Some(id),
        })
        .await
        .map_err(|_| internal_error());
    }
    let explicit_profile = query.profile.is_some();
    let (requested_profile, project, agent) = (query.profile, query.project, query.agent);
    state
        .blocking_on_served_profile(move |served| {
            let profile = match (requested_profile, &project) {
                (Some(profile), _) => Some(profile),
                (None, Some(_)) => non_empty(served.to_string()),
                (None, None) => None,
            };
            if let Some(name) = profile.as_deref().filter(|_| explicit_profile) {
                require_listed_profile(name)?;
            }
            let project_path = project
                .map(|path| registered_project(profile.as_deref(), &path))
                .transpose()?
                .map(|project| std::path::PathBuf::from(project.path));
            let toggles = if profile.is_none() && project_path.is_none() {
                mcp_toggle::global_toggle_layers()
            } else {
                mcp_toggle::load_toggle_layers(
                    &McpToggles::new(),
                    profile.as_deref(),
                    project_path.as_deref(),
                )
            };
            Ok(ToggleScope {
                agent: resolve_agent(profile.as_deref().unwrap_or_default(), agent),
                toggles,
                profile,
                project_path,
                launch_cwd: None,
                repo_config: None,
                session_id: None,
                sandbox: None,
            })
        })
        .await
        .map_err(|_| internal_error())?
}

fn wire_layer(layer: ToggleLayer) -> McpToggleLayer {
    match layer {
        ToggleLayer::Session => McpToggleLayer::Session,
        ToggleLayer::Project => McpToggleLayer::Project,
        ToggleLayer::Profile => McpToggleLayer::Profile,
        ToggleLayer::Global => McpToggleLayer::Global,
        ToggleLayer::Default => McpToggleLayer::Default,
    }
}

fn wire_status(status: PluginListStatus) -> McpPluginListStatus {
    match status {
        PluginListStatus::Offered => McpPluginListStatus::Offered,
        PluginListStatus::NoAnswer => McpPluginListStatus::NoAnswer,
        PluginListStatus::NotRunning => McpPluginListStatus::NotRunning,
    }
}

fn wire_row(row: ToggleRow) -> McpToggleRow {
    McpToggleRow {
        key: row.key,
        builtin: row.kind == ToggleRowKind::Builtin,
        plugin_id: match row.kind {
            ToggleRowKind::Server | ToggleRowKind::Builtin => None,
            ToggleRowKind::PluginServer { plugin_id } => Some(plugin_id),
        },
        enabled: row.enabled,
        decided_by: wire_layer(row.decided_by),
        shadowed_by: row.shadowed_by.as_ref().map(McpProvenance::label),
        unknown: row.unknown,
        plugin_status: row.plugin_status.map(wire_status),
        loses_collision: row.loses_collision,
        inherited: row.inherited.map(|decision| McpToggleInherited {
            enabled: decision.enabled,
            decided_by: wire_layer(decision.decided_by),
        }),
        stored: row.stored.map(|decision| McpToggleInherited {
            enabled: decision.enabled,
            decided_by: wire_layer(decision.decided_by),
        }),
    }
}

pub async fn get_mcp_toggles(
    State(state): State<Arc<AppState>>,
    Query(query): Query<McpToggleQuery>,
) -> axum::response::Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let scope = match toggle_scope(&state, query).await {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let view = mcp_model::toggle_rows(scope).await;
    Json(McpToggleList {
        rows: view.rows.into_iter().map(wire_row).collect(),
        plugins: view
            .plugins
            .into_iter()
            .map(|plugin| McpPluginListing {
                plugin_id: plugin.plugin_id,
                status: wire_status(plugin.status),
            })
            .collect(),
        layers_unreadable: view.layers_unreadable,
    })
    .into_response()
}

fn set_toggle(toggles: &mut McpToggles, key: String, enabled: Option<bool>) {
    match enabled {
        Some(enabled) => {
            toggles.insert(key, enabled);
        }
        None => {
            toggles.remove(&key);
        }
    }
}

fn set_profile_toggle(
    overrides: &mut serde_json::Map<String, serde_json::Value>,
    key: String,
    enabled: Option<bool>,
) -> anyhow::Result<()> {
    let mcp = overrides
        .entry("mcp")
        .or_insert_with(|| serde_json::json!({}));
    let section = mcp
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("profile [mcp] override is not a table"))?;
    let mut toggles: McpToggles = match section.get("toggles") {
        Some(value) => serde_json::from_value(value.clone())?,
        None => McpToggles::new(),
    };
    set_toggle(&mut toggles, key, enabled);
    if toggles.is_empty() {
        section.remove("toggles");
    } else {
        section.insert("toggles".into(), serde_json::to_value(toggles)?);
    }
    if section.is_empty() {
        overrides.remove("mcp");
    }
    Ok(())
}

async fn write_profile_toggle(
    state: &AppState,
    profile: String,
    key: String,
    enabled: Option<bool>,
) -> axum::response::Response {
    let namespace = state.profile_namespace.clone().read_owned().await;
    let writing = state.acp_supervisor.mcp_write();
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let result = require_listed_profile(&profile).and_then(|()| {
            crate::session::update_profile_config(&profile, |config| {
                set_profile_toggle(&mut config.overrides, key, enabled)
            })
            .map_err(|e| {
                tracing::warn!(target: "http.api", %profile, error = %e, "profile MCP toggle write failed");
                internal_error()
            })
        });
        if result.is_err() {
            writing.stored_nothing();
        }
        result
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(response)) => response,
        Err(_) => internal_error(),
    }
}

async fn write_global_toggle(
    state: &AppState,
    key: String,
    enabled: Option<bool>,
) -> axum::response::Response {
    let writing = state.acp_supervisor.mcp_write();
    let result = tokio::task::spawn_blocking(move || {
        let result = crate::session::update_config(|config| {
            set_toggle(&mut config.mcp.toggles, key, enabled)
        });
        if result.is_err() {
            writing.stored_nothing();
        }
        result
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => {
            tracing::warn!(target: "http.api", error = %e, "global MCP toggle write failed");
            internal_error()
        }
        Err(_) => internal_error(),
    }
}

fn scope_required(field: &str) -> axum::response::Response {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_body",
        format!("this layer needs \"{field}\""),
    )
}

fn no_content(response: axum::response::Response) -> axum::response::Response {
    if !response.status().is_success() {
        return response;
    }
    let mut out = StatusCode::NO_CONTENT.into_response();
    for name in [
        crate::daemon::RUNTIME_EPOCH_HEADER,
        crate::daemon::RUNTIME_REVISION_HEADER,
    ] {
        if let Some(value) = response.headers().get(name) {
            out.headers_mut().insert(name, value.clone());
        }
    }
    out
}

pub async fn put_mcp_toggle(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(target): Path<McpToggleTarget>,
    body: JsonBody<McpToggleWrite>,
) -> axum::response::Response {
    let Ok(Json(body)) = body else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body is not a valid MCP toggle write",
        );
    };
    let McpToggleWrite {
        key,
        enabled,
        profile,
        project,
        session,
    } = body;
    if enabled.is_some() && !mcp_toggle::is_valid_key(&key) {
        return invalid_toggle_key(&key);
    }
    let logged_key = key.clone();
    let response = match target {
        McpToggleTarget::Global => write_global_toggle(&state, key, enabled).await,
        McpToggleTarget::Profile => {
            let Some(profile) = profile else {
                return scope_required("profile");
            };
            write_profile_toggle(&state, profile, key, enabled).await
        }
        McpToggleTarget::Project => {
            let Some(path) = project else {
                return scope_required("project");
            };
            if let Some(name) = profile.clone() {
                let listed = tokio::task::spawn_blocking(move || require_listed_profile(&name))
                    .await
                    .unwrap_or_else(|_| Err(internal_error()));
                if let Err(response) = listed {
                    return response;
                }
            }
            let profile = profile.unwrap_or_else(|| state.served_profile().clone());
            super::projects::set_mcp_toggle(state.clone(), profile, path, key, enabled).await
        }
        McpToggleTarget::Session => {
            let Some(id) = session else {
                return scope_required("session");
            };
            super::sessions::set_session_mcp_toggle(&state, id, key, enabled).await
        }
    };
    if response.status().is_success() {
        tracing::info!(target: "http.api", key = %logged_key, layer = target.as_str(), ?enabled, "mcp toggle written");
    }
    no_content(response)
}

#[cfg(test)]
mod tests {
    use super::{native_data, ApiErrorCode, Duration};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::session::projects::{self, Project, ProjectScope};
    use crate::session::{Instance, ProjectOverrides};

    struct Reply {
        status: StatusCode,
        code: Option<String>,
        body: Value,
    }

    fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            crate::server::peer::ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
        ));
        request
    }

    async fn call(app: &axum::Router, method: Method, uri: &str, body: Value) -> Reply {
        let response = app
            .clone()
            .oneshot(request(method, uri, body))
            .await
            .unwrap();
        let status = response.status();
        let code = response
            .headers()
            .get(crate::daemon::ERROR_CODE_HEADER)
            .map(|code| code.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        Reply {
            status,
            code,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }

    async fn put(app: &axum::Router, layer: &str, body: Value) -> Reply {
        call(app, Method::PUT, &format!("/api/mcp/toggles/{layer}"), body).await
    }

    async fn row(app: &axum::Router, query: &str, key: &str) -> Value {
        let reply = call(
            app,
            Method::GET,
            &format!("/api/mcp/toggles{query}"),
            Value::Null,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["key"] == key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn decision(row: &Value) -> (bool, &str) {
        (
            row["enabled"].as_bool().unwrap(),
            row["decided_by"].as_str().unwrap(),
        )
    }

    struct Fixture {
        app: axum::Router,
        state: std::sync::Arc<super::AppState>,
        session: String,
        repo: std::path::PathBuf,
        _guard: crate::session::test_support::AppDirGuard,
    }

    async fn fixture() -> Fixture {
        let guard = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        crate::tmux::tool_retirement::initialize(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("mcp.json"),
            r#"{ "mcpServers": {
                "docs": { "command": "d" },
                "hall": { "type": "http", "url": "https://hall", "_aoe": { "managed_by": "cityhall" } }
            } }"#,
        )
        .unwrap();
        crate::session::create_profile("work").unwrap();
        let repo = guard.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        projects::add(
            "default",
            ProjectScope::Global,
            Project::new("demo", repo.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        let row = Instance::new("toggled", &repo.to_string_lossy());
        let session = row.id.clone();
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        Fixture {
            app: crate::server::test_support::build_router_for_test(state.clone()),
            state,
            session,
            repo,
            _guard: guard,
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resolve_refuses_a_conflict_shown_for_another_store() {
        let f = fixture().await;
        let [a, b] = ["a", "b"].map(|dir| f._guard.path().join(dir));
        // Serve `dir` and give it the same conflict, so only the store differs.
        let conflict = async |dir: &std::path::Path| {
            std::fs::create_dir_all(dir).unwrap();
            let mut view = Value::Null;
            for command in ["old", "new"] {
                let native = json!({"mcpServers": {"fs": {"command": command}}});
                std::fs::write(dir.join(".claude.json"), native.to_string()).unwrap();
                let uri = "/api/mcp/servers?agent=claude";
                view = call(&f.app, Method::GET, uri, Value::Null).await.body;
            }
            json!({"agent": "claude", "winner": "aoe", "store": view["nativeStore"],
                "fingerprint": view["conflicts"][0]["fingerprint"]})
        };
        let _a = crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", a.clone())]);
        let shown_a = conflict(&a).await;
        let _b = crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", b.clone())]);
        let shown_b = conflict(&b).await;
        assert_eq!(shown_a["fingerprint"], shown_b["fingerprint"]);
        let app_dir = crate::session::get_app_dir().unwrap();
        let stored = || {
            ["mcp_state.json", "mcp.json"]
                .map(|file| std::fs::read_to_string(app_dir.join(file)).unwrap_or_default())
        };
        let before = stored();

        let uri = "/api/mcp/servers/fs/resolve";
        let reply = call(&f.app, Method::POST, uri, shown_a).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert_eq!(stored(), before);
        let reply = call(&f.app, Method::POST, uri, shown_b).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

        // "aoe" promoted `fs` to global, which now supplies the name.
        let native = json!({"mcpServers": {"fs": {"command": "newer"}}});
        std::fs::write(b.join(".claude.json"), native.to_string()).unwrap();
        let uri = "/api/mcp/servers?agent=claude";
        let view = call(&f.app, Method::GET, uri, Value::Null).await.body;
        assert_eq!(view["conflicts"][0]["shadowedBy"], "global", "{view}");
        assert_eq!(view["conflicts"][0]["globalEntry"], "differs", "{view}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn keep_and_drop_refuse_a_store_that_is_not_served() {
        let f = fixture().await;
        let [a, b] = ["a", "b"].map(|dir| f._guard.path().join(dir));
        let serve = |dir: &std::path::PathBuf| {
            crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", dir.clone())])
        };
        std::fs::create_dir_all(&a).unwrap();
        let _a = serve(&a);
        let mut view = Value::Null;
        for native in [r#"{"k":{"command":"c"},"d":{"command":"c"}}"#, "{}"] {
            let native = format!(r#"{{"mcpServers":{native}}}"#);
            std::fs::write(a.join(".claude.json"), native).unwrap();
            let uri = "/api/mcp/servers?agent=claude";
            view = call(&f.app, Method::GET, uri, Value::Null).await.body;
        }
        let body = json!({"agent": "claude", "store": view["nativeStore"]});
        let app_dir = crate::session::get_app_dir().unwrap();
        let stored = || {
            ["mcp_state.json", "mcp.json"]
                .map(|file| std::fs::read_to_string(app_dir.join(file)).unwrap_or_default())
        };
        // Neither action applies to a store that is not served, broken or not.
        std::fs::create_dir_all(&b).unwrap();
        for dir in [&a, &b] {
            std::fs::write(dir.join(".claude.json"), "{").unwrap();
        }
        let before = stored();
        let uris = ["/api/mcp/servers/k/keep", "/api/mcp/servers/d/drop"];
        {
            let _b = serve(&b);
            for uri in uris {
                let reply = call(&f.app, Method::POST, uri, body.clone()).await;
                assert_eq!(reply.status, StatusCode::CONFLICT, "{uri}: {}", reply.body);
                assert_eq!(stored(), before, "{uri}");
            }
        }
        // A broken native file can't say whether `k` was added back, so Keep refuses. Drop
        // promotes nothing and still applies.
        let reply = call(&f.app, Method::POST, uris[0], body.clone()).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert_eq!(stored(), before);
        let reply = call(&f.app, Method::POST, uris[1], body.clone()).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn keep_refuses_a_server_added_back_since_the_list_was_shown() {
        let f = fixture().await;
        let dir = f._guard.path().join("a");
        std::fs::create_dir_all(&dir).unwrap();
        let _serve =
            crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", dir.clone())]);
        let mut view = Value::Null;
        for native in [r#"{"fs":{"command":"old"}}"#, "{}"] {
            let native = format!(r#"{{"mcpServers":{native}}}"#);
            std::fs::write(dir.join(".claude.json"), native).unwrap();
            let uri = "/api/mcp/servers?agent=claude";
            view = call(&f.app, Method::GET, uri, Value::Null).await.body;
        }
        let body = json!({"agent": "claude", "store": view["nativeStore"]});
        let app_dir = crate::session::get_app_dir().unwrap();
        let stored = || {
            ["mcp_state.json", "mcp.json"]
                .map(|file| std::fs::read_to_string(app_dir.join(file)).unwrap_or_default())
        };
        let before = stored();

        // Added back as a valid entry, then as a malformed one the read skips.
        let uri = "/api/mcp/servers/fs/keep";
        for entry in [r#"{"command":"new"}"#, "{}"] {
            let native = format!(r#"{{"mcpServers":{{"fs":{entry}}}}}"#);
            std::fs::write(dir.join(".claude.json"), native).unwrap();
            let reply = call(&f.app, Method::POST, uri, body.clone()).await;
            assert_eq!(
                reply.status,
                StatusCode::CONFLICT,
                "{entry}: {}",
                reply.body
            );
            assert_eq!(stored(), before, "{entry}");
        }

        // Removed again, the same Keep from the same list applies.
        std::fs::write(dir.join(".claude.json"), r#"{"mcpServers":{}}"#).unwrap();
        let reply = call(&f.app, Method::POST, uri, body).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }

    const NATIVE_SERVERS: &str = "/api/mcp/servers?agent=claude";

    fn configure_claude_store(path: &std::path::Path) {
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_config_dir
                .insert("claude".into(), path.to_str().unwrap().into());
        })
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_settings_does_not_probe_the_stalled_default_for_a_configured_store() {
        use crate::plugin::native_data::test_support::{on_default_store_identity, FakeProvider};
        let f = fixture().await;
        let home = f._guard.path().canonicalize().unwrap();
        let _env = crate::session::test_support::isolate_home(&home);
        let configured = home.join("configured");
        std::fs::create_dir(&configured).unwrap();
        configure_claude_store(&configured);
        let (provider, _slot, _registry) = FakeProvider::install();
        provider.answer(Some(
            json!({"servers": {"configured-only": {"command": "configured"}}}),
        ));
        let (entered, observed) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let _gate = on_default_store_identity(&home.join(".claude"), move || {
            _ = entered.send(());
            _ = held.recv_timeout(std::time::Duration::from_secs(8));
        });
        let reply = call(&f.app, Method::GET, NATIVE_SERVERS, Value::Null).await;
        let probed_default = observed.try_recv().is_ok();
        drop(release);
        assert!(
            !probed_default,
            "configured MCP Settings entered the stalled default lookup"
        );
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(reply.body["effective"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "configured-only"));
        assert_eq!(
            provider.params.lock().unwrap()[0]["store"],
            json!({"dir": configured, "exported": true})
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_settings_refuses_stale_selection_during_either_lookup() {
        use crate::plugin::native_data::test_support::{on_next_store_resolution, FakeProvider};
        use std::time::Duration;
        let f = fixture().await;
        let home = f._guard.path().canonicalize().unwrap();
        let _env = crate::session::test_support::isolate_home(&home);
        let (provider, _slot, _registry) = FakeProvider::install();
        provider.answer(Some(
            json!({"servers": {"stale-only": {"command": "stale"}}}),
        ));
        for recheck in [false, true] {
            configure_claude_store(&home.join("initial"));
            provider.params.lock().unwrap().clear();
            let (entered, observed) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            let pause = move || {
                _ = entered.send(());
                _ = held.recv_timeout(Duration::from_secs(8));
            };
            if recheck {
                on_next_store_resolution(move || on_next_store_resolution(pause));
            } else {
                on_next_store_resolution(pause);
            }
            let app = f.app.clone();
            let listing = tokio::spawn(async move {
                call(
                    &app,
                    Method::GET,
                    "/api/mcp/servers?agent=claude&profile=work",
                    Value::Null,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), observed)
                .await
                .unwrap()
                .unwrap();
            let namespace =
                tokio::time::timeout(Duration::from_secs(1), f.state.profile_namespace.write())
                    .await
                    .expect("profile writer must enter while MCP Settings is resolving");
            if recheck {
                let root = crate::session::get_profile_dir_path("work").unwrap();
                std::fs::rename(&root, root.with_extension("old")).unwrap();
                std::fs::create_dir(&root).unwrap();
            } else {
                configure_claude_store(&home.join("moved"));
            }
            drop(namespace);
            release.send(()).unwrap();
            let reply = listing.await.unwrap();
            assert_eq!(
                reply.status,
                StatusCode::CONFLICT,
                "{recheck}: {}",
                reply.body
            );
            assert_eq!(provider.params.lock().unwrap().len(), usize::from(recheck));
            assert!(!crate::session::get_app_dir()
                .unwrap()
                .join("mcp_state.json")
                .exists());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_settings_times_out_without_consuming_the_stalled_result() {
        use crate::plugin::native_data::test_support::{on_next_store_resolution, FakeProvider};
        use std::time::Duration;
        let f = fixture().await;
        let (provider, _slot, _registry) = FakeProvider::install();
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        on_next_store_resolution(move || {
            _ = entered.send(());
            _ = held.recv_timeout(Duration::from_secs(8));
        });
        let app = f.app.clone();
        let listing =
            tokio::spawn(async move { call(&app, Method::GET, NATIVE_SERVERS, Value::Null).await });
        tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(4), listing)
            .await
            .expect("MCP Settings must answer before the filesystem lookup finishes")
            .unwrap();
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body["error"], "resolve_failed");
        assert!(provider.params.lock().unwrap().is_empty());
        release.send(()).unwrap();
    }

    fn start_login_with_paused_lookup(
        app: axum::Router,
        recheck: bool,
    ) -> (
        tokio::task::JoinHandle<Reply>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        use native_data::test_support::on_next_store_resolution;
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let pause = move || {
            _ = entered.send(());
            _ = held.recv_timeout(Duration::from_secs(8));
        };
        if recheck {
            on_next_store_resolution(move || on_next_store_resolution(pause));
        } else {
            on_next_store_resolution(pause);
        }
        let login = tokio::spawn(async move {
            call(
                &app,
                Method::POST,
                "/api/mcp/auth/start",
                json!({"agent": "claude", "profile": "work", "server": "native-only"}),
            )
            .await
        });
        (login, observed, release)
    }

    async fn login_lookup_allows_profile_rename(recheck: bool) {
        let f = fixture().await;
        let home = f._guard.path().canonicalize().unwrap();
        let _env = crate::session::test_support::isolate_home(&home);
        configure_claude_store(&home.join("configured"));
        let (provider, _slot, _registry) = native_data::test_support::FakeProvider::install();
        provider.answer(Some(
            json!({"servers": {"native-only": {"command": "native"}}}),
        ));
        let (login, observed, release) = start_login_with_paused_lookup(f.app.clone(), recheck);
        tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        let renamed = tokio::time::timeout(
            Duration::from_secs(1),
            call(
                &f.app,
                Method::PATCH,
                "/api/profiles/work/rename",
                json!({"new_name": "moved"}),
            ),
        )
        .await
        .expect("Profile rename must finish before the native lookup is released");
        assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
        release.send(()).unwrap();
        let reply = login.await.unwrap();
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
        assert_eq!(
            reply.code.as_deref(),
            Some(ApiErrorCode::ProfileNotFound.as_str())
        );
        assert_eq!(provider.params.lock().unwrap().len(), usize::from(recheck));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_login_allows_profile_rename_during_initial_lookup() {
        login_lookup_allows_profile_rename(false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_login_allows_profile_rename_during_follow_up_lookup() {
        login_lookup_allows_profile_rename(true).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mcp_login_times_out_before_dispatch_when_store_is_stalled() {
        let f = fixture().await;
        let (provider, _slot, _registry) = native_data::test_support::FakeProvider::install();
        let (login, observed, release) = start_login_with_paused_lookup(f.app.clone(), false);
        tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(4), login)
            .await
            .expect("MCP sign-in must answer before the filesystem lookup finishes")
            .unwrap();
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body["error"], "resolve_failed");
        assert!(provider.params.lock().unwrap().is_empty());
        release.send(()).unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn drift_actions_work_on_the_servers_a_plugin_listed() {
        let f = fixture().await;
        let dir = f._guard.path().join("store");
        std::fs::create_dir_all(&dir).unwrap();
        let native = r#"{"mcpServers":{"decoy":{"command":"d"}}}"#;
        std::fs::write(dir.join(".claude.json"), native).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", dir)]);
        let (provider, _slot, _registry) =
            crate::plugin::native_data::test_support::FakeProvider::install();
        let list = async |servers: Value| {
            provider.answer(Some(json!({ "servers": servers })));
            let uri = "/api/mcp/servers?agent=claude";
            call(&f.app, Method::GET, uri, Value::Null).await.body
        };
        let (old, new) = (json!({"command": "old"}), json!({"command": "new"}));
        list(json!({"fs": old, "k": old, "d": old})).await;
        let view = list(json!({"fs": new})).await;
        assert_eq!(view["keptOnRemoval"].as_array().unwrap().len(), 2, "{view}");

        let body = json!({"agent": "claude", "winner": "native", "store": view["nativeStore"],
            "fingerprint": view["conflicts"][0]["fingerprint"]});
        // Added back in the plugin's list, or unknown because the plugin fails.
        for reply in [Some(json!({"servers": {"fs": new, "k": new}})), None] {
            provider.answer(reply);
            let uri = "/api/mcp/servers/k/keep";
            let reply = call(&f.app, Method::POST, uri, body.clone()).await;
            assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        }
        provider.answer(Some(json!({"servers": {"fs": new}})));
        for action in ["fs/resolve", "k/keep", "d/drop"] {
            let uri = format!("/api/mcp/servers/{action}");
            let reply = call(&f.app, Method::POST, &uri, body.clone()).await;
            assert_eq!(reply.status, StatusCode::OK, "{action}: {}", reply.body);
        }
        let view = list(json!({"fs": new})).await;
        assert_eq!(view["conflicts"], json!([]), "{view}");
        assert_eq!(view["keptOnRemoval"], json!([]), "{view}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_session_override_beats_the_global_default_for_that_session_only() {
        let f = fixture().await;
        let session = format!("?session={}", f.session);
        f.state.acp_supervisor.take_mcp_changed();

        let reply = put(&f.app, "global", json!({"key": "docs", "enabled": false})).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        assert!(f.state.acp_supervisor.take_mcp_changed());
        assert_eq!(decision(&row(&f.app, "", "docs").await), (false, "global"));
        assert_eq!(
            decision(&row(&f.app, &session, "docs").await),
            (false, "global")
        );
        assert!(row(&f.app, &session, "docs")
            .await
            .get("inherited")
            .is_none());

        let body = json!({"key": "docs", "enabled": true, "session": f.session});
        let reply = put(&f.app, "session", body).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        let overridden = row(&f.app, &session, "docs").await;
        assert_eq!(decision(&overridden), (true, "session"));
        assert_eq!(
            overridden["inherited"],
            json!({"enabled": false, "decided_by": "global"})
        );
        let global = row(&f.app, "", "docs").await;
        assert_eq!(decision(&global), (false, "global"));
        assert!(global.get("inherited").is_none());
        let stored = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(stored[0].mcp_toggles, [("docs".to_string(), true)].into());
        let mirrored = f.state.instances.read().await[0].mcp_toggles.clone();
        assert_eq!(mirrored, [("docs".to_string(), true)].into());

        let body = json!({"key": "docs", "enabled": null, "session": f.session});
        assert_eq!(
            put(&f.app, "session", body).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            decision(&row(&f.app, &session, "docs").await),
            (false, "global")
        );
        let stored = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert!(stored[0].mcp_toggles.is_empty());

        let reset = json!({"key": "docs", "enabled": null});
        assert_eq!(
            put(&f.app, "global", reset).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(decision(&row(&f.app, "", "docs").await), (true, "default"));
        assert!(crate::session::Config::load()
            .unwrap()
            .mcp
            .toggles
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn profile_and_project_writes_land_in_their_own_layer() {
        let f = fixture().await;
        let repo = f.repo.to_string_lossy().to_string();

        let body = json!({"key": "docs", "enabled": false, "profile": "work"});
        let reply = put(&f.app, "profile", body).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        let in_profile = row(&f.app, "?profile=work", "docs").await;
        assert_eq!(decision(&in_profile), (false, "profile"));
        assert_eq!(
            in_profile["inherited"],
            json!({"enabled": true, "decided_by": "default"})
        );
        assert_eq!(decision(&row(&f.app, "", "docs").await), (true, "default"));

        let body = json!({"key": "hall", "enabled": false, "project": repo, "profile": "default"});
        let reply = put(&f.app, "project", body).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        let query = format!("?project={repo}&profile=default");
        let in_project = row(&f.app, &query, "hall").await;
        assert_eq!(decision(&in_project), (false, "project"));
        assert_eq!(
            in_project["inherited"],
            json!({"enabled": true, "decided_by": "default"})
        );
        let stored = projects::find_by_canonical_path("default", &f.repo).unwrap();
        assert_eq!(
            stored.overrides,
            ProjectOverrides {
                mcp_toggles: [("hall".to_string(), false)].into(),
                ..Default::default()
            }
        );

        let body = json!({"key": "docs", "enabled": null, "profile": "work"});
        assert_eq!(
            put(&f.app, "profile", body).await.status,
            StatusCode::NO_CONTENT
        );
        let profile = crate::session::load_profile_config("work").unwrap();
        assert!(!profile.overrides.contains_key("mcp"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_key_matching_no_server_is_kept_and_listed_as_unknown() {
        let f = fixture().await;
        let reply = put(&f.app, "global", json!({"key": "ghost", "enabled": false})).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);

        let ghost = row(&f.app, "", "ghost").await;
        assert_eq!(ghost["unknown"], true);
        assert_eq!(decision(&ghost), (false, "global"));
        assert_eq!(row(&f.app, "", "docs").await["unknown"], false);

        let reply = put(
            &f.app,
            "global",
            json!({"key": "Team Docs", "enabled": false}),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        assert_eq!(
            decision(&row(&f.app, "", "Team Docs").await),
            (false, "global")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_browser_session_without_elevation_cannot_write_a_toggle() {
        use base64::Engine;

        let _guard = crate::session::test_support::isolate_app_dir();
        let binding = [0xAB; 32];
        let login = std::sync::Arc::new(crate::server::login::LoginManager::new(Some("pw")));
        let session = login
            .create_session(&binding, "203.0.113.7", "test-agent")
            .await;
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".to_string()],
            Vec::new(),
            None,
            |state| state.login_manager = login,
        );
        let mut request = Request::builder()
            .method(Method::PUT)
            .uri("/api/mcp/toggles/global")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("cookie", format!("aoe_session={session}"))
            .header(
                "x-aoe-device-binding",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding),
            )
            .body(Body::from(
                json!({"key": "docs", "enabled": false}).to_string(),
            ))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
        ));

        let response = crate::server::test_support::build_router_for_test(state)
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response
                .headers()
                .get(crate::daemon::ERROR_CODE_HEADER)
                .map(|code| code.to_str().unwrap()),
            Some("elevation_required")
        );
        assert!(crate::session::Config::load()
            .unwrap()
            .mcp
            .toggles
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refusals_name_their_error_code() {
        let f = fixture().await;
        let cases = [
            (
                "session",
                json!({"key": "docs", "enabled": false, "session": "missing"}),
                StatusCode::NOT_FOUND,
                Some("session_not_found"),
            ),
            (
                "project",
                json!({"key": "docs", "enabled": false, "project": "/nowhere"}),
                StatusCode::NOT_FOUND,
                Some("project_not_found"),
            ),
            (
                "profile",
                json!({"key": "docs", "enabled": false, "profile": "nope"}),
                StatusCode::NOT_FOUND,
                Some("profile_not_found"),
            ),
            (
                "project",
                json!({"key": "docs", "enabled": false, "project": "/nowhere", "profile": "../x"}),
                StatusCode::NOT_FOUND,
                Some("profile_not_found"),
            ),
            (
                "global",
                json!({"key": "bad\nkey", "enabled": false}),
                StatusCode::BAD_REQUEST,
                Some("invalid_mcp_toggle_key"),
            ),
            (
                "global",
                json!({"key": "docs"}),
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "global",
                json!({"key": "plugin:Acme/docs", "enabled": false}),
                StatusCode::BAD_REQUEST,
                Some("invalid_mcp_toggle_key"),
            ),
            (
                "session",
                json!({"key": "docs", "enabled": false}),
                StatusCode::BAD_REQUEST,
                None,
            ),
        ];
        for (layer, body, status, code) in cases {
            let reply = put(&f.app, layer, body.clone()).await;
            assert_eq!(
                (reply.status, reply.code.as_deref()),
                (status, code),
                "{layer} {body}"
            );
        }
        for (query, code) in [
            ("?session=missing", "session_not_found"),
            ("?project=/nowhere", "project_not_found"),
            ("?profile=nope", "profile_not_found"),
            ("?project=/nowhere&profile=..%2Fx", "profile_not_found"),
        ] {
            let reply = call(
                &f.app,
                Method::GET,
                &format!("/api/mcp/toggles{query}"),
                Value::Null,
            )
            .await;
            assert_eq!(
                (reply.status, reply.code.as_deref()),
                (StatusCode::NOT_FOUND, Some(code)),
                "{query}"
            );
        }
        assert!(crate::session::Config::load()
            .unwrap()
            .mcp
            .toggles
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_read_only_daemon_refuses_toggle_writes() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.read_only = true
            });
        let app = crate::server::test_support::build_router_for_test(state);

        let reply = put(&app, "global", json!({"key": "docs", "enabled": false})).await;

        assert_eq!(
            (reply.status, reply.code.as_deref()),
            (StatusCode::FORBIDDEN, Some("read_only"))
        );
        assert!(crate::session::Config::load()
            .unwrap()
            .mcp
            .toggles
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_write_whose_client_disconnects_still_signals() {
        use crate::server::state::{ServedProfilePause, SERVED_PROFILE_PAUSE};

        let f = fixture().await;
        f.state.acp_supervisor.take_mcp_changed();
        let stale =
            json!({"agent": "claude", "store": "x", "winner": "aoe", "fingerprint": "gone"});
        let rejected = call(&f.app, Method::POST, "/api/mcp/servers/x/resolve", stale).await;
        assert_eq!(rejected.status, StatusCode::CONFLICT);
        assert!(!f.state.acp_supervisor.take_mcp_changed());
        let (stops_tx, mut stops) = tokio::sync::mpsc::unbounded_channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *SERVED_PROFILE_PAUSE.lock().unwrap() = Some(ServedProfilePause {
            profile: f.state.served_profile().to_string(),
            stops: stops_tx,
            resume: paused,
        });
        f.state.acp_supervisor.take_mcp_changed();
        let body = json!({"name": "late", "transport": "stdio", "command": "l"});
        let write = request(Method::POST, "/api/mcp/servers", body);
        let client = tokio::spawn(f.app.clone().oneshot(write));
        let started = tokio::time::timeout(std::time::Duration::from_secs(30), stops.recv());
        started.await.expect("the write never started").unwrap();
        client.abort();
        assert!(client.await.unwrap_err().is_cancelled());
        assert!(!f.state.acp_supervisor.take_mcp_changed());
        drop(resume);
        f.state.runtime.work.drain().await;
        assert!(f.state.acp_supervisor.take_mcp_changed());
    }
}
