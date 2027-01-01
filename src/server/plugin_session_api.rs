//! Async worker RPC handlers for the session-driving plugin API (#2897):
//! `acp.capabilities.get`, `sessions.create`, `sessions.turn.send`.
//!
//! These run on the async runtime (unlike the synchronous
//! [`crate::plugin::host_api::dispatch`]) because they call into the shared
//! `SessionService`. Authorization layers, in order: capability grants
//! (connection context, never payload), host-side approval classification
//! (`session.unattended` for unattended modes), automation policy limits,
//! and the service's own invariants (repo trust fail-closed, plugin
//! ownership on turn delivery, idempotency).

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use aoe_plugin_api::acp::{
    AcpAgentCapability, AcpCapabilitiesResponse, AcpModeCapability, AcpModelCapability,
    AcpThinkingCapability, ApprovalClass, CatalogStatus,
};
use aoe_plugin_api::session::{
    LastTurnRequest, LastTurnResponse, MessageDisposition, MessageSendRequest, MessageSendResponse,
    ReachCheckRequest, ReachCheckResponse, SessionsCreateRequest, SessionsCreateResponse,
    TranscriptAppendRequest, TranscriptAppendResponse, TranscriptEntry, TurnSendRequest,
};

use super::mcp::reach::reach_for;
use crate::acp::control_cache::ControlStateCache;
use crate::acp::event_store::ControlKnowledge;
use crate::acp::option_catalog::{AgentOptionEntry, OptionCatalog};
use crate::acp::state::{ConfigOptionCategory, Event, ToolCall};
use crate::plugin::automation_policy::{
    classify_mode, session_mode, AutomationPolicy, ModeDecision, MAX_ACTIVE_PLUGIN_SESSIONS,
};
use crate::plugin::host_api::{
    plugin_api_version, DispatchError, PluginRpcContext, CAP_SESSION_READ,
};
use crate::plugin::message_keys::delivery_timeout;
use crate::plugin::protocol::codes;
use crate::plugin::session_rpc::{
    SessionRpc, CAP_ACP_CAPABILITIES_PROBE, CAP_ACP_CAPABILITIES_READ, CAP_SESSION_CREATE,
    CAP_SESSION_MESSAGE, CAP_SESSION_PROMPT, CAP_SESSION_TRANSCRIPT_PROVIDE,
    CAP_SESSION_TRANSCRIPT_READ,
};
use crate::server::api::sessions::{send_terminal_message, SendKeysError, SendPane};
use crate::server::session_service::{
    CreateIdempotencyProbe, IdempotencyConflict, PromptTouch, SendTurnError, SendTurnRequest,
    SessionCaller, SessionService,
};
use crate::server::session_spawn::StructuredSessionSpec;

/// Upper bound on `extra_project_paths` per create, so one plugin call cannot
/// trigger an unbounded chain of blocking `canonicalize` calls.
const MAX_EXTRA_PROJECT_PATHS: usize = 16;

pub(crate) const CAP_SESSION_UNATTENDED: &str = "session.unattended";

/// Bounds on one appended turn, so a plugin cannot fill the log in a single call. A tool
/// entry emits two events and every call ends the turn with one more, so the entry cap keeps
/// one call's frames under the channel every streaming Client drains.
const MAX_TRANSCRIPT_ENTRIES: usize = (crate::server::state::ACP_CHANNEL_CAPACITY - 1) / 2;
const MAX_TRANSCRIPT_TEXT_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPT_ARGS_BYTES: usize = 16 * 1024;
/// Total entry bytes one call may carry, so the per-entry caps cannot add up to a huge write.
const MAX_TRANSCRIPT_CALL_BYTES: usize = 1024 * 1024;

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Most agent text `sessions.last_turn.get` returns; the end of the turn is kept.
const MAX_LAST_TURN_BYTES: usize = 32 * 1024;
/// Whole-call bound for `sessions.message.send`: the structured worker wait plus a terminal
/// resume and its pane-ready wait.
const MESSAGE_DEADLINE: std::time::Duration =
    crate::acp::supervisor::WORKER_READY_TIMEOUT.saturating_add(std::time::Duration::from_secs(15));

/// Everything the session RPCs need, injected into the plugin host at
/// construction (before any worker launches).
pub struct SessionRpcDeps {
    pub session_service: Arc<SessionService>,
    pub policy: Arc<AutomationPolicy>,
    pub message_keys: Arc<crate::plugin::message_keys::MessageKeys>,
    /// The serving profile new sessions are created under.
    pub profile: String,
    /// Terminal keystroke injection is closed in CityHall mode, so plugins may not reach it either.
    pub cityhall_mode: bool,
    /// Live ACP frame channel, so a turn this module commits reaches a Client that is already
    /// streaming the session rather than only one that reconnects.
    pub acp_events_tx: tokio::sync::broadcast::Sender<crate::acp::protocol::AcpBroadcastFrame>,
}

async fn clear_revival_pending(session_service: &SessionService, id: &str) {
    let mut instances = session_service.instances.write().await;
    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
        inst.plugin_revival_pending = false;
    }
}

fn resume_admission_refused(status: axum::http::StatusCode) -> DispatchError {
    DispatchError::with_kind(
        if status.is_server_error() { codes::SERVICE_UNAVAILABLE } else { codes::FAILED_PRECONDITION },
        "worker_not_ready",
        "The structured session resume was refused or could not be confirmed; check its current state before retrying",
    )
}

impl SessionRpc for SessionRpcDeps {
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a PluginRpcContext,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, DispatchError>> {
        Box::pin(async move { dispatch(&self, ctx, method, params).await })
    }

    fn start_errors(&self) -> Arc<ControlStateCache> {
        Arc::clone(&self.session_service.acp_control_cache)
    }

    fn worker_stopped<'a>(&'a self, plugin_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut instances = self.session_service.instances.write().await;
            for inst in instances.iter_mut() {
                if inst.created_by_plugin.as_deref() == Some(plugin_id) {
                    inst.plugin_revival_pending = false;
                }
            }
        })
    }

    fn ask_user(&self) -> &dyn crate::plugin::ask_user::AskUser {
        self.session_service.as_ref()
    }
}

async fn dispatch(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    method: &str,
    params: &Value,
) -> Result<Value, DispatchError> {
    match method {
        "acp.capabilities.get" => {
            ctx.require(CAP_ACP_CAPABILITIES_READ)?;
            capabilities_get(&deps.profile).await
        }
        "acp.capabilities.probe" => {
            ctx.require(CAP_ACP_CAPABILITIES_PROBE)?;
            capabilities_probe(&deps.profile, params).await
        }
        "sessions.reach.check" => {
            ctx.require(CAP_SESSION_READ)?;
            if plugin_api_version(ctx) < REACH_CHECK_API_VERSION {
                return Err(DispatchError::method_not_found(method));
            }
            sessions_reach_check(deps, params).await
        }
        "sessions.status.list" => {
            ctx.require(CAP_SESSION_READ)?;
            if plugin_api_version(ctx) < STATUS_LIST_API_VERSION {
                return Err(DispatchError::method_not_found(method));
            }
            sessions_status_list(deps).await
        }
        "sessions.create" => {
            ctx.require(CAP_SESSION_CREATE)?;
            sessions_create(deps, ctx, params).await
        }
        "sessions.turn.send" => {
            ctx.require(CAP_SESSION_PROMPT)?;
            sessions_turn_send(deps, ctx, params).await
        }
        "sessions.message.send" => {
            ctx.require(CAP_SESSION_MESSAGE)?;
            sessions_message_send(deps, ctx, params).await
        }
        "sessions.last_turn.get" => {
            ctx.require(CAP_SESSION_TRANSCRIPT_READ)?;
            sessions_last_turn_get(deps, ctx, params).await
        }
        "sessions.transcript.append" => {
            ctx.require(CAP_SESSION_TRANSCRIPT_PROVIDE)?;
            sessions_transcript_append(deps, ctx, params).await
        }
        other => Err(DispatchError::internal(format!(
            "session_api routed unknown method {other:?}"
        ))),
    }
}

const REACH_CHECK_API_VERSION: u32 = 75;

const MAX_REACH_TARGETS: usize = 50;

async fn sessions_reach_check(
    deps: &Arc<SessionRpcDeps>,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: ReachCheckRequest = serde_json::from_value(params.clone())
        .map_err(|e| DispatchError::invalid_params(format!("sessions.reach.check params: {e}")))?;
    if !(1..=MAX_REACH_TARGETS).contains(&req.target_session_ids.len()) {
        return Err(DispatchError::invalid_params(format!(
            "\"target_session_ids\" takes 1 to {MAX_REACH_TARGETS} ids"
        )));
    }
    let home = crate::session::config::effective_profile(&deps.profile);
    let rows = &deps.session_service.instances;
    let reach = reach_for(rows, &req.session_id).await;
    let rows = rows.read().await;
    let at_home = |id: &str| rows.iter().any(|i| i.id == id && i.source_profile == home);
    let mut reachable = req.target_session_ids;
    reachable.retain(|id| at_home(&req.session_id) && at_home(id) && reach.reaches(&rows, id));
    serde_json::to_value(ReachCheckResponse { reachable })
        .map_err(|e| DispatchError::internal(format!("reach response encode failed: {e}")))
}

const STATUS_LIST_API_VERSION: u32 = 75;

/// `sessions.status.list`: the status the Daemon shows Clients, for every session of the
/// host's profile. `at` shares its clock with `session.status.changed`, which is stamped
/// after the row moved: a change stamped no later than `at` is in this reply.
async fn sessions_status_list(deps: &SessionRpcDeps) -> Result<Value, DispatchError> {
    let state = deps
        .session_service
        .native_state()
        .map_err(|e| DispatchError::internal(e.to_string()))?;
    let profile = crate::session::config::effective_profile(&deps.profile);
    let instances = crate::server::acp_events::settled_instances(&state, &profile).await;
    let at = crate::time::Timestamp::now();
    let sessions: Vec<Value> = instances
        .iter()
        .filter(|i| i.effective_profile() == profile)
        .map(|i| {
            serde_json::json!({
                "session_id": i.id,
                "status": i.shown_status().wire_str(),
            })
        })
        .collect();
    Ok(serde_json::json!({ "at": at.to_rfc3339(), "sessions": sessions }))
}

/// Merge the static agent registry with the last advertised option catalog
/// into the stable public DTO. Pure reads; never launches an agent.
async fn capabilities_get(profile: &str) -> Result<Value, DispatchError> {
    let catalog = load_catalog().await;
    let (registry, config) = registry_and_config(profile, None).await?;
    let session = &config.session;
    let default_agent = config.acp.resolved_default_agent();
    let mut ids: Vec<String> = registry
        .list()
        .into_iter()
        .map(|(name, _)| name.clone())
        .collect();
    for name in catalog.agents.keys() {
        if !ids.contains(name) {
            ids.push(name.clone());
        }
    }
    ids.sort();

    let agents = ids
        .into_iter()
        .map(|id| {
            let entry = catalog.agents.get(&id);
            let (catalog_status, catalog_updated_at) = match entry {
                Some(e) => (CatalogStatus::Discovered, Some(e.updated_at.clone())),
                None => (CatalogStatus::Undiscovered, None),
            };
            let mut models: Vec<AcpModelCapability> = entry
                .map(|e| {
                    choices(e, ConfigOptionCategory::Model)
                        .map(|choice| AcpModelCapability {
                            id: choice.value.clone(),
                            display_name: choice.name.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            models.sort_by(|a, b| a.id.cmp(&b.id));
            let mut modes: Vec<AcpModeCapability> = entry
                .map(|e| {
                    choices(e, ConfigOptionCategory::Mode)
                        .map(|choice| AcpModeCapability {
                            id: choice.value.clone(),
                            display_name: choice.name.clone(),
                            approval_class: match classify_mode(
                                &id,
                                Some(&choice.value),
                                entry,
                                &registry,
                                session,
                                default_agent,
                            ) {
                                ModeDecision::Class(class) => class,
                                // Advertised modes always classify; fail
                                // closed if that invariant ever breaks.
                                _ => ApprovalClass::Unattended,
                            },
                        })
                        .collect()
                })
                .unwrap_or_default();
            modes.sort_by(|a, b| a.id.cmp(&b.id));
            let mut thinking: Vec<AcpThinkingCapability> = entry
                .map(|e| {
                    choices(e, ConfigOptionCategory::ThoughtLevel)
                        .map(|choice| AcpThinkingCapability {
                            id: choice.value.clone(),
                            display_name: choice.name.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            thinking.sort_by(|a, b| a.id.cmp(&b.id));
            AcpAgentCapability {
                // The registry has no display metadata; the id doubles as
                // the display name until it grows one.
                display_name: id.clone(),
                id,
                catalog_status,
                catalog_updated_at,
                models,
                modes,
                thinking,
            }
        })
        .collect();

    serde_json::to_value(AcpCapabilitiesResponse { agents })
        .map_err(|e| DispatchError::internal(format!("serialize capabilities: {e}")))
}

/// `acp.capabilities.probe`: populate the option catalog for one agent (or every
/// currently-undiscovered registry agent when no `agent_id` is given) via a
/// handshake-only ACP probe, then return the same shape as
/// `acp.capabilities.get`. Each probe degrades to a no-op on failure, so a
/// missing adapter or an agent that needs credentials the daemon lacks simply
/// stays `Undiscovered` instead of erroring the whole call.
async fn capabilities_probe(profile: &str, params: &Value) -> Result<Value, DispatchError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ProbeParams {
        #[serde(default)]
        agent_id: Option<String>,
    }

    let req: ProbeParams = if params.is_null() {
        ProbeParams { agent_id: None }
    } else {
        serde_json::from_value(params.clone())
            .map_err(|e| DispatchError::invalid_params(format!("invalid probe params: {e}")))?
    };

    let targets: Vec<String> = match req.agent_id {
        Some(id) if !id.trim().is_empty() => vec![id],
        _ => {
            let catalog = load_catalog().await;
            crate::acp::AgentRegistry::with_defaults()
                .list()
                .into_iter()
                .map(|(name, _)| name.clone())
                .filter(|name| !catalog.agents.contains_key(name))
                .collect()
        }
    };

    for agent in &targets {
        if let Err(e) = crate::acp::capability_probe::probe_agent(agent).await {
            tracing::warn!(target: "acp.probe", agent = %agent, error = %e, "capability probe errored");
        }
    }

    capabilities_get(profile).await
}

fn choices(
    entry: &AgentOptionEntry,
    category: ConfigOptionCategory,
) -> impl Iterator<Item = &crate::acp::state::ConfigOptionChoice> {
    entry
        .options
        .iter()
        .filter(move |opt| opt.category == category)
        .flat_map(|opt| opt.options.iter())
}

/// A fresh registry and the config a spawn reads (the profile's, plus the repository's when
/// `project_path` names one), which together decide the adapter an agent name launches.
/// Reads files, so off the runtime thread.
async fn registry_and_config(
    profile: &str,
    project_path: Option<&str>,
) -> Result<(crate::acp::AgentRegistry, crate::session::config::Config), DispatchError> {
    let profile = profile.to_string();
    let project_path = project_path.map(std::path::PathBuf::from);
    tokio::task::spawn_blocking(move || {
        let config = match &project_path {
            Some(path) => crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                &profile, path,
            ),
            None => crate::session::config::profile_config::resolve_config_or_warn(&profile),
        };
        (crate::acp::AgentRegistry::with_defaults(), config)
    })
    .await
    .map_err(|e| DispatchError::internal(format!("resolve profile config: {e}")))
}

async fn load_catalog() -> OptionCatalog {
    tokio::task::spawn_blocking(crate::acp::option_catalog::load)
        .await
        .unwrap_or_default()
}

async fn sessions_create(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: SessionsCreateRequest = serde_json::from_value(params.clone())
        .map_err(|e| DispatchError::invalid_params(format!("sessions.create params: {e}")))?;
    let plugin_id = ctx.plugin_id.clone();

    let outcome = admit_and_create(deps, ctx, &plugin_id, req).await;
    match &outcome {
        Ok(resp) => deps.policy.audit(
            &plugin_id,
            serde_json::json!({
                "op": "sessions.create",
                "decision": "ok",
                "session": resp.session_id,
                "created": resp.created,
            }),
        ),
        Err(e) => deps.policy.audit(
            &plugin_id,
            serde_json::json!({
                "op": "sessions.create",
                "decision": "denied",
                "code": e.code,
                "kind": e.data.as_ref().and_then(|d| d.get("kind")).cloned(),
            }),
        ),
    }
    let resp = outcome?;
    serde_json::to_value(resp)
        .map_err(|e| DispatchError::internal(format!("serialize create response: {e}")))
}

async fn admit_and_create(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    plugin_id: &str,
    req: SessionsCreateRequest,
) -> Result<SessionsCreateResponse, DispatchError> {
    let catalog = load_catalog().await;
    let entry = catalog.agents.get(&req.agent_id);

    let primary = req
        .project_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    // Agent must be a registry agent or one the catalog has observed.
    let (registry, config) = registry_and_config(&deps.profile, primary).await?;
    let known_agent = registry.get(&req.agent_id).is_some() || entry.is_some();
    if !known_agent {
        return Err(DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "unknown_agent",
            format!("unknown agent {:?}", req.agent_id),
        ));
    }

    // Host-side approval classification; the plugin cannot self-label.
    let class = match classify_mode(
        &req.agent_id,
        req.mode_id.as_deref(),
        entry,
        &registry,
        &config.session,
        config.acp.resolved_default_agent(),
    ) {
        ModeDecision::Class(class) => class,
        ModeDecision::UnknownMode => {
            return Err(DispatchError::with_kind(
                codes::INVALID_PARAMS,
                "unknown_mode",
                format!(
                    "mode {:?} is neither known to the host nor advertised by {:?}",
                    req.mode_id.as_deref().unwrap_or_default(),
                    req.agent_id
                ),
            ));
        }
        ModeDecision::CatalogNotDiscovered => {
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION,
                "catalog_not_discovered",
                format!(
                    "agent {:?} has not advertised its options yet; run it once or omit mode_id",
                    req.agent_id
                ),
            ));
        }
    };
    if class == ApprovalClass::Unattended && ctx.require(CAP_SESSION_UNATTENDED).is_err() {
        return Err(DispatchError {
            code: codes::POLICY_DENIED,
            message: format!(
                "mode {:?} is classified unattended and needs the session.unattended grant",
                req.mode_id.as_deref().unwrap_or_default()
            ),
            data: Some(serde_json::json!({
                "kind": "unattended_grant_required",
                "required_capability": CAP_SESSION_UNATTENDED,
                "agent_id": req.agent_id,
                "mode_id": req.mode_id,
                "approval_class": "unattended",
            })),
        });
    }

    // Refuse a model off the profile pin at the creation boundary instead of
    // recording it as the session's choice and silently launching the pin at
    // spawn. The pin is keyed by the agent the session spawns as, see
    // `pinned_model_for_tool`.
    let requested_model = req
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(model) = requested_model {
        let pinned = crate::acp::pinned_model_for_tool(&config, &req.agent_id, None);
        if let Some(pinned) = pinned.filter(|pinned| pinned != model) {
            return Err(DispatchError {
                code: codes::INVALID_PARAMS,
                message: format!(
                    "model {model:?} is refused: profile {:?} pins {:?} to {pinned:?}",
                    deps.profile, req.agent_id
                ),
                data: Some(serde_json::json!({
                    "kind": "model_pinned",
                    "agent_id": req.agent_id,
                    "model_id": model,
                    "pinned_model": pinned,
                })),
            });
        }
    }

    // Model must be advertised when the catalog is discovered; with an
    // undiscovered catalog it passes through and the adapter arbitrates.
    if let (Some(model), Some(entry)) = (req.model_id.as_deref(), entry) {
        let advertised = entry.options.iter().any(|opt| {
            opt.category == ConfigOptionCategory::Model
                && opt.options.iter().any(|c| c.value == model)
        });
        if !advertised {
            return Err(DispatchError::with_kind(
                codes::INVALID_PARAMS,
                "unknown_model",
                format!("model {model:?} is not advertised by {:?}", req.agent_id),
            ));
        }
    }

    if req.initial_turn.is_some() {
        ctx.require(CAP_SESSION_PROMPT)?;
    }

    // Resolve the project selection into (path, extra_repo_paths, scratch).
    // No project -> a scratch session (no repo, hence no trust anchor). One or
    // more projects -> the first is the trust-checked primary repo and the rest
    // are extra repos. Canonicalize immediately before the trust-checked spawn;
    // a dangling path is the caller's error. Repo trust itself is enforced
    // inside the service, fail-closed for plugin callers.
    let (project_path, extra_repo_paths, scratch) = match primary {
        None => {
            // A scratch session has no repo, so extra repos are meaningless and
            // the builder refuses the combination; reject early and clearly.
            if req.extra_project_paths.iter().any(|p| !p.trim().is_empty()) {
                return Err(DispatchError::invalid_params(
                    "extra_project_paths requires a project_path; a scratch session takes no extra repos",
                ));
            }
            (String::new(), Vec::new(), true)
        }
        Some(primary) => {
            // Cap the extras before any blocking work so one call cannot tie up
            // a runtime worker with a long canonicalization chain.
            let extras_in: Vec<String> = req
                .extra_project_paths
                .iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            if extras_in.len() > MAX_EXTRA_PROJECT_PATHS {
                return Err(DispatchError::invalid_params(format!(
                    "too many extra_project_paths ({}); max {MAX_EXTRA_PROJECT_PATHS}",
                    extras_in.len()
                )));
            }
            let primary = primary.to_string();
            // Filesystem canonicalization is blocking; run it off the async
            // runtime rather than stalling a worker thread.
            tokio::task::spawn_blocking(move || {
                let canon = |p: &str| -> Result<String, DispatchError> {
                    std::fs::canonicalize(p)
                        .map_err(|e| {
                            DispatchError::invalid_params(format!("project_path {p:?}: {e}"))
                        })
                        .map(|c| c.to_string_lossy().into_owned())
                };
                let path = canon(&primary)?;
                let extras = extras_in
                    .iter()
                    .map(|p| canon(p))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, DispatchError>((path, extras, false))
            })
            .await
            .map_err(|e| {
                DispatchError::internal(format!("path canonicalization task failed: {e}"))
            })??
        }
    };

    let spec = StructuredSessionSpec {
        title: req.title,
        title_typed: false,
        size: None,
        path: project_path,
        group: req.group.unwrap_or_default(),
        tool: req.agent_id.clone(),
        worktree_enabled: false,
        worktree_branch: None,
        create_new_branch: false,
        base_branch: None,
        // The host resolves the image (a plugin cannot pick one), and `create_structured_session`
        // applies `sandbox.required`.
        sandbox: req.sandbox,
        sandbox_image: None,
        pull_latest_image: false,
        yolo_mode: false,
        extra_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        extra_args: String::new(),
        command_override: String::new(),
        extra_repo_paths,
        workspace: false,
        // A plugin cannot request a worktree, so there is no branch to fork and
        // no per-repo base to honor.
        repo_base_branches: Vec::new(),
        scratch,
        trust_hooks: None,
        trust_review: None,
        skip_on_create: false,
        custom_instruction: None,
        // Plugin-created sessions have no request-level dispatcher callback
        // or idempotency key; that surface is REST-only (#3156). Plugin
        // create-idempotency uses the separate `plugin_create_idempotency`
        // record below.
        callback_url: None,
        idempotency_key: None,
        profile: deps.profile.clone(),
        created_by_plugin: None,
        created_from: Default::default(),
        plugin_create_idempotency: None,
        suggestion: None,
        pending_initial_turn: req.initial_turn.as_ref().map(|t| {
            crate::server::session_spawn::InitialTurn::new(
                t.text.clone(),
                crate::daemon::PromptOrigin::Plugin,
            )
        }),
        parent_session_id: None,
        mcp_access: None,
        acp_mode_id: session_mode(
            &req.agent_id,
            req.mode_id.as_deref(),
            &registry,
            &config.session,
            config.acp.resolved_default_agent(),
        ),
        requested_mode_id: req.mode_id.clone(),
        view: crate::session::View::Structured,
        agent_name: None,
        agent_model: req.model_id.clone(),
        agent_effort: None,
        account_pinned: false,
        import_acp_session_id: None,
        import_binding: None,
        fork_seed: None,
        mcp_toggles: Default::default(),
        fork_workspace: None,
        session_id: None,
        progress: None,
        requested: None,
        cli: None,
    };

    // Resolve an idempotent replay/conflict BEFORE charging admission, so a
    // retry after a lost response returns the prior result without consuming
    // rate or concurrency capacity (#2897). A brand-new key falls through to
    // the reservation and create below.
    if let Some(key) = req.idempotency_key.as_deref() {
        match deps
            .session_service
            .probe_plugin_create_idempotency(&spec, plugin_id, key)
            .await
        {
            Ok(CreateIdempotencyProbe::Replay(instance)) => {
                return Ok(SessionsCreateResponse {
                    session_id: instance.id,
                    created: false,
                });
            }
            Ok(CreateIdempotencyProbe::New) => {}
            Err(error) => return Err(map_create_error(error)),
        }
    }

    // Counts sessions the plugin is still actively driving, not every session it has ever
    // created and kept around for review; a finished run left un-archived (the common case
    // for a plugin like cron, where past runs are meant to stay inspectable) must not
    // permanently occupy a concurrency slot.
    let active_sessions = {
        let instances = deps.session_service.instances.read().await;
        instances
            .iter()
            .filter(|i| {
                i.created_by_plugin.as_deref() == Some(plugin_id)
                    && i.counts_toward_plugin_session_cap()
            })
            .count()
    };
    // Held until the create resolves so concurrent different-key creates
    // cannot overshoot the cap.
    let _reservation = deps.policy.admit_create(plugin_id, active_sessions)?;

    let (outcome, created) = deps
        .session_service
        .create_structured_session(spec, Some(plugin_id), req.idempotency_key.as_deref())
        .await
        .map_err(map_create_error)?;

    Ok(SessionsCreateResponse {
        session_id: outcome.instance.id,
        created,
    })
}

fn map_create_error(e: anyhow::Error) -> DispatchError {
    if let Some(conflict) = e.downcast_ref::<IdempotencyConflict>() {
        return DispatchError::with_kind(
            codes::CONFLICT,
            "idempotency_conflict",
            conflict.to_string(),
        );
    }
    if e.is::<crate::server::session_service::CreationUnfinalized>() {
        return DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "create_outcome_unknown",
            e.to_string(),
        );
    }
    if let Some(required) = e.downcast_ref() {
        return sandbox_required_error(required);
    }
    if e.downcast_ref::<crate::server::api::sessions::HooksNeedTrust>()
        .is_some()
    {
        return DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "repo_untrusted",
            "the repository's hooks need user approval; a plugin cannot grant trust",
        );
    }
    DispatchError::internal(format!("session create failed: {e:#}"))
}

async fn sessions_turn_send(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: TurnSendRequest = serde_json::from_value(params.clone())
        .map_err(|e| DispatchError::invalid_params(format!("sessions.turn.send params: {e}")))?;
    let plugin_id = ctx.plugin_id.clone();

    let result = async {
        deps.policy.admit_turn(&plugin_id)?;
        let caller = SessionCaller::Plugin {
            plugin_id: plugin_id.clone(),
        };
        // Same per-session submission authority the HTTP surfaces and the
        // queue drain take, and the same disposition decided under it, so a
        // plugin turn cannot land between the drain's idle check and its send
        // (#3621, #3649). Existence and ownership are settled here rather
        // than by `send_turn`: a plugin probing distinct nonexistent ids
        // cannot grow the lock registry within its turn quota (#3651), and a
        // foreign session is refused before its disposition is computed, so
        // it cannot answer `agent_busy` for a session the caller may not see
        // (#3685).
        // Ownership is checked before the wake so a foreign session is never
        // touched, and the guard is claimed before it too, as the user prompt
        // handlers do, so a Stop cannot overtake a turn the host just started
        // (see `acp_cancel`). The wake clears an idle-dormant (or manually
        // stopped) park the same way a user prompt does: a turn is intent to
        // continue, so the host resumes rather than refusing (#3686).
        let _submission = deps
            .session_service
            .admit_prompt_submission(&caller, &req.session_id)
            .await
            .map_err(|e| map_send_error(e.into()))?;

        // A target not currently counted (archived, snoozed, or not in one of the counted
        // statuses) re-occupies a slot the instant it becomes counted. Mark it pending here,
        // atomically with the cap check, under the one `instances` write lock: a plugin could
        // otherwise create sessions past the cap once idle/archived/snoozed sessions stopped
        // counting, then turn.send them all back to life at once before any of their statuses
        // caught up. Cleared by the next real status transition this session gets (see
        // `apply_status_intent` in `server::acp_events`), not by this RPC call returning:
        // `send_turn` only queues the prompt, and `Instance.status` itself updates later,
        // asynchronously, off the ACP event listener. Archived and trashed targets are exempt,
        // since a prompt never revives them.
        let marked_pending = {
            let mut instances = deps.session_service.instances.write().await;
            let needs_reservation = instances
                .iter()
                .find(|i| i.id == req.session_id)
                .is_some_and(|i| i.ensure_startable().is_ok() && !i.counts_toward_plugin_session_cap());
            if needs_reservation {
                let active_sessions = instances
                    .iter()
                    .filter(|i| {
                        i.id != req.session_id
                            && i.created_by_plugin.as_deref() == Some(plugin_id.as_str())
                            && i.counts_toward_plugin_session_cap()
                    })
                    .count();
                if active_sessions >= MAX_ACTIVE_PLUGIN_SESSIONS {
                    return Err(DispatchError::with_kind(
                        codes::RATE_LIMITED,
                        "concurrency_limited",
                        format!(
                            "plugin {plugin_id} already has {active_sessions} active or pending sessions (limit {MAX_ACTIVE_PLUGIN_SESSIONS})"
                        ),
                    ));
                }
                if let Some(target) = instances.iter_mut().find(|i| i.id == req.session_id) {
                    target.plugin_revival_pending = true;
                }
                true
            } else {
                false
            }
        };

        let (woke_idle_dormant, resume_reservation) = match deps
            .session_service
            .touch_and_wake_on_prompt_refusing_ignored(&req.session_id, false)
            .await
        {
            PromptTouch::Touched { idle_dormant, resume_reservation } => (idle_dormant, resume_reservation),
            PromptTouch::Unavailable(unavailability) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(DispatchError::with_kind(
                    codes::FAILED_PRECONDITION, "native_channel_unavailable",
                    crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailability).to_string(),
                ));
            }
            PromptTouch::Establishment(refusal) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(map_send_error(SendTurnError::ResumeFailed(refusal.into())));
            }
            PromptTouch::AdmissionRefused(response) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(resume_admission_refused(response.status()));
            }
            PromptTouch::ControlStateUnavailable => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(map_send_error(SendTurnError::ControlStateUnavailable));
            }
            PromptTouch::WorkerNotReady | PromptTouch::RevivalRefused => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(DispatchError::with_kind(codes::FAILED_PRECONDITION, "worker_not_ready", "The structured session launch is not finalized"));
            }
            PromptTouch::Blocked(blocked) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(DispatchError::with_kind(
                    codes::FAILED_PRECONDITION,
                    blocked.code(),
                    blocked.to_string(),
                ));
            }
            PromptTouch::Sandbox(refused) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(sandbox_refusal_error(refused));
            }
            PromptTouch::Ignored => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(DispatchError::with_kind(
                    codes::FAILED_PRECONDITION,
                    "ignored",
                    "The session is ignored because another session manages it",
                ));
            }
        };
        let dispatch = deps
            .session_service
            .prompt_dispatch_under_submission(&req.session_id, &req.text, woke_idle_dormant, false)
            .await;
        let dispatch = match dispatch {
            Ok(dispatch) => dispatch,
            Err(_) => {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(map_send_error(SendTurnError::ControlStateUnavailable));
            }
        };
        if let crate::acp::dispatch::PromptDispatch::Unavailable { unavailability } = dispatch {
            if marked_pending {
                clear_revival_pending(&deps.session_service, &req.session_id).await;
            }
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION, "native_channel_unavailable",
                crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailability).to_string(),
            ));
        }
        // A cold worker is not a refusal on this path: `send_turn` resumes it
        // and waits, which is how a scheduler wakes a session it created. The
        // turn gates are, because a second prompt at a busy non-steerable
        // agent is refused asynchronously and the plugin would have been told
        // its turn landed.
        if let crate::acp::dispatch::PromptDispatch::Queued { reason } = dispatch {
            if !matches!(reason, crate::acp::dispatch::QueueReason::WorkerDown) {
                if marked_pending {
                    clear_revival_pending(&deps.session_service, &req.session_id).await;
                }
                return Err(DispatchError::with_kind(
                    codes::SERVICE_UNAVAILABLE,
                    "agent_busy",
                    "the session's agent is mid-turn; retry when it finishes",
                ));
            }
        }
        // Unlike the user path, the pending initial turn is left alone: for
        // a plugin session it may be the `sessions.create { initial_turn }`
        // the worker has not delivered yet.
        let sent = deps
            .session_service
            .send_turn(
                &caller,
                &req.session_id,
                SendTurnRequest { resume_reservation, resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit, text: &req.text,
                attachments: &[],
                woke_idle_dormant,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Plugin,
                origin_session: None,
                no_revive: false, },
            )
            .await;
        if let Err(SendTurnError::LoginRequired(blocked)) = &sent {
            // The kept turn revives the session after the login, so its cap reservation
            // stays: the resume's first status report clears it (`apply_status_intent`), as
            // do a user stop and a daemon restart (the mark is not persisted).
            let kept = keep_for_login(
                &deps.session_service,
                &req.session_id,
                &req.text,
                Some(&plugin_id),
                true,
            )
            .await;
            let queued_id = match kept {
                Ok(queued_id) => queued_id,
                // Nothing was kept, so there is no resume to hold the reservation for.
                Err(refusal) => {
                    if marked_pending {
                        clear_revival_pending(&deps.session_service, &req.session_id).await;
                    }
                    return Err(refusal);
                }
            };
            return Err(login_required_queued(blocked, &queued_id));
        }
        if let Err(SendTurnError::HookFailed(message)) = &sent {
            // The message is kept and delivered on the next revival, and the pending turn
            // stays. No hold is registered (a failing hook is not a login that arrives by
            // itself), so nothing would clear the cap reservation the revival attempt made:
            // clear it here.
            let kept = keep_for_login(
                &deps.session_service,
                &req.session_id,
                &req.text,
                Some(&plugin_id),
                true,
            )
            .await;
            if marked_pending {
                clear_revival_pending(&deps.session_service, &req.session_id).await;
            }
            return Err(match kept {
                Ok(queued_id) => hook_failed_queued(message, &queued_id),
                Err(refusal) => refusal,
            });
        }
        if sent.is_err() && marked_pending {
            clear_revival_pending(&deps.session_service, &req.session_id).await;
        }
        sent.map_err(map_send_error)?;
        Ok(())
    }
    .await;

    let mut audit = serde_json::json!({
        "op": "sessions.turn.send",
        "session": req.session_id,
        "decision": if result.is_ok() { "ok" } else { "denied" },
        "kind": result.as_ref().err().and_then(|e| {
            e.data.as_ref().and_then(|d| d.get("kind")).cloned()
        }),
    });
    if result
        .as_ref()
        .err()
        .and_then(|e| e.data.as_ref())
        .is_some_and(|d| d.get("queued_id").is_some())
    {
        audit["queued"] = Value::Bool(true);
    }
    deps.policy.audit(&plugin_id, audit);
    result?;
    Ok(serde_json::json!({}))
}

/// Deliver a short text message to any session, marked as sent by the plugin. Unlike
/// `sessions.turn.send` there is no ownership check: the `session.message` grant is the gate.
async fn sessions_message_send(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: MessageSendRequest = serde_json::from_value(params.clone())
        .map_err(|e| DispatchError::invalid_params(format!("sessions.message.send params: {e}")))?;
    if req.message.trim().is_empty() {
        return Err(DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "message_empty",
            "message must not be empty",
        ));
    }
    if req.message.len() > MAX_MESSAGE_BYTES {
        return Err(DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "message_too_long",
            format!("message exceeds {} KiB", MAX_MESSAGE_BYTES / 1024),
        ));
    }
    if let Some(key) = req.idempotency_key.as_deref() {
        crate::plugin::message_keys::validate_key(key)?;
    }
    let plugin_id = ctx.plugin_id.clone();

    let result = send_message_once(deps, &plugin_id, &req).await;
    let replayed = match &result {
        Ok(response) => response.replayed,
        Err(e) => e.data.as_ref().is_some_and(|d| d.get("replayed").is_some()),
    };

    deps.policy.audit(
        &plugin_id,
        serde_json::json!({
            "op": "sessions.message.send",
            "session": req.session_id,
            "decision": if result.is_ok() { "ok" } else { "denied" },
            "kind": result.as_ref().err().and_then(|e| {
                e.data.as_ref().and_then(|d| d.get("kind")).cloned()
            }),
            "replayed": replayed,
        }),
    );
    serde_json::to_value(result?)
        .map_err(|e| DispatchError::internal(format!("message response encode failed: {e}")))
}

/// Delivers `req`, or under an `idempotency_key` answers a repeat from the first delivery. A
/// repeat is not charged against the message rate.
async fn send_message_once(
    deps: &Arc<SessionRpcDeps>,
    plugin_id: &str,
    req: &MessageSendRequest,
) -> Result<MessageSendResponse, DispatchError> {
    use crate::plugin::message_keys::{wait_replay, Claim};

    let pending = match req.idempotency_key.as_deref() {
        None => None,
        Some(key) => {
            match deps
                .message_keys
                .claim(plugin_id, key, &req.session_id, &req.message)?
            {
                Claim::Replay(stored) => return stored.replay(),
                Claim::Wait(done) => return wait_replay(done, MESSAGE_DEADLINE).await,
                Claim::New(pending) => Some(pending),
            }
        }
    };
    if let Err(refused) = deps.policy.admit_message(plugin_id) {
        if let Some(pending) = pending {
            pending.finish(&Err(refused.clone()), false);
        }
        return Err(refused);
    }
    let (task_deps, task_req, task_plugin) = (Arc::clone(deps), req.clone(), plugin_id.to_string());
    within_deadline(MESSAGE_DEADLINE, async move {
        let mut taken = false;
        let outcome = deliver_message(&task_deps, &task_plugin, &task_req, &mut taken).await;
        if let Some(pending) = pending {
            pending.finish(&outcome, taken || outcome.is_ok());
        }
        outcome
    })
    .await
}

/// The text of a session's last cleanly completed agent turn. A terminal session has none
/// until its plugin records one through `sessions.transcript.append`, so it is refused
/// rather than guessed from the pane.
async fn sessions_last_turn_get(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: LastTurnRequest = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("sessions.last_turn.get params: {e}"))
    })?;
    let result = last_turn(deps, &req.session_id).await;
    deps.policy.audit(
        &ctx.plugin_id,
        serde_json::json!({
            "op": "sessions.last_turn.get",
            "session": req.session_id,
            "decision": if result.is_ok() { "ok" } else { "denied" },
            "kind": result.as_ref().err().and_then(|e| {
                e.data.as_ref().and_then(|d| d.get("kind")).cloned()
            }),
        }),
    );
    serde_json::to_value(result?)
        .map_err(|e| DispatchError::internal(format!("last turn response encode failed: {e}")))
}

/// Record one provider-observed turn on a pane Session's log, so the structured surface of a
/// terminal Session folds the cards a worker's own events produce.
async fn sessions_transcript_append(
    deps: &Arc<SessionRpcDeps>,
    ctx: &PluginRpcContext,
    params: &Value,
) -> Result<Value, DispatchError> {
    let req: TranscriptAppendRequest = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("sessions.transcript.append params: {e}"))
    })?;
    let result = append_transcript(deps, &ctx.plugin_id, &req).await;
    deps.policy.audit(
        &ctx.plugin_id,
        serde_json::json!({
            "op": "sessions.transcript.append",
            "session": req.session_id,
            "decision": if result.is_ok() { "ok" } else { "denied" },
            "kind": result.as_ref().err().and_then(|e| {
                e.data.as_ref().and_then(|d| d.get("kind")).cloned()
            }),
        }),
    );
    serde_json::to_value(result?)
        .map_err(|e| DispatchError::internal(format!("transcript response encode failed: {e}")))
}

async fn append_transcript(
    deps: &Arc<SessionRpcDeps>,
    plugin_id: &str,
    req: &TranscriptAppendRequest,
) -> Result<TranscriptAppendResponse, DispatchError> {
    validate_transcript(&req.turn_id, &req.entries)?;
    // A permanent purge holds this lock across its row removal and the event cleanup, so an
    // append either lands before that cleanup deletes the Session's events, or runs after it
    // and finds the Session gone. Without the fence an append admitted just before the purge
    // could write rows the purge had already swept.
    let fence = deps.session_service.instance_lock(&req.session_id).await;
    let _fence = fence.lock().await;
    // The switch that retires a pane takes this same instance lock before it writes the new
    // runtime, so a row read under it is not changing runtime under this append.
    let (pane, owner, handoff_pending) = {
        let instances = deps.session_service.instances.read().await;
        let inst = instances
            .iter()
            .find(|i| i.id == req.session_id)
            .ok_or_else(session_not_found)?;
        (
            !inst.is_structured(),
            crate::plugin::agent_integration::transcript_provider(inst)
                .map(|agent| agent.plugin_id().to_string()),
            inst.terminal_handoff.is_some(),
        )
    };
    if !pane {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "worker_runtime",
            "the Daemon records a worker runtime's transcript from the worker's own events",
        ));
    }
    // Only the plugin that declares this row's tool may write its transcript: a turn recorded
    // by another holder of the grant could take the turn id the integrating plugin's own turn
    // then finds already used.
    if owner.as_deref() != Some(plugin_id) {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "plugin_not_declaring",
            "only the plugin whose agent integration provides this session's agent may record its transcript",
        ));
    }
    // A worker-to-Terminal handoff still owes deletion of the old structured topic.
    // Do not acknowledge a provider turn until that cleanup is settled.
    if handoff_pending {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "handoff_pending",
            "the terminal handoff is not settled; retry the same turn after it finishes",
        ));
    }
    let events = transcript_events(req);
    let store = Arc::clone(&deps.session_service.acp_event_store);
    let supervisor = Arc::clone(&deps.session_service.acp_supervisor);
    let (id, turn) = (req.session_id.clone(), req.turn_id.clone());
    let block = events.clone();
    let appended = tokio::task::spawn_blocking(move || {
        // Under the shared seq allocator, so a worker publish cannot take a seq inside this
        // block and then have its own event dropped as a duplicate.
        supervisor.append_block(&id, block.len(), |first_seq| {
            let appended = store.append_provider_turn(&id, &turn, first_seq, &block);
            let wrote = matches!(
                appended,
                Ok(crate::acp::event_store::TurnAppend::Appended { .. })
            );
            (appended, wrote)
        })
    })
    .await
    .map_err(|e| DispatchError::internal(format!("transcript append failed: {e}")))?
    .map_err(|e| DispatchError::internal(format!("transcript append failed: {e:#}")))?;
    let crate::acp::event_store::TurnAppend::Appended {
        first_seq,
        last_seq,
        recorded_at,
    } = appended
    else {
        return Ok(TranscriptAppendResponse {
            appended: false,
            last_seq: 0,
        });
    };
    // The store bump alone only reaches a Client that reconnects; a subscriber already
    // streaming folds these frames, and a refused duplicate publishes nothing.
    deps.session_service
        .acp_supervisor
        .observe_stored_seq(&req.session_id, last_seq);
    for (offset, event) in events.into_iter().enumerate() {
        let mut frame = crate::acp::protocol::AcpBroadcastFrame::from_qualified(
            req.session_id.clone(),
            first_seq + u64::try_from(offset).unwrap_or(0),
            std::sync::Arc::new(event),
            &crate::acp::event_sender::EventMetadata::history(),
            None,
            None,
            None,
        );
        frame.recorded_at = Some(recorded_at);
        let _ = deps.acp_events_tx.send(frame);
    }
    Ok(TranscriptAppendResponse {
        appended: true,
        last_seq,
    })
}

/// Reject a turn the log should not hold, before anything is written.
fn validate_transcript(turn_id: &str, entries: &[TranscriptEntry]) -> Result<(), DispatchError> {
    let invalid = |kind: &str, message: String| {
        DispatchError::with_kind(codes::INVALID_PARAMS, kind, message)
    };
    if turn_id.trim().is_empty() || turn_id.len() > 256 {
        return Err(invalid(
            "invalid_turn_id",
            "turn_id must be 1 to 256 bytes".to_string(),
        ));
    }
    if entries.is_empty() || entries.len() > MAX_TRANSCRIPT_ENTRIES {
        return Err(invalid(
            "invalid_entries",
            format!("entries must be 1 to {MAX_TRANSCRIPT_ENTRIES}"),
        ));
    }
    let mut bytes = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            // The prompt opens the turn, so a later prompt would fold as an answer with no
            // question before it.
            TranscriptEntry::User { text } => {
                if index != 0 {
                    return Err(invalid(
                        "invalid_user_entry",
                        "a user entry opens the turn, so it must be the first entry".to_string(),
                    ));
                }
                if text.trim().is_empty() || text.len() > MAX_TRANSCRIPT_TEXT_BYTES {
                    return Err(invalid(
                        "invalid_text",
                        format!("user text must be 1 to {MAX_TRANSCRIPT_TEXT_BYTES} bytes"),
                    ));
                }
                bytes += text.len();
            }
            TranscriptEntry::Agent { text } => {
                if text.trim().is_empty() || text.len() > MAX_TRANSCRIPT_TEXT_BYTES {
                    return Err(invalid(
                        "invalid_text",
                        format!("agent text must be 1 to {MAX_TRANSCRIPT_TEXT_BYTES} bytes"),
                    ));
                }
                bytes += text.len();
            }
            TranscriptEntry::Tool {
                id,
                name,
                args_preview,
                content,
                ..
            } => {
                if id.trim().is_empty()
                    || id.len() > 256
                    || name.trim().is_empty()
                    || name.len() > 256
                {
                    return Err(invalid(
                        "invalid_tool",
                        "a tool needs an id and a name of 1 to 256 bytes".to_string(),
                    ));
                }
                if args_preview.len() > MAX_TRANSCRIPT_ARGS_BYTES
                    || content.len() > MAX_TRANSCRIPT_TEXT_BYTES
                {
                    return Err(invalid(
                        "invalid_tool",
                        "tool arguments or result exceed the size cap".to_string(),
                    ));
                }
                bytes += args_preview.len() + content.len();
            }
        }
    }
    if bytes > MAX_TRANSCRIPT_CALL_BYTES {
        return Err(invalid(
            "invalid_size",
            format!("entries must hold at most {MAX_TRANSCRIPT_CALL_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// The events one pane turn records: its agent text and cards, then the turn end the transcript
/// and `sessions.last_turn.get` both read.
fn transcript_events(req: &TranscriptAppendRequest) -> Vec<Event> {
    let now = crate::time::Timestamp::now();
    let mut events = Vec::with_capacity(req.entries.len() + 1);
    for (index, entry) in req.entries.iter().enumerate() {
        match entry {
            // The prompt that opened the turn, so the surface pairs the answer with its question.
            TranscriptEntry::User { text } => events.push(Event::UserPromptSent {
                text: text.clone(),
                attachments: Vec::new(),
                prompt_id: None,
                merged_prompt_ids: Vec::new(),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Plugin,
            }),
            // One assistant message per entry, so a reader keeps the boundary the provider drew
            // instead of folding two entries into one run of text.
            TranscriptEntry::Agent { text } => events.push(Event::AgentMessageChunk {
                text: text.clone(),
                message_id: Some(format!("{}#{index}", req.turn_id)),
            }),
            TranscriptEntry::Tool {
                name,
                args_preview,
                content,
                failed,
                ..
            } => {
                // Providers reuse a tool id per turn, so the recorded id names the turn and the
                // entry: two turns with tool `1` must not patch one card.
                let recorded = format!("{}#{index}", req.turn_id);
                events.push(Event::ToolCallStarted {
                    tool_call: ToolCall {
                        id: recorded.clone(),
                        name: name.clone(),
                        // The provider names its own tools; a card claiming no ACP kind is
                        // still drawn as one.
                        kind: "other".to_string(),
                        args_preview: args_preview.clone(),
                        prompt: None,
                        started_at: now,
                        parent_tool_call_id: None,
                        memory_recall: None,
                        tool_presentation: None,
                        diffs: Vec::new(),
                    },
                });
                events.push(Event::ToolCallCompleted {
                    tool_call_id: recorded,
                    is_error: *failed,
                    content: content.clone(),
                    output: Vec::new(),
                    completed_at: now,
                    async_subagent: false,
                    output_redacted: false,
                });
            }
        }
    }
    events.push(Event::Stopped {
        reason: "prompt_complete".to_string(),
        initiator: None,
    });
    events
}

async fn last_turn(
    deps: &Arc<SessionRpcDeps>,
    session_id: &str,
) -> Result<LastTurnResponse, DispatchError> {
    let is_structured = {
        let instances = deps.session_service.instances.read().await;
        instances
            .iter()
            .find(|i| i.id == session_id)
            .ok_or_else(session_not_found)?
            .is_structured()
    };
    let store = Arc::clone(&deps.session_service.acp_event_store);
    let id = session_id.to_string();
    let (turn, open) = tokio::task::spawn_blocking(move || {
        // Open work first: a turn that finishes in between reads as busy, never as a stale final.
        let open = store.holds_live_work(&id);
        (store.last_completed_turn(&id, MAX_LAST_TURN_BYTES), open)
    })
    .await
    .map_err(|e| DispatchError::internal(format!("last turn read failed: {e}")))?;
    let turn = turn.ok_or_else(|| DispatchError::internal("the transcript could not be read"))?;
    // A pane runtime's turns exist only once its plugin provides them, so an empty transcript
    // there is the unreadable pane rather than a turn that has not finished.
    let turn = match turn {
        Some(turn) => turn,
        None if is_structured => {
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION,
                "no_completed_turn",
                "the session has no cleanly completed agent turn",
            ))
        }
        None => {
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION,
                "not_structured",
                "only structured sessions have readable turns",
            ))
        }
    };
    let (text, cut) = keep_tail(turn.text, MAX_LAST_TURN_BYTES);
    let at = crate::time::Timestamp::from_millis(turn.end_at_ms)
        .ok_or_else(|| DispatchError::internal("turn timestamp out of range"))?;
    Ok(LastTurnResponse {
        turn_id: turn.end_seq.to_string(),
        text,
        truncated: turn.truncated || cut,
        at: at.to_rfc3339(),
        // Only a confirmed idle state is safe to report as idle.
        mid_turn: !matches!(open, Ok(ControlKnowledge::Known(false))),
    })
}

/// `text` cut to its last `max` bytes on a char boundary, and whether anything was cut.
fn keep_tail(text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}

/// Bounds how long the caller waits, not the delivery: a dropped future could stop between
/// clearing the pending turn and enqueueing the message, or before the live row is synced.
async fn within_deadline<T: Send + 'static>(
    deadline: std::time::Duration,
    delivery: impl std::future::Future<Output = Result<T, DispatchError>> + Send + 'static,
) -> Result<T, DispatchError> {
    match tokio::time::timeout(deadline, tokio::spawn(delivery)).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(DispatchError::internal(format!(
            "delivery task failed: {e}"
        ))),
        Err(_) => Err(delivery_timeout()),
    }
}

fn blocked_error(blocked: crate::session::StartBlocked) -> DispatchError {
    DispatchError::with_kind(
        codes::FAILED_PRECONDITION,
        blocked.code(),
        blocked.to_string(),
    )
}

fn session_not_found() -> DispatchError {
    map_send_error(SendTurnError::SessionNotFound)
}

/// Sets `taken` once the session has the message, so an error after that point is not a
/// refusal: the prompt is in the transcript, typed, or queued.
async fn deliver_message(
    deps: &Arc<SessionRpcDeps>,
    plugin_id: &str,
    req: &MessageSendRequest,
    taken: &mut bool,
) -> Result<MessageSendResponse, DispatchError> {
    let is_structured = {
        let instances = deps.session_service.instances.read().await;
        let inst = instances
            .iter()
            .find(|i| i.id == req.session_id)
            .ok_or_else(session_not_found)?;
        inst.ensure_startable().map_err(blocked_error)?;
        inst.is_structured()
    };
    if is_structured {
        return deliver_structured(&deps.session_service, plugin_id, req, taken).await;
    }
    if deps.cityhall_mode {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "terminal_unavailable",
            "terminal sessions take no plugin input in CityHall mode",
        ));
    }
    let revived = send_terminal_message(
        &deps.session_service,
        &req.session_id,
        req.message.clone(),
        true,
        true,
        SendPane::LIVE,
    )
    .await
    .map_err(|error| {
        *taken = error.typed;
        map_terminal_error(error.error)
    })?;
    Ok(MessageSendResponse {
        disposition: MessageDisposition::Sent,
        revived,
        replayed: false,
    })
}

/// The user-prompt path: a busy agent steers or queues the message instead of refusing it.
async fn deliver_structured(
    service: &Arc<SessionService>,
    plugin_id: &str,
    req: &MessageSendRequest,
    taken: &mut bool,
) -> Result<MessageSendResponse, DispatchError> {
    use crate::acp::dispatch::{PromptDispatch, QueueReason};

    let id = req.session_id.as_str();
    let caller = SessionCaller::PluginMessage {
        plugin_id: plugin_id.to_string(),
    };
    let _submission = service
        .admit_prompt_submission(&caller, id)
        .await
        .map_err(|e| map_send_error(e.into()))?;
    let (woke_idle_dormant, resume_reservation) = match service
        .touch_and_wake_on_prompt_refusing_ignored(id, false)
        .await
    {
        PromptTouch::Touched {
            idle_dormant,
            resume_reservation,
        } => (idle_dormant, resume_reservation),
        PromptTouch::Unavailable(unavailability) => {
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION,
                "native_channel_unavailable",
                crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailability).to_string(),
            ))
        }
        PromptTouch::Establishment(refusal) => {
            return Err(map_send_error(SendTurnError::ResumeFailed(refusal.into())));
        }
        PromptTouch::RevivalRefused => return Err(map_send_error(SendTurnError::RevivalRefused)),
        PromptTouch::AdmissionRefused(response) => {
            return Err(resume_admission_refused(response.status()))
        }
        PromptTouch::WorkerNotReady => return Err(map_send_error(SendTurnError::WorkerNotReady)),
        PromptTouch::ControlStateUnavailable => {
            return Err(map_send_error(SendTurnError::ControlStateUnavailable))
        }
        PromptTouch::Blocked(blocked) => return Err(blocked_error(blocked)),
        PromptTouch::Sandbox(refused) => return Err(sandbox_refusal_error(refused)),
        PromptTouch::Ignored => {
            return Err(DispatchError::with_kind(
                codes::FAILED_PRECONDITION,
                "ignored",
                "The session is ignored because another session manages it",
            ))
        }
    };
    let prepared_resume = resume_reservation.is_some();
    let was_running = service.acp_supervisor.is_running(id).await;
    let dispatch = service
        .prompt_dispatch_under_submission(id, &req.message, woke_idle_dormant, false)
        .await
        .map_err(|_| map_send_error(SendTurnError::ControlStateUnavailable))?;
    if let PromptDispatch::Unavailable { unavailability } = dispatch {
        return Err(DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "native_channel_unavailable",
            crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailability).to_string(),
        ));
    }
    // A stopped worker is resumed by `send_turn` below, not queued behind a drain nothing starts.
    if let PromptDispatch::Queued { reason } = dispatch {
        if reason != QueueReason::WorkerDown {
            let prompt_id = uuid::Uuid::new_v4().to_string();
            // Under the submission guard held above, so the room found stays.
            queue_room(service, id, &prompt_id, &req.message).await?;
            service
                .enqueue_prompt_superseding_continuation(
                    id,
                    prompt_id,
                    req.message.clone(),
                    Vec::new(),
                    None,
                    crate::server::session_service::QueueSender {
                        plugin: Some(plugin_id.to_string()),
                        plugin_turn: false,
                        session: None,
                        origin: crate::daemon::PromptOrigin::Plugin,
                    },
                )
                .await
                .map_err(|_| message_not_saved())?
                .ok_or_else(session_not_found)?;
            if let Some(reservation) = resume_reservation {
                if let Err(error) = crate::server::acp_reconciler::trigger_resume_background(
                    service,
                    id,
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                    crate::server::sandbox_login::LaunchOrigin::Unattended,
                    Some(reservation),
                )
                .await
                {
                    tracing::warn!(target: "plugin.session", session = %id, %error,
                        "queued message retained; prepared wake was refused");
                }
            }
            return Ok(MessageSendResponse {
                disposition: MessageDisposition::Queued,
                revived: woke_idle_dormant || prepared_resume,
                replayed: false,
            });
        }
    }
    let sent = service
        .send_turn(
            &caller,
            id,
            SendTurnRequest {
                resume_reservation,
                resume_authority: crate::process::worker_registry::ResumeAuthority::Explicit,
                text: &req.message,
                attachments: &[],
                woke_idle_dormant,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Plugin,
                origin_session: None,
                no_revive: false,
            },
        )
        .await;
    if let Err(SendTurnError::LoginRequired(blocked)) = &sent {
        // A pending turn (a rate-limit continuation) stays as for a `no_revive` refusal:
        // after the login it and the kept message are both delivered.
        let queued_id = keep_for_login(service, id, &req.message, Some(plugin_id), false).await?;
        *taken = true;
        return Err(login_required_queued(blocked, &queued_id));
    }
    if let Err(SendTurnError::HookFailed(message)) = &sent {
        // As for the login: the message is kept and the pending turn stays.
        let queued_id = keep_for_login(service, id, &req.message, Some(plugin_id), false).await?;
        *taken = true;
        return Err(hook_failed_queued(message, &queued_id));
    }
    if sent.as_ref().err().is_none_or(SendTurnError::published) {
        *taken = true;
        service.clear_pending_initial_turn(id).await;
    }
    sent.map_err(map_send_error)?;
    Ok(MessageSendResponse {
        disposition: if dispatch == PromptDispatch::Steered {
            MessageDisposition::Steered
        } else {
            MessageDisposition::Sent
        },
        revived: woke_idle_dormant || prepared_resume || !was_running,
        replayed: false,
    })
}

/// `Ok` when the session's queue can take `text`, else the refusal every plugin enqueue path
/// answers with. Never names the message as queued: it was not kept.
async fn queue_room(
    service: &Arc<SessionService>,
    id: &str,
    prompt_id: &str,
    text: &str,
) -> Result<(), DispatchError> {
    use crate::server::session_service::{
        QueueRoom, MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES,
    };
    match service.check_queue_room(id, prompt_id, text).await {
        QueueRoom::Available => Ok(()),
        QueueRoom::TextTooLarge => Err(DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "message_too_long",
            format!(
                "the message exceeds the {} KiB limit and was not kept",
                MAX_QUEUED_TEXT_BYTES / 1024
            ),
        )),
        QueueRoom::Full => Err(DispatchError::with_kind(
            codes::RATE_LIMITED,
            "queue_full",
            format!(
                "the session already holds {MAX_QUEUED_PROMPTS_PER_SESSION} waiting prompts; the message was not kept, retry when it drains"
            ),
        )),
    }
}

/// Queues a turn refused for the sandbox login and returns its queue id; the drain
/// delivers it once the held session is resumed after the login.
async fn keep_for_login(
    service: &Arc<SessionService>,
    id: &str,
    text: &str,
    origin_plugin: Option<&str>,
    plugin_turn: bool,
) -> Result<String, DispatchError> {
    let prompt_id = uuid::Uuid::new_v4().to_string();
    // Under the submission guard the caller holds, so the room found stays. A refusal is
    // not the login-required answer: that one says the message is queued.
    queue_room(service, id, &prompt_id, text).await?;
    service
        .enqueue_prompt_durably(
            id,
            prompt_id,
            text.to_string(),
            Vec::new(),
            None,
            crate::server::session_service::QueueSender {
                plugin: origin_plugin.map(str::to_string),
                plugin_turn,
                session: None,
                origin: crate::daemon::PromptOrigin::Plugin,
            },
            crate::server::session_service::QueueAdmission::Deferred,
        )
        .await
        .map_err(|_| message_not_saved())?
        .map(|entry| entry.id)
        .ok_or_else(session_not_found)
}

fn message_not_saved() -> DispatchError {
    DispatchError::internal("the message could not be saved; retry")
}

/// The refusal for a turn [`keep_for_login`] kept: retrying would queue it twice.
fn login_required_queued(
    blocked: &crate::session::SandboxLoginRequired,
    queued_id: &str,
) -> DispatchError {
    let mut error = map_send_error(SendTurnError::LoginRequired(blocked.clone()));
    if let Some(data) = error.data.as_mut() {
        data["queued_id"] = Value::String(queued_id.to_string());
    }
    error
}

/// The refusal for a launch whose `host_hooks.before_start` hook failed: the hook's own
/// error, with the id the kept message is queued under.
fn hook_failed_queued(message: &str, queued_id: &str) -> DispatchError {
    let mut error = DispatchError::with_kind(
        codes::FAILED_PRECONDITION,
        "before_start_hook_failed",
        message.to_string(),
    );
    if let Some(data) = error.data.as_mut() {
        data["queued_id"] = Value::String(queued_id.to_string());
    }
    error
}

/// The refusal for a launch that needs the sandbox login, naming the tool it is for.
fn login_required_error(
    blocked: &crate::session::SandboxLoginRequired,
    consequence: &str,
) -> DispatchError {
    DispatchError::with_kind(
        codes::FAILED_PRECONDITION,
        crate::session::SandboxLoginRequired::CODE,
        format!("{blocked}; {consequence}"),
    )
}

fn map_terminal_error(e: SendKeysError) -> DispatchError {
    match e {
        SendKeysError::NotFound | SendKeysError::Gone => session_not_found(),
        SendKeysError::Blocked(blocked) => blocked_error(blocked),
        SendKeysError::NotRunning => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "session_not_running",
            "the session's terminal is not running",
        ),
        SendKeysError::Preparation { response, detail } => {
            let code = if response.status() == axum::http::StatusCode::FORBIDDEN {
                codes::FORBIDDEN
            } else if response.status().is_server_error() {
                codes::SERVICE_UNAVAILABLE
            } else {
                codes::FAILED_PRECONDITION
            };
            let kind = detail
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("start_failed");
            let launch_indeterminate =
                kind == crate::daemon::ApiErrorCode::LaunchIndeterminate.as_str();
            let message = match detail.get("message").and_then(Value::as_str) {
                Some(login) if kind == crate::session::SandboxLoginRequired::CODE => {
                    format!("{login}; terminal sessions have no queue, retry after the login")
                }
                Some(message) if launch_indeterminate => message.to_owned(),
                _ => "Terminal preparation failed".to_string(),
            };
            let mut error = DispatchError::with_kind(code, kind, message);
            if let Some(sid) = detail.get("resume_session_id").and_then(Value::as_str) {
                error.data.as_mut().expect("typed error data")["resume_session_id"] = sid.into();
            }
            if launch_indeterminate {
                if let Some(cause) = detail.get("cause").and_then(Value::as_str) {
                    error.data.as_mut().expect("typed error data")["cause"] = cause.into();
                }
            }
            error
        }
        SendKeysError::Transient(status) => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "session_transient",
            format!("session is {status:?}; retry when it settles"),
        ),
        SendKeysError::StructuredView => {
            DispatchError::internal("terminal send reached a structured session")
        }
        SendKeysError::Ignored => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "ignored",
            "the session is ignored because another session manages it",
        ),
        SendKeysError::InputLineBusy => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "input_line_busy",
            "the agent's input box holds text someone has not sent; retry once it is sent or cleared",
        ),
        SendKeysError::AgentBlocked => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "agent_blocked",
            "the agent is showing a dialog of its own; answer it in the terminal and send again",
        ),
        SendKeysError::FirstRunDialog(blocker) => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            blocker.code().as_str(),
            blocker.to_string(),
        ),
        SendKeysError::Tmux(error) => {
            tracing::warn!(target: "plugin.host", %error, "plugin terminal send failed");
            DispatchError::internal("terminal send failed")
        }
        SendKeysError::Internal => DispatchError::internal("terminal send failed"),
    }
}

fn sandbox_required_error(required: &crate::session::config::SandboxRequired) -> DispatchError {
    DispatchError::with_kind(
        codes::FAILED_PRECONDITION,
        "sandbox_required",
        required.to_string(),
    )
}

fn sandbox_refusal_error(refused: crate::server::session_service::SandboxRefusal) -> DispatchError {
    DispatchError::with_kind(
        codes::FAILED_PRECONDITION,
        refused.code().as_str(),
        refused.to_string(),
    )
}

fn map_send_error(e: SendTurnError) -> DispatchError {
    match e {
        SendTurnError::Sandbox(refused) => sandbox_refusal_error(refused),
        SendTurnError::SessionNotFound => DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "session_not_found",
            "session not found",
        ),
        SendTurnError::NotOwner => DispatchError::with_kind(
            codes::FORBIDDEN,
            "not_owner",
            "the session was not created by the calling plugin",
        ),
        SendTurnError::ModeApplication(e) => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "mode_application_failed",
            format!("mode application failed: {e}"),
        ),
        SendTurnError::ResumeFailed(e) => DispatchError::with_kind(
            codes::SERVICE_UNAVAILABLE,
            "worker_not_ready",
            format!("worker resume failed: {e}"),
        ),
        SendTurnError::ControlStateUnavailable => DispatchError::with_kind(
            codes::SERVICE_UNAVAILABLE,
            "control_state_unavailable",
            "session control state could not be read",
        ),
        SendTurnError::WorkerNotReady
        | SendTurnError::AgentChanged
        | SendTurnError::WorkerLostAfterPublish => DispatchError::with_kind(
            codes::SERVICE_UNAVAILABLE,
            "worker_not_ready",
            "worker not ready; retry",
        ),
        SendTurnError::Unavailable(unavailability)
        | SendTurnError::UnavailableAfterPublish(unavailability) => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "native_channel_unavailable",
            crate::acp::acp_client::AcpError::ConnectionUnavailable(unavailability).to_string(),
        ),
        SendTurnError::RevivalRefused => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "no_revive",
            "reviving a stopped worker is required",
        ),
        SendTurnError::ContainerMissing => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "container_missing",
            "the session waits for its sandbox container; the message was not kept",
        ),
        // Both callers keep the message and add its id (`login_required_queued`).
        SendTurnError::LoginRequired(blocked) => login_required_error(
            &blocked,
            "the message is queued and is delivered after the login",
        ),
        SendTurnError::HookFailed(message) => DispatchError::with_kind(
            codes::FAILED_PRECONDITION,
            "before_start_hook_failed",
            message,
        ),
        SendTurnError::Send(e) => DispatchError::internal(format!("prompt forward failed: {e}")),
        e @ SendTurnError::PromptReceipt { .. } => DispatchError::internal(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::automation_policy::AutomationPolicy;
    use crate::session::{Instance, Status};

    #[tokio::test]
    #[serial_test::serial]
    async fn capacity_refusal_preserves_plugin_prompt_stop_fence_and_native_generation() {
        use crate::process::worker_registry;
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut row = Instance::new("plugin-stopped-capacity", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        row.status = Status::Stopped;
        row.lifecycle_generation = 27;
        row.idle_dormant_since = Some(crate::time::Timestamp::now());
        row.acp_session_id = Some("retained-native-plugin".into());
        row.agent_name = Some("claude".into());
        row.created_by_plugin = Some("cron".into());
        let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row.clone()],
            launcher,
        );
        seed_native_rows(&state).await;
        state
            .acp_supervisor
            .test_insert_worker("occupied-plugin-slot")
            .await;
        let record = worker_registry::WorkerRecord::new(
            row.id.clone(),
            std::process::id(),
            project.path().join("stopped.sock"),
            "claude".into(),
            "claude".into(),
            project.path().to_owned(),
            None,
            vec![],
            vec![],
            row.acp_session_id.clone(),
            Some("default".into()),
        )
        .with_generation(71);
        worker_registry::save(&record).unwrap();
        let intent = worker_registry::request_stop(&record).unwrap();
        worker_registry::delete(&row.id).unwrap();
        let policy_dir = tempfile::tempdir().unwrap();
        let deps = deps_for_state(&state, &policy_dir.path().join("policy.db"), "default");
        let error = dispatch(
            &deps,
            &ctx_with(&["session.prompt"]),
            "sessions.turn.send",
            &serde_json::json!({ "session_id": row.id, "text": "keep this stopped intent" }),
        )
        .await
        .expect_err("the real ACP capacity admission refuses this wake");
        assert_eq!(error.code, codes::SERVICE_UNAVAILABLE);
        assert_eq!(kind(&error), "worker_not_ready");
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(worker_registry::stop_intent(&row.id).unwrap(), Some(intent));
        let memory = state
            .instances
            .read()
            .await
            .iter()
            .find(|saved| saved.id == row.id)
            .unwrap()
            .clone();
        let persisted = crate::session::Storage::open_reference("default")
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .find(|saved| saved.id == row.id)
            .unwrap();
        for saved in [&memory, &persisted] {
            assert_eq!(saved.status, row.status);
            assert_eq!(saved.lifecycle_generation, row.lifecycle_generation);
            assert_eq!(saved.idle_dormant_since, row.idle_dormant_since);
            assert_eq!(saved.acp_session_id, row.acp_session_id);
            assert!(!saved.plugin_revival_pending);
        }
        assert_eq!(
            state.acp_supervisor.worker_state(&row.id).await,
            crate::daemon::AcpWorkerState::Absent
        );
    }

    #[tokio::test]
    async fn registry_and_config_reads_the_repo_redirect_a_spawn_follows() {
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().join(".agent-of-empires");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[session.agent_detect_as]\nzeta = \"claude\"\n",
        )
        .unwrap();
        let path = repo.path().to_str().unwrap();

        let (registry, config) = registry_and_config("default", Some(path)).await.unwrap();
        let row = registry.launched_row("zeta", &config.session);
        assert_eq!(row.map(|row| row.id.as_str()), Some("claude"));

        let (registry, config) = registry_and_config("default", None).await.unwrap();
        assert!(registry.launched_row("zeta", &config.session).is_none());
    }

    fn ctx_with(caps: &[&str]) -> PluginRpcContext {
        ctx_as("cron", caps)
    }

    fn ctx_as(plugin_id: &str, caps: &[&str]) -> PluginRpcContext {
        PluginRpcContext {
            plugin_id: plugin_id.to_string(),
            granted_capabilities: caps.iter().map(|c| c.to_string()).collect(),
            ui_contributions: std::collections::HashSet::new(),
            deep_link_pages: Default::default(),
            ui_generation: 1,
            suggestions_spec: None,
        }
    }

    /// [`test_deps`] for rows a launch opens from the store.
    async fn test_deps_native(
        mut prior: Vec<Instance>,
    ) -> (
        Arc<SessionRpcDeps>,
        Arc<crate::server::AppState>,
        tempfile::TempDir,
    ) {
        for row in &mut prior {
            row.source_profile = "default".to_string();
        }
        let (deps, state, dir) = test_deps(prior);
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        (deps, state, dir)
    }

    fn test_deps(
        prior: Vec<Instance>,
    ) -> (
        Arc<SessionRpcDeps>,
        Arc<crate::server::AppState>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::server::test_support::build_test_app_state(prior);
        let db = dir.path().join("plugin_events.db");
        (deps_for_state(&state, &db, "test"), state, dir)
    }

    fn deps_for_state(
        state: &crate::server::AppState,
        db: &std::path::Path,
        profile: &str,
    ) -> Arc<SessionRpcDeps> {
        Arc::new(SessionRpcDeps {
            session_service: state.session_service.clone(),
            policy: Arc::new(AutomationPolicy::open(db).expect("policy")),
            message_keys: crate::plugin::message_keys::MessageKeys::open(db).expect("message keys"),
            profile: profile.into(),
            cityhall_mode: false,
            acp_events_tx: state.acp_events_tx.clone(),
        })
    }

    async fn seed_native_rows(state: &Arc<crate::server::AppState>) {
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut profiles = std::collections::BTreeMap::<String, Vec<Instance>>::new();
        {
            let mut rows = state.instances.write().await;
            for row in rows.iter_mut() {
                row.source_profile = crate::session::config::effective_profile(&row.source_profile);
                profiles
                    .entry(row.source_profile.clone())
                    .or_default()
                    .push(row.clone());
            }
        }
        for (profile, rows) in profiles {
            crate::server::test_support::seed_instances_on_disk_for_test(&profile, rows);
        }
        crate::server::test_support::refresh_canonical_metadata_for_test(state).await;
    }

    fn kind(e: &DispatchError) -> String {
        e.data
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(|k| k.as_str())
            .unwrap_or_default()
            .to_string()
    }

    /// Every method refuses a caller missing its gating capability, before
    /// touching any state.
    #[tokio::test]
    async fn authz_matrix_capability_gates() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        let none = ctx_with(&[]);
        for method in [
            "acp.capabilities.get",
            "acp.capabilities.probe",
            "sessions.create",
            "sessions.turn.send",
            "sessions.message.send",
            "sessions.last_turn.get",
            "sessions.reach.check",
            "sessions.status.list",
        ] {
            let err = dispatch(&deps, &none, method, &serde_json::json!({}))
                .await
                .expect_err("must be refused without the capability");
            assert_eq!(err.code, codes::FORBIDDEN, "{method}");
            assert_eq!(kind(&err), "capability_missing", "{method}");
        }
        // The wrong capability does not substitute for the right one.
        let wrong = ctx_with(&["session.prompt"]);
        let err = dispatch(&deps, &wrong, "sessions.create", &serde_json::json!({}))
            .await
            .expect_err("session.prompt must not grant sessions.create");
        assert_eq!(err.code, codes::FORBIDDEN);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reach_check_names_only_what_the_caller_reaches() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let caps = ["runtime.worker", "session.read"];
        crate::plugin::install_test_plugin("acme.watch", 75, &caps, r#"["node"]"#);
        crate::plugin::install_test_plugin("acme.old", 74, &caps, r#"["node"]"#);
        crate::plugin::reload_registry();
        let rows = [
            ("me", None, "test"),
            ("child", Some("me"), "test"),
            ("stranger", None, "test"),
            ("away", Some("me"), "other"),
        ]
        .map(|(id, parent, profile)| {
            let mut row = Instance::new(id, "/tmp");
            row.id = id.into();
            row.parent_session_id = parent.map(str::to_string);
            row.source_profile = profile.into();
            row
        });
        let (deps, _state, _dir) = test_deps(rows.into());
        let check = |plugin: &str, caller: &str, targets: Vec<&str>| {
            let ctx = ctx_as(plugin, &["session.read"]);
            let deps = deps.clone();
            let params = serde_json::json!({"session_id": caller, "target_session_ids": targets});
            async move { dispatch(&deps, &ctx, "sessions.reach.check", &params).await }
        };
        let targets = vec!["child", "stranger", "missing", "away", "me"];
        for (caller, expected) in [("me", &["child", "me"][..]), ("gone", &[]), ("away", &[])] {
            let reply = check("acme.watch", caller, targets.clone()).await.unwrap();
            assert_eq!(
                reply,
                serde_json::json!({ "reachable": expected }),
                "{caller}"
            );
        }
        for (count, accepted) in [(0, false), (50, true), (51, false)] {
            let reply = check("acme.watch", "me", vec!["me"; count]).await;
            assert_eq!(reply.is_ok(), accepted, "{count} targets");
        }
        let err = check("acme.old", "me", targets).await.unwrap_err();
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
    }

    fn api_version_registry(api_version: u32) -> crate::plugin::TestRegistryGuard {
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(&format!(
            "id = \"cron\"\nname = \"Cron\"\nversion = \"1.0.0\"\napi_version = {api_version}\n"
        ))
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

    /// Right after a restart the stored status lags the log; the snapshot waits for the boot
    /// seed and covers only the host's profile.
    #[tokio::test]
    #[serial_test::serial]
    async fn status_list_reports_live_statuses_of_the_host_profile() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let _registry = api_version_registry(75);
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "status-list",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let _request = live.start_prompt("go").await;
                let state = &live.state;
                state.acp_control_cache.forget(&id);
                {
                    let mut rows = state.instances.write().await;
                    rows.iter_mut().find(|row| row.id == id).unwrap().status =
                        crate::session::Status::Stopped;
                    let mut other = structured("other");
                    other.source_profile = "elsewhere".to_string();
                    rows.push(other);
                }
                let dir = scope.tempdir();
                let deps = deps_for_state(state, &dir.path().join("plugin_events.db"), "test");
                let _seeding = crate::server::acp_events::seed_acp_statuses(state.clone()).await;

                let ctx = ctx_with(&["session.read"]);
                let reply = dispatch(&deps, &ctx, "sessions.status.list", &serde_json::json!({}))
                    .await
                    .unwrap();
                assert_eq!(
                    reply["sessions"],
                    serde_json::json!([{ "session_id": id, "status": "Running" }])
                );
                assert!(
                    serde_json::from_value::<crate::time::Timestamp>(reply["at"].clone()).is_ok()
                );
            })
        })
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn status_list_needs_a_manifest_at_the_gate_version() {
        let _registry = api_version_registry(74);
        let (deps, _state, _dir) = test_deps(Vec::new());
        let ctx = ctx_with(&["session.read"]);
        let err = dispatch(&deps, &ctx, "sessions.status.list", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
    }

    /// An unattended-classified mode needs the distinct session.unattended
    /// grant; session.create alone is refused with the stable policy kind.
    /// Uses a trusted-table bypass id so the decision is catalog-independent.
    #[tokio::test]
    async fn unattended_mode_requires_the_distinct_grant() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        let unattended = serde_json::json!({
            "agent_id": "claude",
            "project_path": "/tmp",
            "mode_id": "bypassPermissions",
        });
        let err = dispatch(
            &deps,
            &ctx_with(&["session.create"]),
            "sessions.create",
            &unattended,
        )
        .await
        .expect_err("unattended without the grant must be refused");
        assert_eq!(err.code, codes::POLICY_DENIED);
        assert_eq!(kind(&err), "unattended_grant_required");
    }

    /// A plugin cannot ask for no sandbox, so `sandbox.required` sandboxes its session: this
    /// one gets as far as finding no container runtime.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_required_sandboxes_a_plugin_session() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let _runtime = crate::session::test_support::unavailable_container_runtime(root.path());
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        crate::session::Storage::new_unwatched("test").unwrap();
        let (deps, _state, _dir) = test_deps(Vec::new());
        let create = serde_json::json!({"agent_id": "claude", "project_path": "/tmp"});
        let ctx = ctx_with(&["session.create"]);
        let err = dispatch(&deps, &ctx, "sessions.create", &create)
            .await
            .expect_err("no container runtime");
        assert!(err.message.contains("runtime is not installed"), "{err:?}");
    }

    /// A payload smuggling an unknown field (a would-be bypass flag) is
    /// rejected at decode, before any capability-gated work.
    #[tokio::test]
    async fn create_rejects_unknown_payload_fields() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        let ctx = ctx_with(&["session.create"]);
        let err = dispatch(
            &deps,
            &ctx,
            "sessions.create",
            &serde_json::json!({
                "agent_id": "claude",
                "project_path": "/tmp",
                "allow_untrusted": true,
            }),
        )
        .await
        .expect_err("unknown fields must be rejected");
        assert_eq!(err.code, codes::INVALID_PARAMS);
    }

    /// A profile pin (`acp.acp_defaults.<agent>.pin_model`) is authoritative
    /// at the creation boundary: a `model_id` naming any other model is refused
    /// with a typed error carrying the pin, instead of being forwarded as the
    /// explicit session model and silently replaced at spawn. The pinned model
    /// itself, and an omitted model, pass the gate.
    #[tokio::test]
    #[serial_test::serial]
    async fn create_refuses_a_model_off_the_profile_pin() {
        use crate::session::test_support::isolate_app_dir;
        let _tmp = isolate_app_dir();
        let config_path = crate::session::get_app_dir()
            .expect("isolated app dir")
            .join("config.toml");
        std::fs::write(
            &config_path,
            "[acp.acp_defaults.claude]\nmodel = \"claude-pinned\"\npin_model = true\n",
        )
        .expect("write pinned config");
        let (deps, _state, _dir) = test_deps(Vec::new());
        let ctx = ctx_with(&["session.create"]);

        let err = dispatch(
            &deps,
            &ctx,
            "sessions.create",
            &serde_json::json!({
                "agent_id": "claude",
                "project_path": "/tmp",
                "model_id": "claude-other",
            }),
        )
        .await
        .expect_err("a model off the pin must be refused");
        assert_eq!(err.code, codes::INVALID_PARAMS);
        assert_eq!(kind(&err), "model_pinned");
        let data = err.data.expect("typed error data");
        assert_eq!(data["agent_id"], "claude");
        assert_eq!(data["model_id"], "claude-other");
        assert_eq!(data["pinned_model"], "claude-pinned");

        // The pin itself and an omitted model get past the gate: the request
        // then reaches project-path canonicalization, which fails on a path
        // that does not exist, so nothing is spawned and the error names the
        // path rather than the pin.
        for params in [
            serde_json::json!({
                "agent_id": "claude",
                "project_path": "/nonexistent/aoe-pin-gate",
                "model_id": "claude-pinned",
            }),
            serde_json::json!({
                "agent_id": "claude",
                "project_path": "/nonexistent/aoe-pin-gate",
            }),
        ] {
            let err = dispatch(&deps, &ctx, "sessions.create", &params)
                .await
                .expect_err("a missing project path is refused");
            assert_eq!(err.code, codes::INVALID_PARAMS, "{params}");
            assert_ne!(kind(&err), "model_pinned", "{params}");
            assert!(err.message.contains("project_path"), "{}", err.message);
        }
    }

    /// A brand-new create at the active-session limit is denied with the stable
    /// concurrency kind. The idempotency probe runs before admission (see
    /// `admit_and_create`), so an idempotent retry replays instead of hitting
    /// this path; the replay/conflict/new resolution itself is unit-tested in
    /// `server::session_service::tests::probe_resolves_replay_conflict_and_new`.
    #[tokio::test]
    async fn create_at_concurrency_limit_denies_a_new_key() {
        use crate::plugin::automation_policy::MAX_ACTIVE_PLUGIN_SESSIONS;
        let prior: Vec<Instance> = (0..MAX_ACTIVE_PLUGIN_SESSIONS)
            .map(|n| {
                let mut i = Instance::new("scheduled", "/tmp/aoe-2897-project");
                i.id = format!("sess-{n}");
                i.created_by_plugin = Some("cron".to_string());
                i.status = Status::Running;
                i
            })
            .collect();
        let (deps, _state, _dir) = test_deps(prior);
        let ctx = ctx_with(&["session.create"]);
        // "claude" with no mode classifies Interactive (reviewed adapter), so no
        // unattended grant is needed and the request reaches the limit check.
        let err = dispatch(
            &deps,
            &ctx,
            "sessions.create",
            &serde_json::json!({ "agent_id": "claude", "project_path": "/tmp" }),
        )
        .await
        .expect_err("must be denied at the active-session limit");
        assert_eq!(err.code, codes::RATE_LIMITED);
        assert_eq!(kind(&err), "concurrency_limited");
    }

    /// turn.send maps the service's ownership and existence denials to the
    /// stable error kinds.
    #[tokio::test]
    async fn create_ignores_finished_runs_left_unarchived() {
        use crate::plugin::automation_policy::MAX_ACTIVE_PLUGIN_SESSIONS;
        // Unlike the denied case above, this path actually persists a session to disk, so it
        // needs its own app dir: HOME is process-global, and running the full suite races this
        // against every other test that installs or restores it.
        let _home = crate::session::test_support::isolate_app_dir();
        // The daemon resolves the profile through its canonical metadata before
        // it spawns, so the profile this dispatch targets has to exist on disk
        // and in the metadata the state was built with.
        crate::session::create_profile("test").expect("profile");
        // Past runs default to `Status::Idle` and are kept around, unarchived, for the user
        // to review; they must not count against the concurrency limit like `sess-1` does.
        let mut prior: Vec<Instance> = (0..MAX_ACTIVE_PLUGIN_SESSIONS)
            .map(|n| {
                let mut i = Instance::new("past run", "/tmp/aoe-2897-project");
                i.id = format!("sess-idle-{n}");
                i.created_by_plugin = Some("cron".to_string());
                i
            })
            .collect();
        let mut running = Instance::new("scheduled", "/tmp/aoe-2897-project");
        running.id = "sess-1".to_string();
        running.created_by_plugin = Some("cron".to_string());
        running.status = Status::Running;
        prior.push(running);
        let (deps, state, _dir) = test_deps(prior);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        // The host-agent launch is gated on an explicit hook-path consent,
        // which a real user gives in the TUI; this test drives the cap check
        // that happens after that gate.
        crate::session::config::update_app_state(|app_state| {
            app_state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge agent hooks");
        let ctx = ctx_with(&["session.create"]);
        dispatch(
            &deps,
            &ctx,
            "sessions.create",
            &serde_json::json!({ "agent_id": "claude", "project_path": "/tmp" }),
        )
        .await
        .expect("idle, unarchived history must not occupy a concurrency slot");
    }

    fn message_params(session: &str, message: &str) -> Value {
        serde_json::json!({ "session_id": session, "message": message })
    }

    async fn foreign_live_session(
        id: &str,
    ) -> (
        Arc<SessionRpcDeps>,
        Arc<crate::server::AppState>,
        tempfile::TempDir,
        Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        let mut row = structured(id);
        crate::server::test_support::seed_applied_acp_selection_for_test(&mut row);
        let (deps, state, dir) = test_deps_native(vec![row]).await;
        let row = state.instances.read().await[0].clone();
        let cmds = state
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&row)
            .await;
        (deps, state, dir, cmds)
    }

    #[tokio::test]
    async fn message_send_needs_its_own_capability() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        let err = dispatch(
            &deps,
            &ctx_with(&["session.prompt", "session.create"]),
            "sessions.message.send",
            &message_params("s", "hi"),
        )
        .await
        .expect_err("session.prompt must not grant sessions.message.send");
        assert_eq!(err.code, codes::FORBIDDEN);
        assert_eq!(kind(&err), "capability_missing");
        let err = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.turn.send",
            &serde_json::json!({ "session_id": "s", "text": "hi" }),
        )
        .await
        .expect_err("session.message must not grant sessions.turn.send");
        assert_eq!(err.code, codes::FORBIDDEN);
    }

    #[tokio::test]
    async fn message_send_rate_limits_per_plugin_in_its_own_bucket() {
        use crate::plugin::automation_policy::{
            MAX_PLUGIN_MESSAGES_PER_HOUR, MAX_PLUGIN_TURNS_PER_HOUR,
        };
        let (deps, _state, _dir) = test_deps(Vec::new());
        for _ in 0..MAX_PLUGIN_MESSAGES_PER_HOUR {
            deps.policy.admit_message("cron").expect("under the rate");
        }
        let err = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &message_params("s", "hi"),
        )
        .await
        .expect_err("bucket exhausted");
        assert_eq!(err.code, codes::RATE_LIMITED);
        assert_eq!(kind(&err), "rate_limited");
        const { assert!(MAX_PLUGIN_MESSAGES_PER_HOUR > MAX_PLUGIN_TURNS_PER_HOUR) };
        deps.policy
            .admit_turn("cron")
            .expect("messages do not drain the turn bucket");
    }

    #[tokio::test]
    async fn message_send_reports_missing_and_shelved_sessions_with_stable_kinds() {
        let _home = crate::session::test_support::isolate_app_dir();
        type Shelve = (&'static str, fn(&mut Instance));
        let shelves: [Shelve; 3] = [
            ("session_archived", Instance::archive),
            ("session_trashed", Instance::trash),
            ("ignored", |row| {
                row.parent_session_id = Some("manager".into());
                row.ignore();
            }),
        ];
        let mut prior = Vec::new();
        for (want, shelve) in shelves {
            for structured in [false, true] {
                let mut inst = Instance::new("shelved", "/tmp/aoe-msg-project");
                inst.id = format!("{want}-{structured}");
                if structured {
                    inst.runtime = crate::session::View::Structured;
                    inst.agent_name = Some("aoe-no-such-agent-msg".to_string());
                }
                shelve(&mut inst);
                prior.push(inst);
            }
        }
        let (deps, state, _dir) = test_deps_native(prior.clone()).await;
        let ctx = ctx_with(&["session.message"]);
        for inst in &prior {
            let want = if inst.is_archived() {
                "session_archived"
            } else if inst.is_trashed() {
                "session_trashed"
            } else {
                "ignored"
            };
            let err = dispatch(
                &deps,
                &ctx,
                "sessions.message.send",
                &message_params(&inst.id, "ping"),
            )
            .await
            .expect_err("a shelved session is never woken");
            assert_eq!(kind(&err), want, "{}", inst.id);
            assert_eq!(err.code, codes::FAILED_PRECONDITION, "{}", inst.id);
            let instances = state.instances.read().await;
            let after = instances.iter().find(|i| i.id == inst.id).unwrap();
            assert_eq!(after.archived_at, inst.archived_at, "{}", inst.id);
            assert_eq!(after.trashed_at, inst.trashed_at, "{}", inst.id);
            assert_eq!(after.last_accessed_at, inst.last_accessed_at, "{}", inst.id);
        }
        let err = dispatch(
            &deps,
            &ctx,
            "sessions.message.send",
            &message_params("sess-gone", "ping"),
        )
        .await
        .expect_err("a missing session is an error");
        assert_eq!(kind(&err), "session_not_found");
        assert_eq!(err.code, codes::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn message_send_delivers_to_a_session_the_plugin_did_not_create() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (deps, _state, _dir, cmds) = foreign_live_session("sess-msg-idle").await;
        let out = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &message_params("sess-msg-idle", "PR #7 was merged"),
        )
        .await
        .expect("any session is a valid target");
        assert_eq!(
            out,
            serde_json::json!({ "disposition": "sent", "revived": false })
        );
        // The fake worker records on its own task, so wait for the observable result.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while *cmds.lock().unwrap() != ["prompt"] {
            assert!(
                std::time::Instant::now() < deadline,
                "the prompt must reach the worker, saw {:?}",
                cmds.lock().unwrap()
            );
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn message_send_with_a_key_delivers_once_and_replays_uncharged() {
        use crate::plugin::automation_policy::MAX_PLUGIN_MESSAGES_PER_HOUR;
        let _home = crate::session::test_support::isolate_app_dir();
        let (deps, _state, _dir, cmds) = foreign_live_session("sess-msg-key").await;
        let ctx = ctx_with(&["session.message"]);
        let keyed = |message: &str, key: &str| serde_json::json!({ "session_id": "sess-msg-key", "message": message, "idempotency_key": key });
        let err = dispatch(&deps, &ctx, "sessions.message.send", &keyed("hi", ""))
            .await
            .expect_err("an empty key is refused");
        assert_eq!(kind(&err), "idempotency_key_invalid");
        let out = dispatch(
            &deps,
            &ctx,
            "sessions.message.send",
            &keyed("job done", "j@1"),
        )
        .await
        .expect("first send");
        assert_eq!(
            out,
            serde_json::json!({ "disposition": "sent", "revived": false })
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while *cmds.lock().unwrap() != ["prompt"] {
            assert!(
                std::time::Instant::now() < deadline,
                "the prompt must reach the worker, saw {:?}",
                cmds.lock().unwrap()
            );
            tokio::task::yield_now().await;
        }
        for _ in 1..MAX_PLUGIN_MESSAGES_PER_HOUR {
            deps.policy.admit_message("cron").expect("under the rate");
        }
        deps.policy
            .admit_message("cron")
            .expect_err("the rate is spent");
        let out = dispatch(
            &deps,
            &ctx,
            "sessions.message.send",
            &keyed("job done", "j@1"),
        )
        .await
        .expect("a repeat replays even with the rate spent");
        assert_eq!(
            out,
            serde_json::json!({ "disposition": "sent", "revived": false, "replayed": true })
        );
        let err = dispatch(&deps, &ctx, "sessions.message.send", &keyed("other", "j@1"))
            .await
            .expect_err("another message under the key");
        assert_eq!(err.code, codes::CONFLICT);
        assert_eq!(kind(&err), "idempotency_conflict");
        assert_eq!(*cmds.lock().unwrap(), ["prompt"], "delivered once");
    }

    /// Starts a keyed send whose prompt publish parks on `gate` until its second wait.
    fn gated_keyed_send(
        deps: &Arc<SessionRpcDeps>,
        session: &str,
        gate: &Arc<tokio::sync::Barrier>,
    ) -> (Value, tokio::task::JoinHandle<Result<Value, DispatchError>>) {
        let params = serde_json::json!({
            "session_id": session, "message": "job done", "idempotency_key": "j@1",
        });
        deps.session_service
            .acp_supervisor
            .test_gate_prompt_publish(Arc::clone(gate));
        let first = tokio::spawn({
            let (deps, params) = (Arc::clone(deps), params.clone());
            async move {
                dispatch(
                    &deps,
                    &ctx_with(&["session.message"]),
                    "sessions.message.send",
                    &params,
                )
                .await
            }
        });
        (params, first)
    }

    #[tokio::test]
    async fn message_send_repeat_waits_on_the_keyed_delivery_in_flight() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (deps, _state, _dir, cmds) = foreign_live_session("sess-msg-inflight").await;
        let ctx = ctx_with(&["session.message"]);
        let limit = std::time::Duration::from_secs(10);
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let (params, first) = gated_keyed_send(&deps, "sess-msg-inflight", &gate);
        tokio::time::timeout(limit, gate.wait()).await.unwrap();
        let repeat = dispatch(&deps, &ctx, "sessions.message.send", &params);
        tokio::pin!(repeat);
        assert!(
            futures_util::poll!(&mut repeat).is_pending(),
            "the repeat waits while the first delivery is held"
        );
        tokio::time::timeout(limit, gate.wait()).await.unwrap();
        let first = first.await.unwrap().expect("first send");
        assert_eq!(
            first,
            serde_json::json!({ "disposition": "sent", "revived": false })
        );
        let repeat = tokio::time::timeout(limit, repeat)
            .await
            .unwrap()
            .expect("the repeat answers with the first result");
        assert_eq!(
            repeat,
            serde_json::json!({ "disposition": "sent", "revived": false, "replayed": true })
        );
        deps.session_service
            .acp_supervisor
            .test_flush_worker_commands("sess-msg-inflight")
            .await;
        assert_eq!(*cmds.lock().unwrap(), ["prompt"], "delivered once");
    }

    #[tokio::test]
    async fn message_send_keeps_its_key_once_the_prompt_is_published() {
        let _home = crate::session::test_support::isolate_app_dir();
        let id = "sess-msg-lost";
        let (deps, state, _dir, _cmds) = foreign_live_session(id).await;
        let limit = std::time::Duration::from_secs(10);
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let (params, first) = gated_keyed_send(&deps, id, &gate);
        tokio::time::timeout(limit, gate.wait()).await.unwrap();
        deps.session_service
            .acp_supervisor
            .test_remove_worker(id)
            .await;
        tokio::time::timeout(limit, gate.wait()).await.unwrap();
        let first = first
            .await
            .unwrap()
            .expect_err("the worker is gone after the publish");
        let row = state.instances.read().await[0].clone();
        let prompts = deps
            .session_service
            .acp_supervisor
            .test_insert_worker_prompt_recording(&row)
            .await;
        let repeat = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &params,
        )
        .await
        .expect_err("the repeat replays the first error");
        assert_eq!((repeat.code, &repeat.message), (first.code, &first.message));
        assert_eq!(repeat.data.unwrap()["replayed"], true);
        deps.session_service
            .acp_supervisor
            .test_flush_worker_commands(id)
            .await;
        assert!(
            prompts.lock().unwrap().is_empty(),
            "the transcript already holds the message"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn message_send_queues_behind_a_busy_agent_instead_of_refusing() {
        use crate::acp::event_store::ControlKnowledge::Known;
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live =
                    managed_control_session(scope, "plugin-message", "claude", None).await;
                let id = live.id().to_owned();
                let dir = scope.tempdir();
                let deps =
                    deps_for_state(&live.state, &dir.path().join("plugin_events.db"), "test");
                assert!(live
                    .state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .created_by_plugin
                    .is_none());
                let active = live.start_prompt("the user's turn").await;
                assert_eq!(
                    live.state
                        .acp_event_store
                        .has_in_flight_main_turn(&id)
                        .unwrap(),
                    Known(true)
                );
                let out = dispatch(
                    &deps,
                    &ctx_with(&["session.message"]),
                    "sessions.message.send",
                    &message_params(&id, "PR #7 was merged"),
                )
                .await
                .unwrap();
                assert_eq!(out["disposition"], "queued");
                let queue = deps.session_service.queued_prompts_snapshot(&id).await;
                assert_eq!(queue.len(), 1);
                assert_eq!(queue[0].text, "PR #7 was merged");
                assert_eq!(queue[0].origin_plugin.as_deref(), Some("cron"));
                live.finish_prompt(&active, None).await;
                deps.session_service.drain_queued_prompts_once(&id).await;
                let queued = live.next_prompt().await;
                assert_eq!(queued["params"]["sessionId"], live.sid);
                assert_eq!(queued["params"]["prompt"][0]["text"], "PR #7 was merged");
                live.finish_prompt(&queued, None).await;
                let out = dispatch(
                    &deps,
                    &ctx_with(&["session.message"]),
                    "sessions.message.send",
                    &message_params(&id, "a distinct new message"),
                )
                .await
                .unwrap();
                assert_eq!(
                    out,
                    serde_json::json!({"disposition":"sent","revived":false})
                );
                let sent = live.next_prompt().await;
                assert_eq!(
                    sent["params"]["prompt"][0]["text"],
                    "a distinct new message"
                );
                let events = live.state.acp_event_store.replay_from(&id, 0).unwrap();
                let plugin_inputs = events
                    .iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::UserPromptSent {
                            text,
                            origin_plugin: Some(plugin),
                            ..
                        } => Some((text.as_str(), plugin.as_str())),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    plugin_inputs,
                    [
                        ("PR #7 was merged", "cron"),
                        ("a distinct new message", "cron")
                    ]
                );
                assert_eq!(
                    live.native
                        .requests()
                        .iter()
                        .filter(|method| *method == "session/new")
                        .count(),
                    1
                );
                assert!(!live
                    .native
                    .requests()
                    .iter()
                    .any(|method| method == "session/load"));
                live.finish_prompt(&sent, None).await;
            })
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn message_send_refused_before_publish_keeps_the_pending_turn() {
        let mut parked = Instance::new("parked", "/tmp/aoe-msg-project");
        parked.id = "sess-msg-pending".to_string();
        parked.runtime = crate::session::View::Structured;
        parked.agent_name = Some("aoe-no-such-agent-msg".to_string());
        crate::server::test_support::select_retained_for_test(&mut parked);
        let seeded = crate::session::PendingInitialTurn {
            text: "queued before the park".to_string(),
            attachments: Vec::new(),
            synthesized: true,
            error: None,
            error_code: None,
            id: String::new(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
            sender: None,
        };
        parked.pending_initial_turn = Some(seeded.clone());
        for held in [false, true] {
            let home = crate::session::test_support::isolate_app_dir();
            let (deps, state, _dir) = test_deps_native(vec![parked.clone()]).await;
            let mut _runtime = None;
            if held {
                _runtime = Some(
                    crate::server::test_support::sandbox_without_its_container(
                        &state,
                        home.path(),
                        "sess-msg-pending",
                    )
                    .await,
                );
                state.acp_supervisor.publish_startup_error_with_cause(
                    "sess-msg-pending",
                    "the container is gone".into(),
                    Some(crate::acp::state::StartupCause::ContainerMissing),
                );
            }
            let result = dispatch(
                &deps,
                &ctx_with(&["session.message"]),
                "sessions.message.send",
                &message_params("sess-msg-pending", "wake up"),
            )
            .await;
            let refused = result.expect_err("neither a fake agent nor a missing container starts");
            assert_eq!(kind(&refused) == "container_missing", held, "{refused:?}");
            assert_eq!(
                state.instances.read().await[0].pending_initial_turn,
                Some(seeded.clone()),
                "a message refused before publication must keep the pending turn"
            );
        }
    }

    #[tokio::test]
    async fn message_send_refuses_terminal_sessions_in_cityhall_mode() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut terminal = Instance::new("terminal", "/tmp/aoe-msg-project");
        terminal.id = "sess-msg-terminal".to_string();
        let (deps, _state, _dir) = test_deps(vec![terminal]);
        let cityhall = Arc::new(SessionRpcDeps {
            session_service: deps.session_service.clone(),
            policy: deps.policy.clone(),
            message_keys: deps.message_keys.clone(),
            profile: deps.profile.clone(),
            cityhall_mode: true,
            acp_events_tx: deps.acp_events_tx.clone(),
        });
        let err = dispatch(
            &cityhall,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &message_params("sess-msg-terminal", "ping"),
        )
        .await
        .expect_err("terminal input is closed in CityHall mode");
        assert_eq!(kind(&err), "terminal_unavailable");
        assert_eq!(err.code, codes::FAILED_PRECONDITION);
    }

    #[tokio::test]
    async fn a_missed_deadline_does_not_cancel_the_delivery() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let err = within_deadline(std::time::Duration::from_millis(10), async move {
            released.await.expect("released");
            done.send(()).expect("test still waiting");
            Ok(())
        })
        .await
        .expect_err("the delivery is still blocked past the deadline");
        assert_eq!(kind(&err), "delivery_timeout");
        assert_eq!(err.code, codes::SERVICE_UNAVAILABLE);

        release.send(()).expect("delivery task still alive");
        tokio::time::timeout(std::time::Duration::from_secs(10), finished)
            .await
            .expect("the delivery must run to completion after the caller gave up")
            .expect("delivery completed");
    }

    /// The refusal a revive for a sandbox needing its login comes back as: the lifecycle
    /// command's 409 and its body.
    fn login_required_preparation() -> SendKeysError {
        use axum::response::IntoResponse;
        SendKeysError::Preparation {
            response: Box::new(axum::http::StatusCode::CONFLICT.into_response()),
            detail: crate::server::api::sandbox_login_required_body(
                &crate::session::test_support::login_required("claude"),
            ),
        }
    }

    #[test]
    fn terminal_send_errors_map_to_documented_kinds() {
        use axum::response::IntoResponse;
        let cases: Vec<(SendKeysError, &str)> = vec![
            (SendKeysError::NotFound, "session_not_found"),
            (SendKeysError::Gone, "session_not_found"),
            (
                SendKeysError::Blocked(crate::session::StartBlocked::Archived),
                "session_archived",
            ),
            (
                SendKeysError::Blocked(crate::session::StartBlocked::Trashed),
                "session_trashed",
            ),
            (SendKeysError::NotRunning, "session_not_running"),
            (SendKeysError::InputLineBusy, "input_line_busy"),
            (SendKeysError::AgentBlocked, "agent_blocked"),
            (
                SendKeysError::FirstRunDialog(
                    crate::server::session_service::TerminalPromptBlocker::FolderNotTrusted,
                ),
                "agent_folder_not_trusted",
            ),
            (
                SendKeysError::Transient(Status::Starting),
                "session_transient",
            ),
            (
                SendKeysError::Preparation {
                    response: Box::new(axum::http::StatusCode::CONFLICT.into_response()),
                    detail: serde_json::json!({"error": "resume_failed", "resume_session_id": "sid-1"}),
                },
                "resume_failed",
            ),
            (login_required_preparation(), "sandbox_login_required"),
        ];
        for (err, want) in cases {
            assert_eq!(kind(&map_terminal_error(err)), want);
        }
        let resume = map_terminal_error(SendKeysError::Preparation {
            response: Box::new(axum::http::StatusCode::CONFLICT.into_response()),
            detail: serde_json::json!({"error": "resume_failed", "resume_session_id": "sid-1"}),
        });
        assert_eq!(resume.data.unwrap()["resume_session_id"], "sid-1");
        let forbidden = map_terminal_error(SendKeysError::Preparation {
            response: Box::new(axum::http::StatusCode::FORBIDDEN.into_response()),
            detail: serde_json::json!({"error": "read_only"}),
        });
        assert_eq!(forbidden.code, codes::FORBIDDEN);
        assert_eq!(kind(&forbidden), "read_only");
        let login = map_terminal_error(login_required_preparation());
        assert_eq!(login.code, codes::FAILED_PRECONDITION);
        assert_eq!(
            login.message,
            format!(
                "{}; terminal sessions have no queue, retry after the login",
                crate::session::test_support::login_required("claude")
            )
        );
        let guidance =
            "Inspect the existing pane and restore tmux access before retrying; no input was sent.";
        let indeterminate = map_terminal_error(SendKeysError::Preparation {
            response: Box::new(axum::http::StatusCode::CONFLICT.into_response()),
            detail: serde_json::json!({
                "error": "launch_indeterminate",
                "cause": "observation_failed",
                "message": guidance,
            }),
        });
        assert_eq!(indeterminate.code, codes::FAILED_PRECONDITION);
        assert_eq!(kind(&indeterminate), "launch_indeterminate");
        assert_eq!(indeterminate.data.unwrap()["cause"], "observation_failed");
        assert_eq!(indeterminate.message, guidance);
        let secret = map_terminal_error(SendKeysError::Tmux(anyhow::anyhow!(
            "credential=private-value"
        )));
        assert!(!secret.message.contains("private-value"));
    }

    #[tokio::test]
    async fn turn_send_maps_ownership_and_missing_session_without_leaking_locks() {
        let mut user_session = Instance::new("user-owned", "/tmp/aoe-2897-project");
        user_session.id = "sess-user".to_string();
        let mut other_session = Instance::new("other-owned", "/tmp/aoe-2897-project");
        other_session.id = "sess-other".to_string();
        other_session.created_by_plugin = Some("other-plugin".to_string());
        let (deps, _state, _dir) = test_deps(vec![user_session, other_session]);
        let ctx = ctx_with(&["session.prompt"]);

        for (session, expected_kind, expected_code) in [
            ("sess-user", "not_owner", codes::FORBIDDEN),
            ("sess-other", "not_owner", codes::FORBIDDEN),
            ("sess-gone", "session_not_found", codes::INVALID_PARAMS),
        ] {
            let err = dispatch(
                &deps,
                &ctx,
                "sessions.turn.send",
                &serde_json::json!({ "session_id": session, "text": "hi" }),
            )
            .await
            .expect_err("must be refused");
            assert_eq!(err.code, expected_code, "{session}");
            assert_eq!(kind(&err), expected_kind, "{session}");
        }
        assert_eq!(
            deps.session_service.prompt_locks_len().await,
            0,
            "an id that was never admitted must not leave a lock-registry entry behind"
        );
    }

    /// #3649: a plugin turn is a turn-starting surface, so it must settle a
    /// disposition under the submission guard instead of forwarding
    /// unconditionally once the guard is its own. `send_prompt` acknowledges
    /// the channel enqueue, so the pre-fix path answered `{}` for a prompt the
    /// agent then refused as `agent_busy`, and the plugin's audit trail
    /// recorded a turn that never ran.
    #[tokio::test]
    #[serial_test::serial]
    async fn turn_send_refuses_a_turn_another_submission_already_started() {
        use std::time::Duration;

        use crate::server::managed::with_managed;
        with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "plugin-turn-race",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                state
                    .instances
                    .write()
                    .await
                    .iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .created_by_plugin = Some("cron".into());
                crate::session::Storage::open_unwatched("test")
                    .unwrap()
                    .update(|rows, _| {
                        rows.iter_mut()
                            .find(|row| row.id == id)
                            .unwrap()
                            .created_by_plugin = Some("cron".into());
                        Ok(())
                    })
                    .unwrap();
                let dir = scope.tempdir();
                let deps = deps_for_state(&state, &dir.path().join("plugin_events.db"), "test");
                let winner = deps.session_service.prompt_submission(&id).await;
                let mut claims = deps.session_service.watch_submission_claims();
                let context = ctx_with(&["session.prompt"]);
                let params = serde_json::json!({ "session_id": id, "text": "hi" });
                let send = dispatch(&deps, &context, "sessions.turn.send", &params);
                tokio::pin!(send);
                assert!(
                    futures_util::poll!(&mut send).is_pending(),
                    "the contender must reach the held submission lock before deciding"
                );
                assert_eq!(claims.try_recv().unwrap(), id);

                deps.session_service
                    .send_turn(
                        &SessionCaller::User,
                        &id,
                        SendTurnRequest {
                            origin_session: None,
                            resume_authority:
                                crate::process::worker_registry::ResumeAuthority::Explicit,
                            resume_reservation: None,
                            text: "the winning turn",
                            attachments: &[],
                            woke_idle_dormant: false,
                            prompt_ids: Vec::new(),
                            synthesized: false,
                            origin: crate::daemon::PromptOrigin::Unknown,
                            no_revive: false,
                        },
                    )
                    .await
                    .unwrap_or_else(|error| panic!("winning Native input refused: {error}"));
                let winning_prompt = live.next_prompt().await;
                assert_eq!(
                    winning_prompt["params"]["prompt"][0]["text"],
                    "the winning turn"
                );
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if deps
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
                .expect("actual Native admission durably opens the winning turn");
                let methods_before = live.native.requests();
                drop(winner);

                let err = tokio::time::timeout(Duration::from_secs(10), send)
                    .await
                    .expect("the RPC must finish once the winner releases the session")
                    .expect_err("a turn that cannot start must not report success");
                assert_eq!(err.code, codes::SERVICE_UNAVAILABLE);
                assert_eq!(kind(&err), "agent_busy");
                assert_eq!(
                    live.native.requests(),
                    methods_before,
                    "nothing may reach the agent behind the running turn"
                );
                assert!(state
                    .session_service
                    .queued_prompts_snapshot(&id)
                    .await
                    .is_empty());
                live.finish_prompt(&winning_prompt, None).await;
            })
        })
        .await;
    }

    /// #3685: ownership is immutable and decided before any live state is
    /// folded, so a session another plugin owns answers `not_owner` whatever
    /// it is doing. Settling the disposition first leaked coarse live state
    /// for a foreign session, and answered a retryable `agent_busy` for a
    /// permanently unauthorized call.
    #[tokio::test]
    async fn turn_send_refuses_a_foreign_session_before_reading_control_history() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut foreign = Instance::new("other-owned", "/tmp/aoe-3685-plugin");
        foreign.id = "sess-3685".into();
        foreign.runtime = crate::session::View::Structured;
        foreign.created_by_plugin = Some("other-plugin".into());
        let (deps, state, _dir) = test_deps(vec![foreign]);

        let ctx = ctx_with(&["session.prompt"]);
        for sql_failure in [false, true] {
            if sql_failure {
                state
                    .acp_event_store
                    .test_conn()
                    .execute_batch("ALTER TABLE acp_events RENAME TO hidden_acp_events")
                    .unwrap();
                state.acp_event_store.control_cache().forget("sess-3685");
                assert!(state
                    .acp_event_store
                    .has_in_flight_main_turn("sess-3685")
                    .is_err());
            }
            let err = dispatch(
                &deps,
                &ctx,
                "sessions.turn.send",
                &serde_json::json!({"session_id":"sess-3685","text":"hi"}),
            )
            .await
            .unwrap_err();
            assert_eq!(kind(&err), "not_owner");
            assert_eq!(err.code, codes::FORBIDDEN);
            assert_eq!(
                state.acp_supervisor.worker_state("sess-3685").await,
                crate::daemon::AcpWorkerState::Absent
            );
        }
        state
            .acp_event_store
            .test_conn()
            .execute_batch("ALTER TABLE hidden_acp_events RENAME TO acp_events")
            .unwrap();
    }

    /// #3686: a parked plugin session is woken by a turn, not refused as
    /// missing. The resume itself fails here (no real agent), which is a
    /// worker error, never `session_not_found`.
    #[tokio::test]
    async fn turn_send_wakes_a_parked_session() {
        let _home = crate::session::test_support::isolate_app_dir();
        type Park = (&'static str, fn(&mut Instance));
        let parks: Vec<Park> = vec![
            ("idle-dormant", |i| i.mark_idle_dormant()),
            ("snoozed", |i| {
                i.snoozed_until =
                    Some(crate::time::Timestamp::now() + crate::time::Duration::hours(1))
            }),
            ("stopped by the user, nothing to clear", |_| {}),
        ];
        for (label, park) in parks {
            let mut parked = Instance::new("parked-owned", "/tmp/aoe-3686-plugin");
            parked.id = "sess-3686".to_string();
            parked.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut parked);
            parked.agent_name = Some("aoe-no-such-agent-3686".to_string());
            parked.created_by_plugin = Some("cron".to_string());
            park(&mut parked);
            let (deps, state, _dir) = test_deps(vec![parked]);
            seed_native_rows(&state).await;
            let ctx = ctx_with(&["session.prompt"]);

            let result = dispatch(
                &deps,
                &ctx,
                "sessions.turn.send",
                &serde_json::json!({ "session_id": "sess-3686", "text": "wake up" }),
            )
            .await;
            if let Err(err) = &result {
                assert_ne!(
                    kind(err),
                    "session_not_found",
                    "{label}: a parked session is resumed, not reported missing: {err:?}"
                );
            }
            let instances = state.instances.read().await;
            let inst = instances.iter().find(|i| i.id == "sess-3686").unwrap();
            assert!(
                !inst.is_idle_dormant() && !inst.is_archived() && !inst.is_snoozed(),
                "{label}: the turn clears the park"
            );
            assert!(inst.last_accessed_at.is_some(), "{label}");
        }
    }

    #[tokio::test]
    async fn turn_send_denies_reviving_a_parked_session_at_the_concurrency_cap() {
        use crate::plugin::automation_policy::MAX_ACTIVE_PLUGIN_SESSIONS;
        let _home = crate::session::test_support::isolate_app_dir();

        // A successful wake clears snoozed/idle-dormant, so neither park kind can be treated as
        // exempt: by the time a later resumability check would see the flag, it is gone. Idle
        // and Stopped have no such flag to clear, but are just as capable of a dead worker.
        type Park = (&'static str, fn(&mut Instance));
        let parks: Vec<Park> = vec![
            ("snoozed", |i| {
                i.snoozed_until =
                    Some(crate::time::Timestamp::now() + crate::time::Duration::hours(1))
            }),
            ("idle-dormant", |i| i.mark_idle_dormant()),
            ("idle", |i| i.status = Status::Idle),
            ("stopped", |i| i.status = Status::Stopped),
        ];
        for (label, park) in parks {
            let mut prior: Vec<Instance> = (0..MAX_ACTIVE_PLUGIN_SESSIONS)
                .map(|n| {
                    let mut i = Instance::new("scheduled", "/tmp/aoe-4120-plugin");
                    i.id = format!("sess-running-{n}");
                    i.created_by_plugin = Some("cron".to_string());
                    i.status = Status::Running;
                    i
                })
                .collect();

            let mut resting = Instance::new("parked-owned", "/tmp/aoe-4120-plugin");
            resting.id = "sess-resting".to_string();
            resting.runtime = crate::session::View::Structured;
            resting.agent_name = Some("aoe-no-such-agent-4120".to_string());
            resting.created_by_plugin = Some("cron".to_string());
            park(&mut resting);
            prior.push(resting);

            let (deps, state, _dir) = test_deps(prior);
            let ctx = ctx_with(&["session.prompt"]);

            let err = match dispatch(
                &deps,
                &ctx,
                "sessions.turn.send",
                &serde_json::json!({ "session_id": "sess-resting", "text": "wake up" }),
            )
            .await
            {
                Err(e) => e,
                Ok(_) => panic!("{label}: reviving into a full plugin quota must be denied"),
            };
            assert_eq!(err.code, codes::RATE_LIMITED, "{label}");
            assert_eq!(kind(&err), "concurrency_limited", "{label}");

            let instances = state.instances.read().await;
            let inst = instances.iter().find(|i| i.id == "sess-resting").unwrap();
            let still_parked = match label {
                "snoozed" => inst.is_snoozed(),
                "idle-dormant" => inst.is_idle_dormant(),
                "idle" => inst.status == Status::Idle,
                "stopped" => inst.status == Status::Stopped,
                _ => unreachable!("unlisted park kind {label}"),
            };
            assert!(
                still_parked,
                "{label}: a denied revival must leave the park in place"
            );
        }
    }

    /// A revival that never reaches `Running` (its worker never comes up, its agent doesn't
    /// exist, ...) must not hold its slot forever: with no background timer to release it,
    /// only the explicit clear on `send_turn`'s own failure stands between this and a leak.
    #[tokio::test]
    async fn turn_send_clears_the_pending_mark_when_the_revival_itself_fails() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut resting = Instance::new("parked-owned", "/tmp/aoe-4120-plugin");
        resting.id = "sess-resting".to_string();
        resting.runtime = crate::session::View::Structured;
        resting.agent_name = Some("aoe-no-such-agent-4120".to_string());
        resting.created_by_plugin = Some("cron".to_string());
        resting.status = Status::Idle;
        let (deps, state, _dir) = test_deps(vec![resting]);
        seed_native_rows(&state).await;
        let ctx = ctx_with(&["session.prompt"]);

        let result = dispatch(
            &deps,
            &ctx,
            "sessions.turn.send",
            &serde_json::json!({ "session_id": "sess-resting", "text": "wake up" }),
        )
        .await;

        let instances = state.instances.read().await;
        let inst = instances.iter().find(|i| i.id == "sess-resting").unwrap();
        match result {
            Err(_) => assert!(
                !inst.plugin_revival_pending,
                "a failed revival must not hold its slot forever"
            ),
            Ok(_) => assert!(
                inst.plugin_revival_pending,
                "a successful revival stays pending until a real status lands"
            ),
        }
    }

    /// One reconciler tick with the cadence-gated passes sitting out.
    #[cfg(unix)]
    async fn reconciler_tick(state: &Arc<crate::server::AppState>) {
        let now = Some(std::time::Instant::now());
        crate::server::acp_reconciler::reconcile_acp_workers(
            state,
            &mut Default::default(),
            &mut crate::server::acp_reconciler::ReapCadence {
                idle: now,
                rate_limit: now,
                terminal_repair: now,
                ..Default::default()
            },
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
        )
        .await;
    }

    fn login_required_queued_message() -> String {
        format!(
            "{}; the message is queued and is delivered after the login",
            crate::session::test_support::login_required("claude")
        )
    }

    /// A message for a stopped sandbox whose `before_start` hook supplies no auth route is
    /// refused for the login and kept, and the hook runs once; a hook that supplies the key
    /// lets the message through to the launch.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_plugin_message_resolves_the_before_start_hook_once() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ]);
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let counter = home.path().join("hook-runs");
        let runs = || {
            std::fs::read_to_string(&counter)
                .map(|r| r.lines().count())
                .unwrap_or(0)
        };
        for (n, (tail, refused)) in [
            ("echo FOO=bar", true),
            ("echo ANTHROPIC_API_KEY=sk-hook", false),
        ]
        .into_iter()
        .enumerate()
        {
            let hook = format!(
                "echo run >> {}; {tail}",
                crate::session::environment::shell_escape(&counter.to_string_lossy())
            );
            crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook])
                .unwrap();
            let _ = std::fs::remove_file(&counter);
            let id = format!("sess-hook-msg-{n}");
            let mut row = Instance::new("login", project.to_str().unwrap());
            row.id = id.clone();
            row.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let (deps, _state, _dir) = test_deps_native(vec![row]).await;

            let result = dispatch(
                &deps,
                &ctx_with(&["session.message"]),
                "sessions.message.send",
                &message_params(&id, "PR #7 was merged"),
            )
            .await;
            if refused {
                let err = result.expect_err("the hook supplies no auth route");
                assert_eq!(kind(&err), "sandbox_login_required");
                assert_eq!(
                    deps.session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .len(),
                    1
                );
            } else if let Err(err) = result {
                assert_ne!(kind(&err), "sandbox_login_required", "{err:?}");
            }
            assert_eq!(runs(), 1, "{tail}: the hook ran once");
        }

        // A hook that fails: its own error, the message kept like a login refusal.
        let hook = format!(
            "echo run >> {}; echo sekret-token >&2; exit 3",
            crate::session::environment::shell_escape(&counter.to_string_lossy())
        );
        crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook]).unwrap();
        let id = "sess-hook-msg-fails".to_string();
        let mut row = Instance::new("login", project.to_str().unwrap());
        row.id = id.clone();
        row.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut row);
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        let (deps, _state, _dir) = test_deps_native(vec![row]).await;
        let err = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &message_params(&id, "PR #7 was merged"),
        )
        .await
        .expect_err("the hook fails");
        assert_eq!(kind(&err), "before_start_hook_failed");
        assert_eq!(err.message, "the before_start hook failed");
        assert!(
            !format!("{err:?}").contains("sekret-token"),
            "no hook output reaches the plugin error"
        );
        let queue = deps.session_service.queued_prompts_snapshot(&id).await;
        assert_eq!(queue.len(), 1, "the message is kept");
        assert_eq!(err.data.as_ref().unwrap()["queued_id"], queue[0].id);
    }

    /// A message for a stopped sandbox that needs the login is kept, and the session
    /// gets it exactly once after the login.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_keeps_plugin_message() {
        use crate::acp::state::Event;
        use crate::server::managed::with_managed;
        use std::os::unix::fs::PermissionsExt as _;
        with_managed(|scope| Box::pin(async move {
        let home = dirs::home_dir().unwrap();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let runtime = scope.tempdir();
        let docker = runtime.path().join("docker");
        let calls = runtime.path().join("calls");
        std::fs::write(&docker, format!(r#"#!/bin/sh
set -eu
case "${{1-}}:${{2-}}" in
    --version:|info:) exit 0 ;;
    container:inspect) echo 'No such container' >&2; exit 1 ;;
    image:inspect) exit 0 ;;
    run:-d) echo run >> {calls}; echo fake-login-container; exit 0 ;;
    exec:-i)
        echo exec >> {calls}
        shift 2
        while [ "$#" -gt 0 ]; do
            case "$1" in -w|-e|--env-file) shift 2 ;; *) break ;; esac
        done
        [ "$1" = fake-login-container ]
        shift
        exec "$@"
        ;;
esac
exit 1
"#, calls = crate::session::environment::shell_escape(calls.to_str().unwrap()))).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _runtime = crate::session::test_support::path_prepended(runtime.path());
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        }).unwrap();
        let project = scope.tempdir();
        let id = "sess-login-msg";
        let mut row = Instance::new("login", project.path().to_str().unwrap());
        row.id = id.to_string();
        row.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut row);
        row.source_profile = "test".into();
        let crate::session::ResumeIntent::Use(sid) = row.resume_intent.clone() else {
            panic!("retained selection missing");
        };
        let shared = crate::session::test_support::sandbox_needing_login(&home, &mut row);
        let state = scope.state.clone();
        state.instances.write().await.push(row);
        crate::server::test_support::seed_native_rows_for_test(&state).await;
        let deps = deps_for_state(&state, &runtime.path().join("plugin_events.db"), "test");
        let service = &deps.session_service;

        let err = dispatch(
            &deps,
            &ctx_with(&["session.message"]),
            "sessions.message.send",
            &message_params(id, "PR #7 was merged"),
        )
        .await
        .expect_err("the login is missing");
        assert_eq!(err.code, codes::FAILED_PRECONDITION);
        assert_eq!(kind(&err), "sandbox_login_required");
        assert_eq!(err.message, login_required_queued_message());
        let queue = service.queued_prompts_snapshot(id).await;
        assert_eq!(
            queue
                .iter()
                .map(|q| (q.text.as_str(), q.origin_plugin.as_deref()))
                .collect::<Vec<_>>(),
            vec![("PR #7 was merged", Some("cron"))]
        );
        assert_eq!(err.data.as_ref().unwrap()["queued_id"], queue[0].id);
        assert!(service.sandbox_login.is_held(id));
        let expected_sid = sid.clone();
        let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let (config, peer) = scope.native_peer(project.path().into(), "claude", "claude", move |request| {
            let result = match request["method"].as_str().unwrap() {
                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                "session/load" => {
                    assert_eq!(request["params"]["sessionId"], expected_sid);
                    serde_json::json!({})
                }
                "session/prompt" => { sent.send(request.clone()).unwrap(); return None; }
                "session/cancel" => return None,
                other => panic!("unexpected ACP method: {other}"),
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        });
        let events = scope.bind_external_launch(id, config);

        crate::session::test_support::write_fake_shared_credential(&shared);
        reconciler_tick(&state).await;
        assert!(!service.sandbox_login.is_held(id));
        assert!(
            !std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .is_empty(),
            "the resume after the login passed the gate"
        );

        let mut resumed = scope.observe_external_resume(id.to_owned(), events).await;
        resumed.ready().await;
        service.drain_queued_prompts_once(id).await;
        service.drain_queued_prompts_once(id).await;
        let request = tokio::time::timeout(std::time::Duration::from_secs(10), prompts.recv())
            .await.expect("the queued turn reaches the resumed Native").unwrap();
        assert_eq!(request["params"]["sessionId"], sid);
        assert_eq!(request["params"]["prompt"][0]["text"], "PR #7 was merged");
        peer.send(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}})).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(resumed.next_event().await.expect("resumed observer"), Event::Stopped { reason, .. } if reason == "prompt_complete") {}
        }).await.unwrap();

        assert!(service.queued_prompts_snapshot(id).await.is_empty());
        let delivered: Vec<(String, Option<String>)> = state
            .acp_event_store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::UserPromptSent {
                    text,
                    origin_plugin,
                    ..
                } => Some((text.clone(), origin_plugin.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            vec![("PR #7 was merged".to_string(), Some("cron".to_string()))]
        );
        assert_eq!(
            peer.requests()
                .iter()
                .filter(|method| *method == "session/prompt")
                .count(),
            1
        );
        })).await;
    }

    /// A kept message whose queue write fails is not reported as queued: the row is removed
    /// again and the plugin is told to retry.
    #[tokio::test]
    async fn a_kept_message_that_cannot_be_saved_is_not_queued() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("login", "/tmp/aoe-login-unsaved");
        row.id = "sess-unsaved".to_string();
        row.runtime = crate::session::View::Structured;
        let (deps, state, _dir) = test_deps(vec![row]);
        let profile = state.instances.read().await[0].source_profile.clone();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &profile,
            vec![state.instances.read().await[0].clone()],
        );
        let failing = crate::server::test_support::fail_session_writes_for_test(&profile);

        let kept = keep_for_login(
            &deps.session_service,
            "sess-unsaved",
            "PR #7 was merged",
            Some("cron"),
            false,
        )
        .await;

        drop(failing);
        let err = kept.expect_err("the failed write is reported");
        assert_eq!(err.message, "the message could not be saved; retry");
        assert!(deps
            .session_service
            .queued_prompts_snapshot("sess-unsaved")
            .await
            .is_empty());
    }

    #[cfg(unix)]
    fn test_loaded_plugin(
        manifest_toml: &str,
        dir: Option<std::path::PathBuf>,
    ) -> crate::plugin::registry::LoadedPlugin {
        crate::plugin::registry::LoadedPlugin {
            manifest: toml::from_str(manifest_toml).unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir,
            manifest_hash: String::new(),
            granted: true,
        }
    }

    #[cfg(unix)]
    fn zeta_acp_plugin(
        dir: &std::path::Path,
        profile_extra: &str,
    ) -> crate::plugin::registry::LoadedPlugin {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/proxy"), "").unwrap();
        test_loaded_plugin(&format!(
            "id = \"acme.zeta\"\nname = \"Zeta\"\nversion = \"1.0.0\"\napi_version = 37\n\
             capabilities = [\"acp.agent.provide\"]\n[[agent_integrations]]\ntool = \"zeta\"\n\
             [agent_integrations.acp]\nid = \"zeta\"\ndisplay_name = \"Zeta\"\nfailure_policy = \"refuse\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\nprotocol_version = 2\nprimitive_schema_version = 4\n\
             [agent_integrations.acp.profile]\n{profile_extra}"
        ), Some(dir.to_path_buf()))
    }

    #[cfg(unix)]
    async fn attach_kept_worker(
        state: &Arc<crate::server::state::AppState>,
        shared: &std::path::Path,
        id: &str,
        tool: &str,
    ) -> (
        Option<std::os::unix::net::UnixListener>,
        Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        crate::session::test_support::write_fake_shared_credential(shared);
        state.session_service.sandbox_login.release(id);
        let live_row = {
            let mut instances = state.instances.write().await;
            // `sandbox_needing_login` made the row a Claude session.
            instances[0].tool = tool.into();
            instances[0].status = crate::session::Status::Idle;
            crate::server::test_support::seed_applied_acp_selection_for_test(&mut instances[0]);
            instances[0].clone()
        };
        crate::server::test_support::seed_native_rows_for_test(state).await;
        let guard = crate::acp::supervisor::test_support::save_agent_record(id, tool, true);
        let mut record = crate::process::worker_registry::load_strict(id)
            .unwrap()
            .unwrap();
        record.control_protocol_version =
            Some(crate::acp::control_protocol::CONTROL_PROTOCOL_VERSION);
        record.runner_identity = crate::process::process_birth_identity(record.pid).unwrap();
        crate::process::worker_registry::save(&record).unwrap();
        let cmds = state
            .acp_supervisor
            .test_insert_native_worker_cmd_recording(&live_row)
            .await;
        state.acp_supervisor.test_publish_worker_attached(id);
        (guard, cmds)
    }

    /// A plugin's kept turn resets with a declared alias, which its message sends as text. The
    /// recording worker cannot finish a reset, so only the missing prompt shows here.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn kept_turn_keeps_plugin_reset_alias_at_drain() {
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_rt, _calls) = crate::session::test_support::failing_container_runtime(home.path());
        let cron = test_loaded_plugin(
            "id = \"cron\"\nname = \"Cron\"\nversion = \"1.0.0\"\napi_version = 36\n\
             capabilities = [\"session.prompt\", \"session.message\"]\n",
            None,
        );
        let _reg = crate::plugin::install_test_registry(vec![cron]);
        let mut declared = crate::acp::agent_profiles::resolve("claude")
            .execution
            .clone();
        declared.clear_aliases.push("/wipe".into());
        for (id, method, cap, params, sent_as_text) in [
            (
                "kept-turn-reset",
                "sessions.turn.send",
                "session.prompt",
                serde_json::json!({"session_id": "kept-turn-reset", "text": "/wipe"}),
                false,
            ),
            (
                "kept-msg-reset",
                "sessions.message.send",
                "session.message",
                message_params("kept-msg-reset", "/wipe"),
                true,
            ),
        ] {
            let mut row = Instance::new("login", &format!("/tmp/aoe-{id}"));
            row.id = id.into();
            row.view = crate::session::View::Structured;
            row.created_by_plugin = Some("cron".into());
            crate::server::test_support::select_retained_for_test(&mut row);
            let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let (deps, state, _dir) = test_deps_native(vec![row]).await;
            let err = dispatch(&deps, &ctx_with(&[cap]), method, &params)
                .await
                .expect_err("needs login");
            assert_eq!(kind(&err), "sandbox_login_required");
            let (_guard, cmds) = attach_kept_worker(&state, &shared, id, "claude").await;
            state
                .acp_supervisor
                .test_pin(id, "claude", declared.clone())
                .await;
            deps.session_service.drain_queued_prompts_once(id).await;
            state.acp_supervisor.test_flush_worker_commands(id).await;
            // Both were delivered, but only the message reached the agent as text.
            let delivered = state.acp_event_store.replay_from(id, 0).unwrap();
            assert!(
                delivered.iter().any(|row| matches!(row.event.as_ref(),
                    crate::acp::Event::UserPromptSent { text, .. } if text == "/wipe")),
                "{id}"
            );
            assert_eq!(
                cmds.lock().unwrap().contains(&"prompt"),
                sent_as_text,
                "{id}"
            );
            crate::process::worker_registry::delete(id).ok();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn kept_turn_checks_initial_mode_when_no_stored_mode() {
        use crate::acp::state::Event;
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_rt, _calls) = crate::session::test_support::failing_container_runtime(home.path());
        let pdir = tempfile::tempdir().unwrap();
        let zeta = || {
            zeta_acp_plugin(pdir.path(),
            "initial_mode = \"start\"\n\
             [[agent_integrations.acp.profile.modes]]\nid = \"start\"\napproval_class = \"unattended\"\n")
        };
        let cron = |caps: &str| {
            test_loaded_plugin(&format!(
            "id = \"cron\"\nname = \"Cron\"\nversion = \"1.0.0\"\napi_version = 36\ncapabilities = [{caps}]\n"
        ), None)
        };
        let id = "kept-turn-no-mode";
        let mut row = Instance::new("login", "/tmp/aoe-kept-turn-no-mode");
        row.id = id.into();
        row.tool = "zeta".into();
        row.view = crate::session::View::Structured;
        row.created_by_plugin = Some("cron".into());
        row.acp_mode_id = None;
        crate::server::test_support::select_retained_for_test(&mut row);
        let shared = crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        let (deps, state, _dir) = test_deps_native(vec![row]).await;
        let _with = crate::plugin::install_test_registry(vec![
            cron("\"session.prompt\", \"session.unattended\""),
            zeta(),
        ]);
        let err = dispatch(
            &deps,
            &ctx_with(&["session.prompt", "session.unattended"]),
            "sessions.turn.send",
            &serde_json::json!({"session_id": id, "text": "nightly"}),
        )
        .await
        .expect_err("needs login");
        assert_eq!(kind(&err), "sandbox_login_required");
        drop(_with);
        let _without =
            crate::plugin::install_test_registry(vec![cron("\"session.prompt\""), zeta()]);
        let (_guard, cmds) = attach_kept_worker(&state, &shared, id, "zeta").await;
        deps.session_service.drain_queued_prompts_once(id).await;
        state.acp_supervisor.test_flush_worker_commands(id).await;
        let events = state.acp_event_store.replay_from(id, 0).unwrap();
        assert!(events.iter().any(|s| matches!(s.event.as_ref(), Event::PromptRejected { reason, .. } if reason == "mode_not_applied")),
            "expected mode_not_applied, cmds={:?}", *cmds.lock().unwrap());
        assert!(
            cmds.lock().unwrap().is_empty(),
            "cmds={:?}",
            *cmds.lock().unwrap()
        );
        crate::process::worker_registry::delete(id).ok();
    }

    /// Fills `id`'s queue to the depth cap.
    async fn fill_queue(service: &Arc<SessionService>, id: &str) {
        for n in 0..crate::server::session_service::MAX_QUEUED_PROMPTS_PER_SESSION {
            service
                .enqueue_prompt(
                    id,
                    format!("fill-{n}"),
                    format!("row {n}"),
                    Vec::new(),
                    None,
                    crate::server::session_service::QueueSender::default(),
                )
                .await
                .expect("the row is queued");
        }
    }

    fn assert_refusal_is_not_a_kept_message(err: &DispatchError, expected_kind: &str) {
        assert_eq!(kind(err), expected_kind);
        assert_ne!(kind(err), "sandbox_login_required");
        assert!(
            !err.message.contains("queued"),
            "a refusal must not claim the message is queued: {}",
            err.message
        );
        assert!(
            err.data
                .as_ref()
                .is_none_or(|d| d.get("queued_id").is_none()),
            "no queued id for a message that was not kept"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn message_send_successfully_revives_stopped_nondormant_native_conversation() {
        use crate::acp::Event;
        use crate::server::managed::with_managed;
        use crate::server::test_support::managed_control_session;
        with_managed(|scope| Box::pin(async move {
                let original = managed_control_session(scope, "plugin-retained", "claude", None).await;
                let state = original.state.clone();
                let sid = original.sid.clone();
                let response_sid = sid.clone();
                let cwd = std::path::PathBuf::from(&state.instances.read().await.iter()
                    .find(|row| row.id == original.client.id).unwrap().project_path);
                let (prompt_tx, mut prompts) = tokio::sync::mpsc::unbounded_channel();
                let (config, native) = scope.native_peer(cwd, "claude", "claude", move |request| {
                    match request["method"].as_str().unwrap() {
                        "initialize" => Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}})),
                        "session/load" => {
                            assert_eq!(request["params"]["sessionId"], response_sid);
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}}))
                        }
                        "session/prompt" => { prompt_tx.send(request.clone()).unwrap(); None }
                        "session/cancel" => None,
                        other => panic!("retained explicit input cannot issue {other}"),
                    }
                });
                let (id, events) = scope.prepare_external_resume(original.client, config).await;
                let storage = crate::session::Storage::open_reference("test").unwrap();
                let mut row = storage.load_instances_complete().unwrap().into_iter().find(|row| row.id == id).unwrap();
                row.idle_dormant_since = None;
                storage.update(|rows, _| { *rows.iter_mut().find(|current| current.id == id).unwrap() = row.clone(); Ok(()) }).unwrap();
                *state.instances.write().await.iter_mut().find(|current| current.id == id).unwrap() = row;
                crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
                let policy_dir = scope.tempdir();
                let deps = deps_for_state(&state, &policy_dir.path().join("plugin_events.db"), "test");
                let result = dispatch(&deps, &ctx_with(&["session.message"]), "sessions.message.send",
                    &message_params(&id, "resume this retained conversation once")).await;
                assert_eq!(result.unwrap(), serde_json::json!({"disposition":"sent","revived":true}));
                let mut resumed = scope.observe_external_resume(id.clone(), events).await;
                let request = tokio::time::timeout(std::time::Duration::from_secs(10), prompts.recv()).await.unwrap().unwrap();
                assert_eq!(request["params"]["sessionId"], sid);
                assert_eq!(request["params"]["prompt"][0]["text"], "resume this retained conversation once");
                native.send(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}})).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        if matches!(resumed.next_event().await.unwrap(), Event::Stopped { reason, .. } if reason == "prompt_complete") { break; }
                    }
                }).await.unwrap();
                let methods = native.requests();
                assert_eq!(methods.iter().filter(|method| *method == "initialize").count(), 1);
                assert_eq!(methods.iter().filter(|method| *method == "session/load").count(), 1);
                assert_eq!(methods.iter().filter(|method| *method == "session/prompt").count(), 1);
                assert!(!methods.iter().any(|method| method == "session/new"));
                let history = state.acp_event_store.replay_from(&id, 0).unwrap();
                assert!(history.iter().any(|stored| matches!(stored.event.as_ref(),
                    Event::AcpSessionAssigned { acp_session_id, connection_ready: true, .. } if acp_session_id == &sid)));
                assert!(!history.iter().any(|stored| matches!(stored.event.as_ref(), Event::AgentStartupError { .. })));
            })).await;
    }

    /// The queue branch of a message to a live, busy session answers a full queue the same
    /// way: refused, not kept.
    #[tokio::test]
    #[serial_test::serial]
    async fn message_send_refuses_a_busy_session_whose_queue_is_full() {
        crate::server::managed::with_managed(|scope| {
            Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "plugin-message-full",
                    "claude",
                    None,
                )
                .await;
                let id = live.id().to_owned();
                let dir = scope.tempdir();
                let deps =
                    deps_for_state(&live.state, &dir.path().join("plugin_events.db"), "test");
                let active = live.start_prompt("the user's turn").await;
                fill_queue(&deps.session_service, &id).await;
                let err = dispatch(
                    &deps,
                    &ctx_with(&["session.message"]),
                    "sessions.message.send",
                    &message_params(&id, "PR #7 was merged"),
                )
                .await
                .expect_err("the queue is full");
                assert_eq!(err.code, codes::RATE_LIMITED);
                assert_refusal_is_not_a_kept_message(&err, "queue_full");
                assert_eq!(
                    deps.session_service
                        .queued_prompts_snapshot(&id)
                        .await
                        .len(),
                    crate::server::session_service::MAX_QUEUED_PROMPTS_PER_SESSION,
                );
                live.finish_prompt(&active, None).await;
            })
        })
        .await;
    }

    /// A plugin-created session whose auto-spawn hit the login gate keeps its pending initial
    /// turn when a later message is refused for the same reason.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_keeps_pending_initial_turn() {
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let cases = [
            ("sessions.message.send", "session.message", Some("cron")),
            ("sessions.turn.send", "session.prompt", Some("cron")),
        ];
        for (n, (method, capability, origin_plugin)) in cases.into_iter().enumerate() {
            let id = format!("sess-login-pending-{n}");
            let mut row = Instance::new("login", "/tmp/aoe-login-pending");
            row.id = id.clone();
            row.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            row.created_by_plugin = Some("cron".to_string());
            row.pending_initial_turn = Some(crate::session::PendingInitialTurn {
                text: "run the nightly task".to_string(),
                attachments: Vec::new(),
                synthesized: false,
                error: None,
                error_code: None,
                id: String::new(),
                origin: crate::daemon::PromptOrigin::Unknown,
                origin_session: None,
                sender: None,
            });
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            let (deps, state, _dir) = test_deps_native(vec![row]).await;
            let service = &deps.session_service;
            // The refused auto-spawn after the create.
            service.sandbox_login.hold(
                &id,
                crate::server::sandbox_login::LaunchOrigin::Unattended,
                &crate::session::test_support::login_required("claude"),
            );

            let params = match method {
                "sessions.turn.send" => serde_json::json!({ "session_id": id, "text": "and then" }),
                _ => message_params(&id, "and then"),
            };
            let err = dispatch(&deps, &ctx_with(&[capability]), method, &params)
                .await
                .expect_err(method);
            assert_eq!(kind(&err), "sandbox_login_required", "{method}");
            assert_eq!(err.message, login_required_queued_message(), "{method}");

            let instances = state.instances.read().await;
            assert_eq!(
                instances[0]
                    .pending_initial_turn
                    .as_ref()
                    .map(|t| t.text.as_str()),
                Some("run the nightly task"),
                "{method}"
            );
            drop(instances);
            let queue = service.queued_prompts_snapshot(&id).await;
            assert_eq!(
                queue
                    .iter()
                    .map(|q| (
                        q.text.as_str(),
                        q.origin_plugin.as_deref(),
                        q.origin_plugin_turn,
                    ))
                    .collect::<Vec<_>>(),
                vec![("and then", origin_plugin, method == "sessions.turn.send")],
                "{method}"
            );
            assert_eq!(
                err.data.as_ref().unwrap()["queued_id"],
                queue[0].id,
                "{method}"
            );
        }
    }

    /// A turn kept for the login keeps its cap reservation: it revives the session after the
    /// login, so further revivals past the cap are still refused.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_queue_keeps_the_revival_reservation() {
        use crate::plugin::automation_policy::MAX_ACTIVE_PLUGIN_SESSIONS;
        let home = crate::session::test_support::isolate_app_dir();
        let _auth = crate::session::test_support::unset_claude_auth_routes();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let rows: Vec<Instance> = (0..=MAX_ACTIVE_PLUGIN_SESSIONS)
            .map(|n| {
                let mut row = Instance::new("login", "/tmp/aoe-login-cap");
                row.id = format!("sess-login-cap-{n}");
                row.runtime = crate::session::View::Structured;
                crate::server::test_support::select_retained_for_test(&mut row);
                row.created_by_plugin = Some("cron".to_string());
                row.mark_idle_dormant();
                crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
                row
            })
            .collect();
        let (deps, state, _dir) = test_deps_native(rows).await;
        let ctx = ctx_with(&["session.prompt"]);

        for n in 0..=MAX_ACTIVE_PLUGIN_SESSIONS {
            let id = format!("sess-login-cap-{n}");
            let err = dispatch(
                &deps,
                &ctx,
                "sessions.turn.send",
                &serde_json::json!({ "session_id": id, "text": "go" }),
            )
            .await
            .expect_err("no turn starts");
            let want = if n < MAX_ACTIVE_PLUGIN_SESSIONS {
                "sandbox_login_required"
            } else {
                "concurrency_limited"
            };
            assert_eq!(kind(&err), want, "turn {n}");
            let queue = deps.session_service.queued_prompts_snapshot(&id).await;
            if n < MAX_ACTIVE_PLUGIN_SESSIONS {
                let [entry] = queue.as_slice() else {
                    panic!("expected exactly one queued turn for {id}");
                };
                assert_eq!(entry.text, "go");
                assert_eq!(err.data.as_ref().unwrap()["queued_id"], entry.id);
            } else {
                assert!(queue.is_empty(), "capacity refusal must not keep the turn");
            }
        }
        let reserved = state
            .instances
            .read()
            .await
            .iter()
            .filter(|i| i.plugin_revival_pending)
            .count();
        assert_eq!(reserved, MAX_ACTIVE_PLUGIN_SESSIONS);
    }

    fn last_turn_params(session: &str) -> Value {
        serde_json::json!({ "session_id": session })
    }

    fn record_events(
        deps: &SessionRpcDeps,
        id: &str,
        first_seq: u64,
        events: impl IntoIterator<Item = crate::acp::state::Event>,
    ) {
        use crate::acp::{event_sender::EventMetadata, state::Event};
        for (i, event) in events.into_iter().enumerate() {
            let metadata = match &event {
                Event::UserPromptSent { .. } | Event::Stopped { .. } => EventMetadata::host(&event),
                Event::ThinkingStarted => crate::server::test_support::sql_projection_metadata(),
                _ => EventMetadata::history(),
            };
            deps.session_service
                .acp_event_store
                .record(id, first_seq + i as u64, &event, &metadata)
                .expect("record");
        }
    }

    fn structured(id: &str) -> Instance {
        let mut inst = Instance::new("structured", "/tmp/aoe-last-turn-project");
        inst.id = id.to_string();
        inst.runtime = crate::session::View::Structured;
        inst.agent_name = Some("claude".to_string());
        inst
    }

    #[tokio::test]
    async fn last_turn_get_needs_its_own_capability() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        for caps in [
            &["session.read", "session.message", "session.prompt"][..],
            &[][..],
        ] {
            let err = dispatch(
                &deps,
                &ctx_with(caps),
                "sessions.last_turn.get",
                &last_turn_params("s"),
            )
            .await
            .expect_err("only session.transcript.read grants the transcript");
            assert_eq!(err.code, codes::FORBIDDEN);
            assert_eq!(kind(&err), "capability_missing");
        }
    }

    #[tokio::test]
    async fn last_turn_get_returns_the_last_clean_turn_and_whether_work_is_open() {
        use crate::acp::state::Event;
        let (deps, _state, _dir) = test_deps(vec![structured("s-1")]);
        let prompt = |text: &str| Event::UserPromptSent {
            text: text.into(),
            attachments: Vec::new(),
            prompt_id: None,
            merged_prompt_ids: Vec::new(),
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let chunk = |text: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: None,
        };
        let stopped = |reason: &str| Event::Stopped {
            reason: reason.into(),
            initiator: None,
        };
        record_events(
            &deps,
            "s-1",
            1,
            [
                prompt("fix it"),
                chunk("Fixed. Should I push?"),
                stopped("prompt_complete"),
            ],
        );
        let ctx = ctx_with(&["session.transcript.read"]);
        let params = last_turn_params("s-1");
        let call = || dispatch(&deps, &ctx, "sessions.last_turn.get", &params);

        let first = call().await.expect("completed turn");
        assert_eq!(first["turn_id"], "3");
        assert_eq!(first["text"], "Fixed. Should I push?");
        assert_eq!(first["truncated"], false);
        assert_eq!(first["mid_turn"], false);
        crate::time::Timestamp::parse_rfc3339(first["at"].as_str().unwrap()).expect("RFC 3339");

        // Admission opens the new turn; the previous completed one is still returned.
        record_events(&deps, "s-1", 4, [prompt("yes"), Event::ThinkingStarted]);
        let busy = call().await.expect("completed turn");
        assert_eq!(busy["turn_id"], "3");
        assert_eq!(busy["mid_turn"], true);
    }

    fn pane(id: &str) -> Instance {
        // An existing directory, because resolving a declared agent reads the row's config.
        static PROJECT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let project = PROJECT.get_or_init(|| tempfile::tempdir().expect("project dir"));
        let mut inst = Instance::new("pane", &project.path().to_string_lossy());
        inst.id = id.to_string();
        inst
    }

    /// A pane row whose tool the declaring plugin provides, so that plugin owns its transcript.
    fn declared_pane(id: &str) -> Instance {
        let mut inst = pane(id);
        inst.tool = "pane".to_string();
        inst
    }

    /// The plugin these tests act as, declaring the tool a `declared_pane()` row uses, so it
    /// owns the row's transcript.
    fn declaring_registry() -> crate::plugin::TestRegistryGuard {
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
            r#"
id = "cron"
name = "Cron"
version = "1.0.0"
api_version = 44
[[agent_integrations]]
tool = "pane"
command = "pane-cli"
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

    fn append_params(session: &str, turn: &str, entries: serde_json::Value) -> Value {
        serde_json::json!({ "session_id": session, "turn_id": turn, "entries": entries })
    }

    #[tokio::test]
    async fn transcript_append_needs_its_own_capability() {
        let (deps, _state, _dir) = test_deps(Vec::new());
        let params = append_params(
            "s",
            "turn-1",
            serde_json::json!([{"kind": "agent", "text": "hi"}]),
        );
        for caps in [
            &["session.read", "session.message", "session.transcript.read"][..],
            &[][..],
        ] {
            let err = dispatch(
                &deps,
                &ctx_with(caps),
                "sessions.transcript.append",
                &params,
            )
            .await
            .expect_err("only session.transcript.provide grants an append");
            assert_eq!(err.code, codes::FORBIDDEN);
            assert_eq!(kind(&err), "capability_missing");
        }
    }

    /// A turn belongs to the plugin that provides the row's agent. Another holder of the grant
    /// must not take the turn id the integrating plugin's own turn would use.
    #[tokio::test]
    async fn transcript_append_refuses_a_plugin_that_does_not_provide_the_agent() {
        let _registry = declaring_registry();
        let (deps, _state, _dir) = test_deps(vec![declared_pane("pane")]);
        let ctx = ctx_as("other", &["session.transcript.provide"]);
        let err = dispatch(
            &deps,
            &ctx,
            "sessions.transcript.append",
            &append_params(
                "pane",
                "turn-1",
                serde_json::json!([{"kind": "agent", "text": "hi"}]),
            ),
        )
        .await
        .expect_err("only the declaring plugin may append");
        assert_eq!(kind(&err), "plugin_not_declaring");
        assert_eq!(
            deps.session_service
                .acp_event_store
                .highest_seq("pane")
                .unwrap(),
            0
        );
    }

    /// The handoff deletes the old topic before it clears the durable intent. Reuse that
    /// cleanup and the native commit while holding the same instance lock as the driver.
    async fn settle_transcript_handoff(state: &Arc<crate::server::AppState>, id: &str) {
        let _fence = state.instance_lock(id).await.lock_owned().await;
        let (state, id) = (state.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || {
            crate::server::api::sessions::forget_structured_topic(&state, &id, true).unwrap();
            let native =
                crate::server::session_store::NativeSessionStore::open(state, "default", None)
                    .unwrap();
            (&native as &dyn crate::session::SessionStore)
                .update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .terminal_handoff = None;
                    Ok(())
                })
                .unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn transcript_append_waits_until_terminal_handoff_cleanup_settles() {
        use crate::session::TerminalHandoffStage;
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = declaring_registry();
        let stages = [
            ("launch-owed", TerminalHandoffStage::TerminalLaunchOwed),
            ("cleanup-owed", TerminalHandoffStage::ProjectionCleanupOwed),
        ];
        let rows = stages
            .iter()
            .map(|(id, stage)| {
                let mut row = declared_pane(id);
                let mut intent = crate::session::test_support::launch_owed_handoff(&row);
                intent.stage = *stage;
                row.terminal_handoff = Some(Box::new(intent));
                row
            })
            .collect();
        let (deps, state, _dir) = test_deps_native(rows).await;
        let ctx = ctx_with(&["session.transcript.provide"]);
        for (id, _) in stages {
            record_events(&deps, id, 1, [Event::ThinkingStarted]);
            state.acp_supervisor.observe_stored_seq(id, 1);
            let mut frames = state.acp_events_tx.subscribe();
            let params = append_params(
                id,
                "same-turn",
                serde_json::json!([{"kind": "agent", "text": "hi"}]),
            );
            let refused = dispatch(&deps, &ctx, "sessions.transcript.append", &params)
                .await
                .expect_err("an acknowledged turn would be erased by cleanup");
            assert_eq!(refused.code, codes::FAILED_PRECONDITION);
            assert_eq!(kind(&refused), "handoff_pending");
            assert_eq!(
                state.acp_event_store.highest_seq(id).unwrap(),
                1,
                "the former topic must not gain a turn"
            );
            assert!(
                frames.try_recv().is_err(),
                "a refused turn must not publish"
            );
            settle_transcript_handoff(&state, id).await;
            assert_eq!(state.acp_event_store.highest_seq(id).unwrap(), 0);
            let retried = dispatch(&deps, &ctx, "sessions.transcript.append", &params)
                .await
                .unwrap();
            assert_eq!(retried["appended"], true);
            assert_eq!(
                state.acp_event_store.highest_seq(id).unwrap(),
                retried["last_seq"].as_u64().unwrap()
            );
            let published: Vec<_> = std::iter::from_fn(|| frames.try_recv().ok())
                .map(|frame| frame.seq)
                .collect();
            assert_eq!(
                published,
                (1..=retried["last_seq"].as_u64().unwrap()).collect::<Vec<_>>()
            );
            let duplicate = dispatch(&deps, &ctx, "sessions.transcript.append", &params)
                .await
                .unwrap();
            assert_eq!(
                duplicate,
                serde_json::json!({"appended": false, "last_seq": 0})
            );
            assert!(frames.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn transcript_append_records_a_pane_turn_once() {
        let _registry = declaring_registry();
        let (deps, state, _dir) = test_deps(vec![declared_pane("pane"), structured("worker")]);
        let ctx = ctx_with(&["session.transcript.provide"]);
        // Subscribed before the append, as a Client streaming the session is.
        let mut frames = state.acp_events_tx.subscribe();
        let params = append_params(
            "pane",
            "turn-1",
            serde_json::json!([
                {"kind": "agent", "text": "reading the file"},
                {"kind": "tool", "id": "t1", "name": "Read", "content": "ok"},
                {"kind": "tool", "id": "t2", "name": "Bash", "content": "done"},
                {"kind": "agent", "text": "done"},
            ]),
        );
        let first = dispatch(&deps, &ctx, "sessions.transcript.append", &params)
            .await
            .expect("first append");
        assert_eq!(first["appended"], true, "{first}");
        let last_seq = first["last_seq"].as_u64().unwrap();
        assert!(last_seq > 0, "{first}");

        let mut published = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            if frame.session_id == "pane" {
                published.push((frame.seq, frame.event.clone()));
            }
        }
        assert_eq!(
            published.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (1..=last_seq).collect::<Vec<_>>(),
            "the whole committed block reaches a live subscriber"
        );
        assert!(
            matches!(&*published[0].1, Event::AgentMessageChunk { .. }),
            "the block starts with the turn's first entry"
        );
        assert!(
            matches!(&*published.last().unwrap().1, Event::Stopped { .. }),
            "the block ends with the turn boundary"
        );

        // The same turn again adds nothing, and re-publishes nothing.
        let again = dispatch(&deps, &ctx, "sessions.transcript.append", &params)
            .await
            .expect("repeat append");
        assert_eq!(again["appended"], false, "{again}");
        assert_eq!(again["last_seq"], 0, "{again}");
        assert!(
            frames.try_recv().is_err(),
            "a refused duplicate must not reach subscribers"
        );

        // A worker runtime records its own transcript, so the feed refuses it.
        let err = dispatch(
            &deps,
            &ctx,
            "sessions.transcript.append",
            &append_params(
                "worker",
                "turn-1",
                serde_json::json!([{"kind": "agent", "text": "x"}]),
            ),
        )
        .await
        .expect_err("a worker owns its own log");
        assert_eq!(kind(&err), "worker_runtime");

        // The appended turn reads back as a completed turn.
        let read = dispatch(
            &deps,
            &ctx_with(&["session.transcript.read"]),
            "sessions.last_turn.get",
            &last_turn_params("pane"),
        )
        .await
        .expect("last turn");
        let text = read["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("reading the file\n\ndone"),
            "each agent entry keeps its own message boundary: {read}"
        );
    }
}
