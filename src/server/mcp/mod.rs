//! Model Context Protocol server hosted on the daemon's router at `/mcp`.
//!
//! Tool handlers call the same in-process code as the HTTP handlers. Auth, host
//! and origin checks come from the router's middleware, not from `rmcp`.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use rmcp::{
    handler::server::{
        router::tool::ToolRouter,
        wrapper::{Json, Parameters},
    },
    model::{
        CallToolResult, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::api::sessions::{confined_row, list_sessions_envelope, SessionFilter, SessionsView};
use super::auth::{AuthenticatedCallerSession, ScopedMcpCaller};
use super::state::AppState;
use crate::daemon::SessionResponse;
use crate::plugin::mcp_serve::AOE_SERVER_KEY;
use crate::session::mcp::mcp_toggle;
use crate::session::mcp::tool_policy::ServerToolPolicy;
use crate::session::SessionScope;

mod control;
pub(in crate::server) mod reach;
pub(crate) mod relink;
pub(crate) mod requests;
mod scope;
mod wait;

#[derive(Debug, Default, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum StateFilter {
    /// Sessions that are neither archived nor trashed.
    #[default]
    Live,
    /// Every session, including archived and trashed ones.
    All,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListSessionsParams {
    /// Which sessions to return. Defaults to `live`.
    #[serde(default)]
    state: StateFilter,
    /// Only sessions in this group path or beneath it.
    group: Option<String>,
    /// Only direct children of the session with this id.
    children_of: Option<String>,
}

/// `whoami`'s result. MCP 2025-06-18 requires an object for `outputSchema` and
/// `structuredContent`, so the optional session is a field rather than the whole result.
#[derive(Debug, Serialize, JsonSchema)]
struct WhoAmI {
    /// The calling session, or null when the caller is not a session AoE launched.
    session: Option<SessionResponse>,
    /// How far the caller's aoe tools reach (`tree`, `profile` or `full`); null without a session.
    mcp_access: Option<aoe_daemon_client::McpAccess>,
}

#[derive(Clone)]
struct McpServer {
    state: Arc<AppState>,
    tool_router: ToolRouter<Self>,
}

#[rmcp::tool_router]
impl McpServer {
    fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            tool_router: Self::tool_router()
                + Self::control_router()
                + Self::wait_router()
                + Self::requests_router(),
        }
    }

    #[rmcp::tool(
        annotations(read_only_hint = true),
        description = "List sessions, in the same shape as `GET /api/sessions`. A session \
            credential lists the sessions its `mcp.access` level reaches: at `tree` itself, its \
            descendants and its siblings (`children_of` set to its own id lists only its direct \
            children, and set to its parent lists its siblings)."
    )]
    async fn list_sessions(
        &self,
        Parameters(params): Parameters<ListSessionsParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<SessionsView>, rmcp::ErrorData> {
        let mut filter = SessionFilter {
            scope: Some(match params.state {
                StateFilter::Live => SessionScope::Live,
                StateFilter::All => SessionScope::All,
            }),
            group: params.group,
            children_of: params.children_of,
            ids: None,
            profile: None,
        };
        let mut confined = None;
        if let Some(caller) = scoped_caller_id(&context) {
            let reach = self.reach_of(&caller).await;
            if reach.level != aoe_daemon_client::McpAccess::Full {
                confined = Some(caller);
                let instances = self.state.instances.read().await;
                filter.ids = Some(
                    instances
                        .iter()
                        .filter(|i| reach.reaches(&instances, &i.id))
                        .map(|i| (i.source_profile.clone(), i.id.clone()))
                        .collect(),
                );
            }
        }
        list_sessions_envelope(&self.state, filter)
            .await
            .map(|view| {
                Json(match confined {
                    Some(caller) => view.confined(caller),
                    None => view,
                })
            })
            .map_err(|_| rmcp::ErrorData::internal_error("Session snapshot unavailable", None))
    }

    #[rmcp::tool(
        annotations(read_only_hint = true),
        description = "`{session}`: the calling session, or null when the caller is not a session AoE launched."
    )]
    async fn whoami(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<WhoAmI>, rmcp::ErrorData> {
        let Some(id) = caller_session_id(&context) else {
            return Ok(Json(WhoAmI {
                session: None,
                mcp_access: None,
            }));
        };
        let session = self
            .state
            .runtime
            .publish(&self.state)
            .await
            .map_err(|_| rmcp::ErrorData::internal_error("Session snapshot unavailable", None))?
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .cloned();
        let mcp_access = if session.is_none() {
            None
        } else if scoped_caller_id(&context).is_some() {
            Some(self.reach_of(&id).await.level)
        } else {
            Some(aoe_daemon_client::McpAccess::Full)
        };
        let session = match mcp_access {
            Some(aoe_daemon_client::McpAccess::Full) => session,
            _ => session.map(|row| confined_row(&row, &id).into_owned()),
        };
        Ok(Json(WhoAmI {
            session,
            mcp_access,
        }))
    }
}

#[rmcp::tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("aoe", env!("CARGO_PKG_VERSION")))
            .with_instructions("Read, create and drive Agent of Empires sessions.")
    }

    /// `send_to_parent` is listed only to a caller session with a live parent.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let mut tools = self.tool_router.list_all();
        if self.caller_parent(&context).await.is_none() {
            tools.retain(|tool| tool.name != "send_to_parent");
        }
        if scoped_caller_id(&context).is_some() {
            tools.retain(|tool| scope::tool_listed_to_scoped(&tool.name));
        }
        if let Some(caller) = scoped_caller_id(&context) {
            let policy = tool_policy(&self.state, Some(&caller), AOE_SERVER_KEY).await;
            tools.retain(|tool| policy.allows(&tool.name, read_only_hint(tool)));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    /// A session never answers its own approvals, whatever its credential. A caller holding
    /// only its scoped credential is then confined to what its access level reaches.
    async fn call_tool(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        if matches!(request.name.as_ref(), "approve" | "list_approvals") {
            let own = caller_session_id(&context);
            let target = request
                .arguments
                .as_ref()
                .and_then(|args| args.get("session_id"))
                .and_then(|id| id.as_str());
            if own.is_some() && own.as_deref() == target {
                return Ok(tool_error(
                    "out_of_scope",
                    "A session cannot list or answer its own approvals.",
                )
                .into());
            }
        }
        if let Some(caller) = scoped_caller_id(&context) {
            if let Some(refusal) = self.scope_refusal(&caller, &mut request).await {
                return Ok(refusal.into());
            }
            let policy = tool_policy(&self.state, Some(&caller), AOE_SERVER_KEY).await;
            let read_only = self.tool_router.get(&request.name).and_then(read_only_hint);
            if !policy.allows(&request.name, read_only) {
                return Ok(tool_error("tool_off", off_text(&policy)).into());
            }
        }
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(call).await
    }

    /// Per-request metadata is required, so no version that negotiates through `initialize` can
    /// be advertised: its ordinary calls would be refused.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::LATEST])
    }
}

/// The `aoe` tools a Session's credential can use.
pub(super) fn session_tools(state: Arc<AppState>) -> Vec<rmcp::model::Tool> {
    let mut tools = McpServer::new(state).tool_router.list_all();
    tools.retain(|tool| scope::tool_listed_to_scoped(&tool.name));
    tools
}

/// Why `policy` refused a call.
pub(super) fn off_text(policy: &ServerToolPolicy) -> &'static str {
    if policy.unreadable {
        "AoE could not read its MCP switch settings, so this tool is off until they are fixed."
    } else {
        "This tool is switched off by an MCP tool setting."
    }
}

pub(super) fn read_only_hint(tool: &rmcp::model::Tool) -> Option<bool> {
    tool.annotations.as_ref()?.read_only_hint
}

/// The tool switches in effect for server `key` in `session`, or the global ones without a
/// session. Read per request, so a change applies to a running Session. The Session's own
/// switches come from its live row; without one, nothing but `whoami` and `send_to_parent` is on.
pub(super) async fn tool_policy(
    state: &AppState,
    session: Option<&str>,
    key: &str,
) -> ServerToolPolicy {
    let row = match session {
        Some(id) => state
            .instances
            .read()
            .await
            .iter()
            .find(|inst| inst.id == id)
            .map(|inst| {
                (
                    inst.source_profile.clone(),
                    (!inst.scratch).then(|| PathBuf::from(inst.project_registry_path())),
                    inst.mcp_toggles.clone(),
                    inst.mcp_tool_toggles.clone(),
                )
            }),
        None => None,
    };
    let (known, key) = (session.is_some(), key.to_string());
    tokio::task::spawn_blocking(move || match row {
        Some((profile, project, toggles, tools)) => {
            mcp_toggle::load_toggle_layers(&toggles, Some(&profile), project.as_deref())
                .with_session_tools(&tools)
                .tool_policy(&key)
        }
        None if !known => mcp_toggle::global_toggle_layers().tool_policy(&key),
        None => mcp_toggle::OwnedToggleLayers {
            unreadable: true,
            ..Default::default()
        }
        .tool_policy(&key),
    })
    .await
    .unwrap_or_else(|_| ServerToolPolicy {
        read: false,
        write: false,
        tools: Default::default(),
        unreadable: true,
    })
}

/// Only `mcp.json` servers have switches, as at launch. With an unreadable `mcp.json` any name
/// may be one.
pub(super) async fn has_switches(state: &AppState, session: &str, server: &str) -> bool {
    let profile = state
        .instances
        .read()
        .await
        .iter()
        .find(|inst| inst.id == session)
        .map(|inst| inst.source_profile.clone());
    let server = server.to_string();
    tokio::task::spawn_blocking(move || {
        crate::session::mcp::mcp_model::readable_server_names(profile.as_deref())
            .is_none_or(|names| names.contains(&server))
    })
    .await
    .unwrap_or(true)
}

/// The session that made this request with its session credential, if any.
fn caller_session_id(context: &RequestContext<RoleServer>) -> Option<String> {
    context
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<AuthenticatedCallerSession>())
        .map(|AuthenticatedCallerSession(id)| id.clone())
}

/// The session that made this request with its scoped credential, which confines it to what its
/// access level reaches. `None` for every other caller.
fn scoped_caller_id(context: &RequestContext<RoleServer>) -> Option<String> {
    let parts = context.extensions.get::<axum::http::request::Parts>()?;
    parts.extensions.get::<ScopedMcpCaller>()?;
    parts
        .extensions
        .get::<AuthenticatedCallerSession>()
        .map(|AuthenticatedCallerSession(id)| id.clone())
}

/// A tool error the model can read and act on: `isError` with a stable `code`.
fn tool_error(code: &str, message: impl Into<String>) -> CallToolResult {
    CallToolResult::structured_error(serde_json::json!({
        "code": code,
        "message": message.into(),
    }))
}

/// `/mcp` has no read-only layer, so each mutating tool refuses here, in the HTTP wording.
fn read_only_refusal(state: &AppState) -> Option<CallToolResult> {
    state
        .read_only
        .then(|| tool_error("read_only", super::api::READ_ONLY_MESSAGE))
}

pub(super) fn service(
    state: Arc<AppState>,
) -> StreamableHttpService<impl ServerHandler, NeverSessionManager> {
    StreamableHttpService::new(
        move || Ok(McpServer::new(state.clone())),
        Arc::default(),
        stateless_config().with_stateless_protocol_metadata_required(true),
    )
}

/// Stateless JSON replies; host and origin checks belong to the router's middleware.
/// Shared with the plugin endpoints: options only `/mcp` needs go on [`service`], not here.
pub(super) fn stateless_config() -> StreamableHttpServerConfig {
    // `rmcp` reads the body itself, so the router's `DefaultBodyLimit` does not apply.
    StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .disable_allowed_hosts()
        .with_max_request_body_bytes(1024 * 1024)
}

#[cfg(test)]
mod tests;
