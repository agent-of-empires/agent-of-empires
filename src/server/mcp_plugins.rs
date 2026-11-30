//! Daemon endpoints `/mcp/plugins/{plugin}/{server}` behind which plugins serve MCP servers.

use std::sync::Arc;
use std::time::Duration;

use aoe_plugin_api::{is_valid_mcp_server_name, PluginManifest, MCP_SERVE_CAPABILITY};
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ResultType, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::{
    session::never::NeverSessionManager, StreamableHttpService,
};
use rmcp::{ErrorData, ServerHandler};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::auth::AuthenticatedPluginCaller;
use super::state::AppState;
use crate::plugin::worker_call::WorkerCall;
use crate::plugin::worker_requests::{CallTicket, WorkerRef, WorkerRequestError};

/// The route service for `/mcp/plugins/{plugin}/{server}`: the MCP transport answers every
/// method itself.
pub(super) fn service(state: Arc<AppState>) -> axum::routing::MethodRouter {
    axum::routing::any(plugin_endpoint).with_state(state)
}

/// Ceiling for one forwarded request. The daemon keeps no per-server state, so the worker
/// enforces any tighter limit itself.
pub const MCP_SERVE_CALL_TIMEOUT: Duration = Duration::from_millis(600_000);
/// How long a request waits for a worker that is not running yet, so a plugin whose worker
/// is gone fails fast instead of holding the call for the whole ceiling.
pub const MCP_SERVE_START_WAIT: Duration = Duration::from_secs(5);
const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
const CALL_FAILED_TEXT: &str = "The plugin MCP server could not complete this call.";
const LIST_FAILED_TEXT: &str = "The plugin MCP server is unavailable.";

/// Serves `/mcp/plugins/{plugin}/{server}`. Plugin and server come from the authenticated
/// caller, which auth parsed from the raw path, never from a percent-decoded `Path`.
pub(super) async fn plugin_endpoint(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<AuthenticatedPluginCaller>>,
    request: Request,
) -> Response {
    let Some(Extension(caller)) = caller else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let manifest_hash = if is_valid_mcp_server_name(&caller.server) {
        let registry = crate::plugin::registry();
        serves_mcp(
            registry
                .active()
                .map(|p| (&p.manifest, p.manifest_hash.as_str())),
            &caller.plugin,
        )
    } else {
        None
    };
    let Some(manifest_hash) = manifest_hash else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(host) = state.plugin_host.clone() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    forward(host, caller, manifest_hash, request).await
}

/// The manifest hash of `plugin` when it is among `manifests` and declares `mcp.serve`; the
/// endpoint's requests go only to a worker launched from that manifest.
fn serves_mcp<'a>(
    mut manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    plugin: &str,
) -> Option<String> {
    manifests
        .find(|(m, _)| {
            m.id.as_str() == plugin
                && m.capabilities
                    .iter()
                    .any(|c| c.as_str() == MCP_SERVE_CAPABILITY)
        })
        .map(|(_, hash)| hash.to_string())
}

async fn forward(
    worker: Arc<dyn WorkerCall>,
    caller: AuthenticatedPluginCaller,
    manifest_hash: String,
    request: Request,
) -> Response {
    let handler = PluginServerHandler {
        worker,
        caller: Arc::new(caller),
        manifest_hash: Arc::from(manifest_hash),
    };
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(NeverSessionManager::default()),
        super::mcp::stateless_config(),
    );
    service.handle(request).await.map(axum::body::Body::new)
}

/// A result the handler parses from worker JSON.
trait WorkerResult: DeserializeOwned {
    fn result_type(&mut self) -> &mut Option<ResultType>;
}

impl WorkerResult for ListToolsResult {
    fn result_type(&mut self) -> &mut Option<ResultType> {
        &mut self.result_type
    }
}

impl WorkerResult for CallToolResult {
    fn result_type(&mut self) -> &mut Option<ResultType> {
        &mut self.result_type
    }
}

#[derive(Clone)]
struct PluginServerHandler {
    worker: Arc<dyn WorkerCall>,
    caller: Arc<AuthenticatedPluginCaller>,
    /// The manifest the endpoint was admitted under.
    manifest_hash: Arc<str>,
}

/// Why a forwarded request failed. Only the category is logged: the worker's own error text
/// never reaches aoe logs or the client.
enum Failure {
    Worker(WorkerRequestError),
    TooLarge,
    Malformed,
    Cancelled,
}

impl Failure {
    fn category(&self) -> &'static str {
        match self {
            Self::Worker(WorkerRequestError::NoWorker) => "no_worker",
            Self::Worker(WorkerRequestError::Timeout) => "timeout",
            Self::Worker(WorkerRequestError::WorkerGone) => "worker_gone",
            Self::Worker(WorkerRequestError::MethodNotFound) => "method_not_found",
            Self::Worker(WorkerRequestError::Rejected) => "rejected",
            Self::Worker(WorkerRequestError::Superseded) => "superseded",
            Self::Worker(WorkerRequestError::QueueFull) => "queue_full",
            Self::TooLarge => "too_large",
            Self::Malformed => "malformed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl PluginServerHandler {
    fn params(&self, extra: Value) -> Value {
        let mut params = json!({
            "server": self.caller.server,
            "session_id": self.caller.session,
        });
        if let (Some(params), Value::Object(extra)) = (params.as_object_mut(), extra) {
            params.extend(extra);
        }
        params
    }

    async fn request<T: WorkerResult>(
        &self,
        method: &'static str,
        params: Value,
        context: &RequestContext<RoleServer>,
    ) -> Result<T, Failure> {
        let result = self.exchange(method, params, context).await;
        let (plugin, server) = (&self.caller.plugin, &self.caller.server);
        match &result {
            Ok(_) => {}
            Err(Failure::Cancelled) => {
                tracing::debug!(target: "plugin.mcp", %plugin, %server, method, "plugin MCP request cancelled");
            }
            Err(failure) => tracing::warn!(
                target: "plugin.mcp",
                %plugin,
                %server,
                method,
                failure = failure.category(),
                "plugin MCP request failed"
            ),
        }
        result
    }

    async fn exchange<T: WorkerResult>(
        &self,
        method: &'static str,
        params: Value,
        context: &RequestContext<RoleServer>,
    ) -> Result<T, Failure> {
        let plugin = self.caller.plugin.as_str();
        // The ticket's envelope id is what the worker sees, so `mcp.cancel` names this request
        // unambiguously, and the ticket records which worker instance received it.
        let ticket = self.worker.new_ticket();
        let call = self.worker.call_as(
            &ticket,
            WorkerRef {
                plugin_id: plugin,
                manifest_hash: &self.manifest_hash,
            },
            method,
            params,
            MCP_SERVE_START_WAIT,
            MCP_SERVE_CALL_TIMEOUT,
        );
        let reply = tokio::select! {
            reply = call => reply,
            // rmcp cancels the context when the HTTP client goes away mid-request.
            () = context.ct.cancelled() => {
                self.cancel(&ticket).await;
                return Err(Failure::Cancelled);
            }
        };
        if matches!(reply, Err(WorkerRequestError::Timeout)) {
            self.cancel(&ticket).await;
        }
        let value = reply.map_err(Failure::Worker)?;
        if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > MAX_RESULT_BYTES) {
            return Err(Failure::TooLarge);
        }
        let mut result: T = serde_json::from_value(value).map_err(|_| Failure::Malformed)?;
        // 2026-07-28 clients require `resultType`; rmcp strips `complete` for older peers. The
        // handler only serves complete results, so any other worker value is malformed.
        let result_type = result.result_type();
        if result_type.as_ref().is_some_and(|t| !t.is_complete()) {
            return Err(Failure::Malformed);
        }
        *result_type = Some(ResultType::COMPLETE);
        Ok(result)
    }

    /// Tells the worker instance that received the call to drop it; nothing is sent when the
    /// call was never queued or that instance has ended.
    async fn cancel(&self, ticket: &CallTicket) {
        let params = self.params(json!({"request_id": ticket.id()}));
        self.worker.notify_sent(ticket, "mcp.cancel", params).await;
    }
}

impl ServerHandler for PluginServerHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(self.caller.server.clone(), env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let params = match request.and_then(|r| r.cursor) {
            Some(cursor) => self.params(json!({"cursor": cursor})),
            None => self.params(json!({})),
        };
        self.request("mcp.tools.list", params, &context)
            .await
            .map_err(|_| ErrorData::internal_error(LIST_FAILED_TEXT, None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let params = self.params(json!({
            "name": request.name,
            "arguments": request.arguments.unwrap_or_default(),
        }));
        let result = self
            .request::<CallToolResult>("mcp.tools.call", params, &context)
            .await
            .unwrap_or_else(|_| CallToolResult::error(vec![ContentBlock::text(CALL_FAILED_TEXT)]));
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::Extension;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::any;
    use futures_util::future::BoxFuture;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;
    use tower::ServiceExt;

    use super::*;
    use crate::plugin::worker_requests::WorkerRequestError;
    use crate::server::auth::auth_middleware;
    use crate::server::session_credential::McpSessionSecret;
    use crate::server::test_helpers::vecs;
    use crate::server::test_support;
    use crate::session::Instance;

    const TOKEN: &str = "plugin-endpoint-test-token";
    const ENDPOINT: &str = "/mcp/plugins/plug/srv";
    const DEADLINE: Duration = Duration::from_secs(10);

    /// Reports the stamped caller; no caller (a malformed path the router still matched) is a 404
    /// like the real handler.
    async fn probe(
        caller: Option<Extension<AuthenticatedPluginCaller>>,
    ) -> (StatusCode, axum::Json<Value>) {
        match caller {
            Some(Extension(c)) => (
                StatusCode::OK,
                axum::Json(json!({
                    "plugin": c.plugin,
                    "server": c.server,
                    "session": c.session,
                })),
            ),
            None => (StatusCode::NOT_FOUND, axum::Json(Value::Null)),
        }
    }

    fn build_state(
        prior: Vec<Instance>,
        token: Option<&str>,
    ) -> (Arc<AppState>, Arc<McpSessionSecret>) {
        build_state_with(prior, token, |_| {})
    }

    /// [`build_state`], with `configure` applied before the state is shared.
    fn build_state_with(
        prior: Vec<Instance>,
        token: Option<&str>,
        configure: impl FnOnce(&mut AppState),
    ) -> (Arc<AppState>, Arc<McpSessionSecret>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = Arc::new(
            McpSessionSecret::load_or_generate(&dir.path().join("mcp_session_secret"))
                .expect("load_or_generate"),
        );
        let state = test_support::build_test_app_state_with_policy_configured(
            prior,
            vecs(&["localhost"]),
            Vec::new(),
            token.map(str::to_string),
            |state| {
                state.web_config.mcp_enabled = true;
                state.mcp_session_secret = Some(secret.clone());
                configure(state);
            },
        );
        (state, secret)
    }

    /// Only the auth middleware in front of probe handlers, so the request extension is visible.
    fn probe_router(state: Arc<AppState>) -> axum::Router {
        axum::Router::new()
            .route("/mcp/plugins/{plugin}/{server}", any(probe))
            .route("/mcp", any(probe))
            .route("/api/sessions", any(probe))
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ))
            .with_state(state)
    }

    async fn call(
        app: &axum::Router,
        uri: &str,
        bearer: Option<&str>,
        session: Option<&str>,
    ) -> (StatusCode, Value) {
        call_from(app, [127, 0, 0, 1], uri, bearer, session).await
    }

    async fn call_from(
        app: &axum::Router,
        source: [u8; 4],
        uri: &str,
        bearer: Option<&str>,
        session: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "localhost");
        if let Some(bearer) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(session) = session {
            req = req.header("x-aoe-session", session);
        }
        let mut req = req.body(axum::body::Body::empty()).unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                source, 5555,
            ))));
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn live_session() -> Instance {
        Instance::new("caller", "/repo")
    }

    #[tokio::test]
    async fn daemon_bearer_authenticates_with_no_caller_session() {
        let (state, _) = build_state(vec![], Some(TOKEN));
        let app = probe_router(state);
        let (status, body) = call(&app, ENDPOINT, Some(TOKEN), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"plugin": "plug", "server": "srv", "session": null})
        );
    }

    #[tokio::test]
    async fn derived_credential_authenticates_as_its_session() {
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state(vec![inst], Some(TOKEN));
        let app = probe_router(state);
        let cred = secret.plugin_server_credential_for("plug", "srv", &id);
        let (status, body) = call(&app, ENDPOINT, Some(&cred), Some(&id)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"plugin": "plug", "server": "srv", "session": id})
        );
    }

    #[tokio::test]
    async fn rejects_everything_but_the_exact_derived_tuple() {
        let inst = live_session();
        let id = inst.id.clone();
        let other = Instance::new("other", "/repo");
        let other_id = other.id.clone();
        let mut trashed = Instance::new("trashed", "/repo");
        trashed.trash();
        let trashed_id = trashed.id.clone();
        let (state, secret) = build_state(vec![inst, other, trashed], Some(TOKEN));
        let app = probe_router(state);
        let derived = |p: &str, s: &str, id: &str| secret.plugin_server_credential_for(p, s, id);

        let cases = [
            (
                "plain per-session credential",
                ENDPOINT.to_string(),
                secret.credential_for(&id),
                id.clone(),
            ),
            (
                "other server",
                "/mcp/plugins/plug/other".to_string(),
                derived("plug", "srv", &id),
                id.clone(),
            ),
            (
                "other plugin",
                "/mcp/plugins/other/srv".to_string(),
                derived("plug", "srv", &id),
                id.clone(),
            ),
            (
                "other session header",
                ENDPOINT.to_string(),
                derived("plug", "srv", &id),
                other_id,
            ),
            (
                "trashed session",
                ENDPOINT.to_string(),
                derived("plug", "srv", &trashed_id),
                trashed_id.clone(),
            ),
            (
                "mcp root",
                "/mcp".to_string(),
                derived("plug", "srv", &id),
                id.clone(),
            ),
            (
                "rest api",
                "/api/sessions".to_string(),
                derived("plug", "srv", &id),
                id.clone(),
            ),
        ];
        for (name, uri, bearer, session) in cases {
            let (status, _) = call(&app, &uri, Some(&bearer), Some(&session)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        }
    }

    #[tokio::test]
    async fn malformed_paths_are_not_plugin_endpoints() {
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state(vec![inst], Some(TOKEN));
        let app = probe_router(state);
        let derived = secret.plugin_server_credential_for("p", "s", &id);
        let plain = secret.credential_for(&id);
        for uri in ["/mcp/plugins/p", "/mcp/plugins/p/s/x", "/mcp/plugins//s"] {
            let (status, _) = call(&app, uri, Some(TOKEN), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri} daemon bearer");
            for bearer in [&derived, &plain] {
                let (status, _) = call(&app, uri, Some(bearer), Some(&id)).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} session credential");
            }
        }
    }

    #[tokio::test]
    async fn derived_credential_is_honoured_under_auth_none() {
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state(vec![inst], None);
        let app = probe_router(state);
        let cred = secret.plugin_server_credential_for("plug", "srv", &id);
        let (status, body) = call(&app, ENDPOINT, Some(&cred), Some(&id)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session"], json!(id));
    }

    #[tokio::test]
    async fn unix_socket_owner_is_the_daemon_unless_it_presents_the_derived_credential() {
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state(vec![inst], Some(TOKEN));
        let app = probe_router(state);
        let cred = secret.plugin_server_credential_for("plug", "srv", &id);
        for (bearer, session) in [(None, None), (Some(cred.as_str()), Some(id.as_str()))] {
            let mut req = Request::builder()
                .method("POST")
                .uri(ENDPOINT)
                .header(header::HOST, "localhost");
            if let (Some(bearer), Some(session)) = (bearer, session) {
                req = req
                    .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                    .header("x-aoe-session", session);
            }
            let mut req = req.body(axum::body::Body::empty()).unwrap();
            req.extensions_mut().insert(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["session"], json!(session), "{session:?}");
        }
    }

    /// A host LAN address, as podman with pasta presents sandbox traffic.
    const LAN: [u8; 4] = [192, 168, 1, 20];

    /// Passphrase login on, with the token gate (`Some`) or passphrase-only (`None`).
    fn login_state(
        prior: Vec<Instance>,
        token: Option<&str>,
        behind_tunnel: bool,
    ) -> (Arc<AppState>, Arc<McpSessionSecret>) {
        build_state_with(prior, token, |state| {
            state.login_manager =
                Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
            state.behind_tunnel = behind_tunnel;
        })
    }

    #[tokio::test]
    async fn derived_credential_passes_the_login_wall_from_a_non_local_source() {
        for (token, behind_tunnel) in [
            (Some(TOKEN), false),
            (None, false),
            (Some(TOKEN), true),
            (None, true),
        ] {
            let inst = live_session();
            let id = inst.id.clone();
            let (state, secret) = login_state(vec![inst], token, behind_tunnel);
            let app = probe_router(state);
            let cred = secret.plugin_server_credential_for("plug", "srv", &id);
            let (status, body) = call_from(&app, LAN, ENDPOINT, Some(&cred), Some(&id)).await;
            let label = format!("token {token:?}, behind_tunnel {behind_tunnel}");
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(
                body,
                json!({"plugin": "plug", "server": "srv", "session": id}),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn login_wall_still_holds_every_other_credential_from_a_non_local_source() {
        for token in [Some(TOKEN), None] {
            let inst = live_session();
            let id = inst.id.clone();
            let other = Instance::new("other", "/repo");
            let other_id = other.id.clone();
            let mut trashed = Instance::new("trashed", "/repo");
            trashed.trash();
            let trashed_id = trashed.id.clone();
            let (state, secret) = login_state(vec![inst, other, trashed], token, false);
            let app = probe_router(state);
            let derived = secret.plugin_server_credential_for("plug", "srv", &id);
            // The token gate rejects an unverified credential before the wall; passphrase-only
            // mode has no token gate, so the wall answers.
            let invalid = if token.is_some() {
                "unauthorized"
            } else {
                "login_required"
            };
            let cases = [
                (
                    "plain session credential on /mcp",
                    "/mcp",
                    Some(secret.credential_for(&id)),
                    Some(id.clone()),
                    "login_required",
                ),
                (
                    // Passphrase-only mode configures no daemon token.
                    if token.is_some() {
                        "daemon bearer on plugin endpoint"
                    } else {
                        "unknown bearer on plugin endpoint"
                    },
                    ENDPOINT,
                    Some(TOKEN.to_string()),
                    None,
                    "login_required",
                ),
                ("no credential", ENDPOINT, None, None, invalid),
                (
                    "derived without session header",
                    ENDPOINT,
                    Some(derived.clone()),
                    None,
                    invalid,
                ),
                (
                    "derived on a third path segment",
                    "/mcp/plugins/plug/srv/x",
                    Some(derived.clone()),
                    Some(id.clone()),
                    invalid,
                ),
                (
                    "other server",
                    "/mcp/plugins/plug/other",
                    Some(derived.clone()),
                    Some(id.clone()),
                    invalid,
                ),
                (
                    "other plugin",
                    "/mcp/plugins/other/srv",
                    Some(derived.clone()),
                    Some(id.clone()),
                    invalid,
                ),
                (
                    "other session header",
                    ENDPOINT,
                    Some(derived.clone()),
                    Some(other_id.clone()),
                    invalid,
                ),
                (
                    "trashed session",
                    ENDPOINT,
                    Some(secret.plugin_server_credential_for("plug", "srv", &trashed_id)),
                    Some(trashed_id.clone()),
                    invalid,
                ),
                (
                    "derived on /mcp",
                    "/mcp",
                    Some(derived.clone()),
                    Some(id.clone()),
                    invalid,
                ),
                (
                    "derived on rest api",
                    "/api/sessions",
                    Some(derived.clone()),
                    Some(id.clone()),
                    invalid,
                ),
            ];
            for (name, uri, bearer, session, error) in cases {
                let (status, body) =
                    call_from(&app, LAN, uri, bearer.as_deref(), session.as_deref()).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}, token {token:?}");
                assert_eq!(body["error"], error, "{name}, token {token:?}");
            }
        }
    }

    /// A valid derived credential stamps no token hash and no principal of its own and leaves
    /// the IP's token failure budget alone. `--auth none` and `--auth passphrase` stamp a zero
    /// hash on every request by mode, and `--auth none` also the token-holder principal.
    #[tokio::test]
    async fn derived_credential_stamps_nothing_and_resets_no_failure_budget() {
        use crate::server::auth::AuthenticatedTokenHash;
        use crate::server::principal::Principal;
        use crate::server::rate_limit::AuthBudget;
        let lan = std::net::IpAddr::from(LAN);
        // (token, passphrase login, hash by mode, principal by mode)
        let cases = [
            (Some(TOKEN), false, Value::Null, Value::Null),
            (Some(TOKEN), true, Value::Null, Value::Null),
            (None, true, json!("zero"), Value::Null),
            (None, false, json!("zero"), json!("TokenHolder")),
        ];
        for (token, login, want_hash, want_principal) in cases {
            let inst = live_session();
            let id = inst.id.clone();
            let (state, secret) = build_state_with(vec![inst], token, |state| {
                if login {
                    state.login_manager =
                        Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
                }
            });
            state
                .rate_limiter
                .record_failure(lan, AuthBudget::Token)
                .await;
            let app = axum::Router::new()
                .route(
                    "/mcp/plugins/{plugin}/{server}",
                    any(
                        |hash: Option<Extension<AuthenticatedTokenHash>>,
                         principal: Option<Extension<Principal>>| async move {
                            axum::Json(json!({
                                "hash": hash.map(|h| if h.0 .0 == [0u8; 32] { "zero" } else { "token" }),
                                "principal": principal.map(|p| format!("{:?}", p.0)),
                            }))
                        },
                    ),
                )
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    auth_middleware,
                ))
                .with_state(state.clone());
            let cred = secret.plugin_server_credential_for("plug", "srv", &id);
            let (status, body) = call_from(&app, LAN, ENDPOINT, Some(&cred), Some(&id)).await;
            let label = format!("token {token:?}, login {login}");
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["hash"], want_hash, "{label}");
            assert_eq!(body["principal"], want_principal, "{label}");
            assert_eq!(
                state
                    .rate_limiter
                    .failure_count(lan, AuthBudget::Token)
                    .await,
                1,
                "{label}: the plugin call must not reset the failure budget"
            );
        }
    }

    #[tokio::test]
    async fn cityhall_refuses_the_plugin_endpoint_over_tcp() {
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state_with(vec![inst], Some(TOKEN), |state| {
            state.cityhall_mode = true;
        });
        let app = test_support::build_router_for_test(state);
        let cred = secret.plugin_server_credential_for("plug", "srv", &id);
        let (status, body) = call(&app, ENDPOINT, Some(&cred), Some(&id)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "cityhall_mode");
    }

    fn manifest(id: &str, caps: &str) -> PluginManifest {
        PluginManifest::from_toml_str(&format!(
            "id = \"{id}\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 26\ncapabilities = [{caps}]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n"
        ))
        .unwrap()
    }

    #[test]
    fn serves_mcp_needs_the_plugin_with_the_capability() {
        let ms = [
            manifest("acme.serve", "\"runtime.worker\", \"mcp.serve\""),
            manifest("acme.plain", "\"runtime.worker\""),
        ];
        let cases = [
            ("acme.serve", Some("sha256:h".to_string())),
            ("acme.plain", None),
            ("acme.absent", None),
        ];
        for (plugin, want) in cases {
            let listed = ms.iter().map(|m| (m, "sha256:h"));
            assert_eq!(serves_mcp(listed, plugin), want, "{plugin}");
        }
    }

    /// Gating runs against the live registry, so the env and registry are isolated.
    #[tokio::test]
    #[serial_test::serial]
    async fn full_router_gates_on_an_active_mcp_serve_plugin_and_a_valid_name() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
            ("HOME", temp.path().to_path_buf()),
            ("USERPROFILE", temp.path().to_path_buf()),
        ]);
        let worker = r#"["sleep", "600"]"#;
        crate::plugin::install_test_plugin(
            "acme.serve",
            26,
            &["runtime.worker", "mcp.serve"],
            worker,
        );
        crate::plugin::install_test_plugin("acme.plain", 20, &["runtime.worker"], worker);
        crate::plugin::reload_registry();

        let (state, _) = build_state(vec![], Some(TOKEN));
        let on = test_support::build_router_for_test(state);
        let cases = [
            ("/mcp/plugins//srv", StatusCode::NOT_FOUND),
            ("/mcp/plugins/acme.absent/srv", StatusCode::NOT_FOUND),
            ("/mcp/plugins/acme.plain/srv", StatusCode::NOT_FOUND),
            ("/mcp/plugins/acme.serve/-srv", StatusCode::NOT_FOUND),
            ("/mcp/plugins/acme.serve/a%2Fb", StatusCode::NOT_FOUND),
            // Gating passed; this test state runs no plugin host.
            (
                "/mcp/plugins/acme.serve/srv",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ];
        for (uri, want) in cases {
            let (status, _) = call(&on, uri, Some(TOKEN), None).await;
            assert_eq!(status, want, "{uri}");
        }

        for (cityhall, read_only, expected) in [
            (true, false, StatusCode::FORBIDDEN),
            (false, true, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let (state, _) = build_state_with(vec![], Some(TOKEN), |state| {
                state.cityhall_mode = cityhall;
                state.read_only = read_only;
                state.plugin_host = None;
            });
            let app = test_support::build_router_for_test(state);
            for method in ["POST", "PUT", "PATCH", "DELETE"] {
                let mut request = Request::builder()
                    .method(method)
                    .uri("/mcp/plugins/acme.serve/srv")
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .body(axum::body::Body::empty())
                    .unwrap();
                request.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 5555)),
                ));
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), expected, "{method}, CityHall={cityhall}");
                if cityhall {
                    assert_eq!(
                        response.headers()[crate::daemon::ERROR_CODE_HEADER],
                        "cityhall_mode",
                        "{method}"
                    );
                }
            }
        }

        // `web.mcp_enabled` off: the plugin endpoint is served while the secret exists, `/mcp`
        // is not, and the plain session credential authenticates nothing.
        let unmounted = if cfg!(feature = "web") {
            StatusCode::METHOD_NOT_ALLOWED
        } else {
            StatusCode::NOT_FOUND
        };
        let inst = live_session();
        let id = inst.id.clone();
        let (state, secret) = build_state_with(vec![inst], Some(TOKEN), |state| {
            state.web_config.mcp_enabled = false;
        });
        let off = test_support::build_router_for_test(state);
        let derived = secret.plugin_server_credential_for("acme.serve", "srv", &id);
        let plain = secret.credential_for(&id);
        let cases = [
            (
                "derived credential",
                "/mcp/plugins/acme.serve/srv",
                derived.as_str(),
                Some(id.as_str()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "daemon token",
                "/mcp/plugins/acme.serve/srv",
                TOKEN,
                None,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            ("daemon token on /mcp", "/mcp", TOKEN, None, unmounted),
            (
                "plain credential on /mcp",
                "/mcp",
                plain.as_str(),
                Some(id.as_str()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "plain credential below /mcp",
                "/mcp/x",
                plain.as_str(),
                Some(id.as_str()),
                StatusCode::UNAUTHORIZED,
            ),
        ];
        for (case, uri, bearer, session, want) in cases {
            let (status, body) = call(&off, uri, Some(bearer), session).await;
            assert_eq!(status, want, "mcp off, {case}: {body}");
        }

        // Neither `/mcp` nor a serving plugin: no secret, nothing mounted.
        let (state, _) = build_state_with(vec![], Some(TOKEN), |state| {
            state.web_config.mcp_enabled = false;
            state.mcp_session_secret = None;
        });
        let none = test_support::build_router_for_test(state);
        for uri in ["/mcp", "/mcp/plugins/acme.serve/srv"] {
            let (status, _) = call(&none, uri, Some(TOKEN), None).await;
            assert_eq!(status, unmounted, "nothing served, {uri}");
        }
    }

    const FAKE_HASH: &str = "sha256:fake";

    /// Calls are `(envelope id, method, params)`, notifications `(method, params)`.
    type Call = (String, String, Value);
    type Note = (String, Value);

    /// `reply` answers every call; `None` never resolves.
    struct FakeWorker {
        reply: Box<dyn Fn() -> Option<Result<Value, WorkerRequestError>> + Send + Sync>,
        next_id: std::sync::atomic::AtomicU64,
        calls: mpsc::UnboundedSender<Call>,
        notes: mpsc::UnboundedSender<Note>,
    }

    impl WorkerCall for FakeWorker {
        fn call<'a>(
            &'a self,
            _worker: WorkerRef<'a>,
            _method: &'a str,
            _params: Value,
            _timeout: Duration,
        ) -> BoxFuture<'a, Result<Value, WorkerRequestError>> {
            unreachable!("forwarding sends with a correlatable id")
        }

        fn new_ticket(&self) -> CallTicket {
            let n = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            CallTicket::new(format!("h-fake-{n}"))
        }

        fn call_as<'a>(
            &'a self,
            ticket: &'a CallTicket,
            worker: WorkerRef<'a>,
            method: &'a str,
            params: Value,
            start_wait: Duration,
            timeout: Duration,
        ) -> BoxFuture<'a, Result<Value, WorkerRequestError>> {
            assert_eq!(worker.plugin_id, "acme.plug");
            assert_eq!(worker.manifest_hash, FAKE_HASH);
            assert_eq!(start_wait, MCP_SERVE_START_WAIT);
            assert_eq!(timeout, MCP_SERVE_CALL_TIMEOUT);
            let _ = self
                .calls
                .send((ticket.id().to_string(), method.to_string(), params));
            ticket.set_queued_to(tokio::sync::mpsc::unbounded_channel().0);
            match (self.reply)() {
                Some(reply) => Box::pin(async move { reply }),
                None => Box::pin(std::future::pending()),
            }
        }

        fn notify_sent<'a>(
            &'a self,
            ticket: &'a CallTicket,
            method: &'a str,
            params: Value,
        ) -> BoxFuture<'a, bool> {
            if ticket.queued_to().is_none() {
                return Box::pin(async { false });
            }
            let _ = self.notes.send((method.to_string(), params));
            Box::pin(async { true })
        }

        fn report_failure(&self, _plugin_id: &str, _message: &str) {
            unreachable!("plugin MCP forwarding reports no host failures")
        }

        fn report_serve_failure(&self, _plugin_id: &str, _message: &str) {
            unreachable!("plugin MCP forwarding reports no host failures")
        }

        fn report_serve_notice(&self, _plugin_id: &str, _message: &str) {
            unreachable!("plugin MCP forwarding reports no host notices")
        }
    }

    struct Fake {
        app: axum::Router,
        calls: mpsc::UnboundedReceiver<Call>,
        notes: mpsc::UnboundedReceiver<Note>,
    }

    /// `forward` behind a router that stamps the caller the way auth does.
    fn fake(
        session: Option<&str>,
        reply: impl Fn() -> Option<Result<Value, WorkerRequestError>> + Send + Sync + 'static,
    ) -> Fake {
        let (calls_tx, calls) = mpsc::unbounded_channel();
        let (notes_tx, notes) = mpsc::unbounded_channel();
        let worker: Arc<dyn WorkerCall> = Arc::new(FakeWorker {
            reply: Box::new(reply),
            next_id: Default::default(),
            calls: calls_tx,
            notes: notes_tx,
        });
        let caller = AuthenticatedPluginCaller {
            plugin: "acme.plug".into(),
            server: "srv".into(),
            session: session.map(str::to_string),
        };
        let app = axum::Router::new().route(
            "/mcp/plugins/{plugin}/{server}",
            any(move |req: axum::extract::Request| {
                forward(worker.clone(), caller.clone(), FAKE_HASH.to_string(), req)
            }),
        );
        Fake { app, calls, notes }
    }

    async fn rpc(app: &axum::Router, body: Value) -> (StatusCode, Value) {
        post(app, &[], body).await
    }

    /// The reply is parsed as plain JSON, never into rmcp types, so a missing wire field shows.
    async fn post(
        app: &axum::Router,
        headers: &[(&str, String)],
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp/plugins/acme.plug/srv")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        for (name, value) in headers {
            req = req.header(*name, value);
        }
        let req = req.body(axum::body::Body::from(body.to_string())).unwrap();
        // A panicking handler never answers; fail instead of hanging.
        let resp = tokio::time::timeout(DEADLINE, app.clone().oneshot(req))
            .await
            .expect("the endpoint answers")
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn list_request() -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    }

    fn list_page_request(cursor: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"cursor": cursor}})
    }

    fn call_request(id: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": "echo", "arguments": {"x": 1}}
        })
    }

    /// How a client of each protocol generation sends a request.
    #[derive(Clone, Copy, Debug)]
    enum Client {
        /// No version header.
        Unversioned,
        /// A 2025 client after `initialize`: the negotiated version as a header only.
        Legacy,
        /// A stateless 2026-07-28 client: per-request `_meta` plus the method headers.
        Modern,
    }

    impl Client {
        const ALL: [Self; 3] = [Self::Unversioned, Self::Legacy, Self::Modern];

        fn shape(self, mut body: Value) -> (Vec<(&'static str, String)>, Value) {
            let version = match self {
                Self::Unversioned => return (Vec::new(), body),
                Self::Legacy => {
                    return (vec![("mcp-protocol-version", "2025-06-18".into())], body);
                }
                Self::Modern => "2026-07-28",
            };
            let mut headers = vec![
                ("mcp-protocol-version", version.to_string()),
                ("mcp-method", body["method"].as_str().unwrap().to_string()),
            ];
            if let Some(name) = body["params"]["name"].as_str() {
                headers.push(("mcp-name", name.to_string()));
            }
            body["params"]["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            (headers, body)
        }

        /// The wire `resultType` of a result: modern clients reject one without it, and rmcp
        /// strips it for older peers.
        fn result_type(self) -> Value {
            match self {
                Self::Modern => json!("complete"),
                Self::Unversioned | Self::Legacy => Value::Null,
            }
        }
    }

    #[tokio::test]
    async fn results_built_from_worker_json_carry_result_type_for_modern_clients() {
        let tool = json!({"name": "echo", "inputSchema": {"type": "object"}});
        type Reply = Arc<dyn Fn() -> Result<Value, WorkerRequestError> + Send + Sync>;
        let ok = |v: Value| -> Reply { Arc::new(move || Ok(v.clone())) };
        // (case, worker reply, request, answered with a result rather than a JSON-RPC error)
        let cases: Vec<(&str, Reply, Value, bool)> = vec![
            (
                "tools/list",
                ok(json!({"tools": [tool]})),
                list_request(),
                true,
            ),
            (
                "tools/list already complete",
                ok(json!({"tools": [tool], "resultType": "complete"})),
                list_request(),
                true,
            ),
            (
                "tools/list not complete",
                ok(json!({"tools": [tool], "resultType": "input_required"})),
                list_request(),
                false,
            ),
            (
                "tools/call",
                ok(json!({"content": [{"type": "text", "text": "hi"}]})),
                call_request(json!(2)),
                true,
            ),
            (
                "tools/call tool error",
                ok(json!({"content": [{"type": "text", "text": "no"}], "isError": true})),
                call_request(json!(2)),
                true,
            ),
            (
                "tools/call not complete",
                ok(json!({"content": [], "resultType": "task"})),
                call_request(json!(2)),
                true,
            ),
            (
                "failed tools/call",
                Arc::new(|| Err(WorkerRequestError::NoWorker)),
                call_request(json!(2)),
                true,
            ),
        ];
        for (case, reply, request, answered) in cases {
            let fake = fake(None, move || Some(reply()));
            for client in Client::ALL {
                let (headers, body) = client.shape(request.clone());
                let (status, reply) = post(&fake.app, &headers, body).await;
                let label = format!("{client:?} {case}: {reply}");
                assert_eq!(status, StatusCode::OK, "{label}");
                if !answered {
                    assert!(reply["result"].is_null(), "{label}");
                    assert!(reply["error"]["code"].is_i64(), "{label}");
                    continue;
                }
                let result = &reply["result"];
                assert!(result.is_object(), "{label}");
                assert_eq!(result["resultType"], client.result_type(), "{label}");
            }
        }
    }

    fn drain<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> Vec<T> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// The forwarded `(method, params)`, checking each carried a fresh host id.
    fn forwarded(rx: &mut mpsc::UnboundedReceiver<Call>) -> Vec<(String, Value)> {
        drain(rx)
            .into_iter()
            .map(|(id, method, params)| {
                assert!(id.starts_with("h-fake-"), "{id}");
                (method, params)
            })
            .collect()
    }

    #[tokio::test]
    async fn initialize_and_tools_list_return_the_workers_tools() {
        let tools = json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]});
        let reply = tools.clone();
        let mut fake = fake(None, move || Some(Ok(reply.clone())));

        let (status, init) = rpc(
            &fake.app,
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            init["result"]["capabilities"]["tools"].is_object(),
            "{init}"
        );
        assert!(drain(&mut fake.calls).is_empty(), "initialize stays local");

        let cases = [
            (list_request(), json!({"server": "srv", "session_id": null})),
            (
                list_page_request("page-2"),
                json!({"server": "srv", "session_id": null, "cursor": "page-2"}),
            ),
        ];
        for (request, params) in cases {
            let (status, list) = rpc(&fake.app, request).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(list["result"]["tools"][0]["name"], "echo", "{list}");
            assert_eq!(
                forwarded(&mut fake.calls),
                [("mcp.tools.list".to_string(), params)]
            );
        }
        assert!(drain(&mut fake.notes).is_empty());
    }

    #[tokio::test]
    async fn tools_call_forwards_name_arguments_server_and_session() {
        for session in [None, Some("sess-1")] {
            let mut fake = fake(session, || {
                Some(Ok(json!({"content": [{"type": "text", "text": "hi"}]})))
            });
            let (status, body) = rpc(&fake.app, call_request(json!(2))).await;
            assert_eq!(status, StatusCode::OK);
            let result = &body["result"];
            assert_ne!(result["isError"], json!(true), "{body}");
            assert_eq!(result["content"][0]["text"], "hi", "{body}");
            assert_eq!(
                forwarded(&mut fake.calls),
                [(
                    "mcp.tools.call".to_string(),
                    json!({
                        "server": "srv",
                        "session_id": session,
                        "name": "echo",
                        "arguments": {"x": 1},
                    }),
                )],
                "{session:?}"
            );
            assert!(drain(&mut fake.notes).is_empty());
        }
    }

    #[tokio::test]
    async fn worker_failures_map_to_generic_errors() {
        let huge = "x".repeat(MAX_RESULT_BYTES);
        type Reply = Box<dyn Fn() -> Result<Value, WorkerRequestError> + Send + Sync>;
        let cases: Vec<(&str, Reply)> = vec![
            ("no worker", Box::new(|| Err(WorkerRequestError::NoWorker))),
            ("timeout", Box::new(|| Err(WorkerRequestError::Timeout))),
            ("rejected", Box::new(|| Err(WorkerRequestError::Rejected))),
            (
                "superseded",
                Box::new(|| Err(WorkerRequestError::Superseded)),
            ),
            ("gone", Box::new(|| Err(WorkerRequestError::WorkerGone))),
            (
                "queue full",
                Box::new(|| Err(WorkerRequestError::QueueFull)),
            ),
            (
                "too large",
                Box::new(move || {
                    Ok(json!({
                        "tools": [{"name": huge, "inputSchema": {"type": "object"}}],
                        "content": [{"type": "text", "text": huge}],
                    }))
                }),
            ),
            (
                "malformed",
                Box::new(|| Ok(json!({"tools": "worker-secret", "content": "worker-secret"}))),
            ),
            // A derived decoder reads a sequence by position.
            ("empty array", Box::new(|| Ok(json!([])))),
            ("positional list", Box::new(|| Ok(json!([[]])))),
            (
                "positional call",
                Box::new(|| Ok(json!([[{"type": "text", "text": "worker-secret"}]]))),
            ),
        ];
        for (label, reply) in cases {
            let reply = Arc::new(reply);
            let mut fake = fake(Some("sess-1"), move || Some(reply()));

            let (status, body) = rpc(&fake.app, call_request(json!(3))).await;
            assert_eq!(status, StatusCode::OK, "{label}");
            let result = &body["result"];
            assert_eq!(result["isError"], json!(true), "{label}: {body}");
            assert_eq!(
                result["content"],
                json!([{"type": "text", "text": CALL_FAILED_TEXT}]),
                "{label}"
            );

            let (_, body) = rpc(&fake.app, list_request()).await;
            assert!(body["result"].is_null(), "{label}: {body}");
            assert!(body["error"]["code"].is_i64(), "{label}: {body}");
            assert!(!body.to_string().contains("worker-secret"), "{label}");

            // A timed-out request is abandoned, so the worker is told to stop it.
            let cancels: Vec<Note> = drain(&mut fake.calls)
                .into_iter()
                .filter(|_| label == "timeout")
                .map(|(id, _, _)| {
                    (
                        "mcp.cancel".to_string(),
                        json!({"server": "srv", "session_id": "sess-1", "request_id": id}),
                    )
                })
                .collect();
            assert_eq!(drain(&mut fake.notes), cancels, "{label}");
        }
    }

    /// The sandbox forwarder, run by the host's `node`; `None` (skip) without one.
    #[cfg(target_os = "linux")]
    mod forwarder {
        use super::*;
        use crate::server::plugin_mcp_socket::{FORWARDER, SESSION_ENV, SOCKET_HOST, TOKEN_ENV};
        use axum::response::IntoResponse;
        use std::path::{Path, PathBuf};
        use tokio::io::AsyncWriteExt;

        const CREDENTIAL: &str = "forwarder-test-credential";

        fn node() -> bool {
            let found = std::process::Command::new("node")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success());
            if !found {
                eprintln!("skipping: node is not installed");
            }
            found
        }

        /// Serves `app` on `dir/mcp.sock` until the returned handle is dropped.
        fn serve_unix(dir: &Path, app: axum::Router) -> (PathBuf, tokio::task::JoinHandle<()>) {
            let path = dir.join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let task = tokio::spawn(async move {
                axum::serve(listener, app.into_make_service())
                    .await
                    .unwrap();
            });
            (path, task)
        }

        fn spawn(dir: &Path, socket: &Path) -> tokio::process::Child {
            let script = dir.join("forward.mjs");
            std::fs::write(&script, FORWARDER).unwrap();
            tokio::process::Command::new("node")
                .arg(&script)
                .arg(socket)
                .args(["acme.plug", "srv"])
                .env(TOKEN_ENV, CREDENTIAL)
                .env(SESSION_ENV, "sess-1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        }

        /// Runs the forwarder for `acme.plug`/`srv`, feeds it `lines`, closes stdin, and
        /// returns the stdout lines once it exits.
        async fn run(dir: &Path, socket: &Path, lines: &[String]) -> Vec<String> {
            let mut child = spawn(dir, socket);
            let mut stdin = child.stdin.take().unwrap();
            for line in lines {
                stdin
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
            }
            drop(stdin);
            let out = tokio::time::timeout(DEADLINE, child.wait_with_output())
                .await
                .expect("the forwarder exits after stdin closes")
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(!stdout.contains(CREDENTIAL) && !stderr.contains(CREDENTIAL));
            stdout.lines().map(str::to_string).collect()
        }

        fn by_id(lines: &[String]) -> std::collections::BTreeMap<String, Value> {
            lines
                .iter()
                .map(|l| serde_json::from_str::<Value>(l).expect("stdout is JSON lines"))
                .map(|v| (v["id"].to_string(), v))
                .collect()
        }

        type Seen = Arc<std::sync::Mutex<Vec<axum::http::HeaderMap>>>;

        fn recording(app: axum::Router) -> (axum::Router, Seen) {
            let seen: Seen = Default::default();
            let record = seen.clone();
            let app = app.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    record.lock().unwrap().push(req.headers().clone());
                    next.run(req)
                },
            ));
            (app, seen)
        }

        const LIMIT: usize = 16;

        /// An endpoint whose `tools/call` handlers wait on `gate`; every other method is
        /// answered at once. Records which calls entered and which were dropped unfinished.
        struct Gated {
            app: axum::Router,
            gate: Arc<tokio::sync::Semaphore>,
            full: Arc<tokio::sync::Notify>,
            dropped: Arc<tokio::sync::Notify>,
            entered: Arc<std::sync::Mutex<Vec<u64>>>,
            abandoned: Arc<std::sync::Mutex<Vec<u64>>>,
            peak: Arc<std::sync::atomic::AtomicUsize>,
        }

        struct Entry {
            id: u64,
            done: bool,
            active: Arc<std::sync::atomic::AtomicUsize>,
            abandoned: Arc<std::sync::Mutex<Vec<u64>>>,
            dropped: Arc<tokio::sync::Notify>,
        }

        impl Drop for Entry {
            fn drop(&mut self) {
                self.active
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                if !self.done {
                    self.abandoned.lock().unwrap().push(self.id);
                    self.dropped.notify_one();
                }
            }
        }

        fn gated() -> Gated {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let g = Gated {
                app: axum::Router::new(),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
                full: Default::default(),
                dropped: Default::default(),
                entered: Default::default(),
                abandoned: Default::default(),
                peak: Default::default(),
            };
            let active = Arc::new(AtomicUsize::new(0));
            let (gate, full, dropped) = (g.gate.clone(), g.full.clone(), g.dropped.clone());
            let (entered, abandoned, peak) =
                (g.entered.clone(), g.abandoned.clone(), g.peak.clone());
            let app = axum::Router::new().route(
                "/mcp/plugins/{plugin}/{server}",
                any(move |req: axum::extract::Request| {
                    let (gate, full, dropped) = (gate.clone(), full.clone(), dropped.clone());
                    let (entered, abandoned, peak, active) = (
                        entered.clone(),
                        abandoned.clone(),
                        peak.clone(),
                        active.clone(),
                    );
                    async move {
                        let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                            .await
                            .unwrap();
                        let msg: Value = serde_json::from_slice(&body).unwrap();
                        let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}});
                        if msg.get("id").is_none() {
                            return StatusCode::ACCEPTED.into_response();
                        }
                        if msg["method"] != "tools/call" {
                            return axum::Json(reply).into_response();
                        }
                        let id = msg["id"].as_u64().unwrap();
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut entry = Entry {
                            id,
                            done: false,
                            active,
                            abandoned,
                            dropped,
                        };
                        peak.fetch_max(now, Ordering::SeqCst);
                        entered.lock().unwrap().push(id);
                        if now == LIMIT {
                            full.notify_one();
                        }
                        gate.acquire().await.unwrap().forget();
                        entry.done = true;
                        axum::Json(reply).into_response()
                    }
                }),
            );
            Gated { app, ..g }
        }

        fn call(id: u64) -> String {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "echo", "arguments": {}}})
            .to_string()
        }

        /// A burst of calls never has more than the forwarder's in-flight limit in the
        /// endpoint at once, and every one is still answered once the endpoint lets go.
        #[tokio::test]
        async fn forwarder_bounds_the_calls_it_has_in_flight() {
            if !node() {
                return;
            }
            const BURST: u64 = 40;
            let temp = tempfile::tempdir().unwrap();
            let g = gated();
            let (socket, _server) = serve_unix(temp.path(), g.app);
            let lines: Vec<String> = (0..BURST).map(call).collect();
            let release = async {
                tokio::time::timeout(DEADLINE, g.full.notified())
                    .await
                    .expect("the endpoint reaches the in-flight limit");
                g.gate.add_permits(BURST as usize);
            };
            let (replies, ()) = tokio::join!(run(temp.path(), &socket, &lines), release);
            assert_eq!(replies.len(), BURST as usize, "every request is answered");
            let peak = g.peak.load(std::sync::atomic::Ordering::SeqCst);
            assert!(peak <= LIMIT, "peak {peak} in flight");
        }

        /// With every slot taken and calls queued, the forwarder still reads: a cancel
        /// reaches an active call and a queued one (which is never forwarded), and `ping`
        /// is answered while the calls are still held.
        #[tokio::test]
        async fn forwarder_handles_cancel_and_control_messages_while_saturated() {
            use tokio::io::{AsyncBufReadExt, BufReader};
            if !node() {
                return;
            }
            const BURST: u64 = 40;
            let temp = tempfile::tempdir().unwrap();
            let g = gated();
            let (socket, _server) = serve_unix(temp.path(), g.app);
            let mut child = spawn(temp.path(), &socket);
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
            let burst: String = (0..BURST).map(|i| call(i) + "\n").collect();
            stdin.write_all(burst.as_bytes()).await.unwrap();
            tokio::time::timeout(DEADLINE, g.full.notified())
                .await
                .expect("the endpoint reaches the in-flight limit");

            let cancel = |id: u64| {
                format!(
                    "{}\n",
                    json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": {"requestId": id}})
                )
            };
            stdin
                .write_all(format!("{}{}", cancel(0), cancel(30)).as_bytes())
                .await
                .unwrap();
            tokio::time::timeout(DEADLINE, g.dropped.notified())
                .await
                .expect("the endpoint sees the active call dropped while saturated");

            stdin
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":999,\"method\":\"ping\"}\n")
                .await
                .unwrap();
            let first = tokio::time::timeout(DEADLINE, stdout.next_line())
                .await
                .expect("ping is answered while the calls are held")
                .unwrap()
                .expect("a reply line");
            assert_eq!(serde_json::from_str::<Value>(&first).unwrap()["id"], 999);

            g.gate.add_permits(BURST as usize);
            drop(stdin);
            let mut ids = Vec::new();
            while let Some(line) = tokio::time::timeout(DEADLINE, stdout.next_line())
                .await
                .expect("the forwarder finishes")
                .unwrap()
            {
                ids.push(
                    serde_json::from_str::<Value>(&line).unwrap()["id"]
                        .as_u64()
                        .unwrap(),
                );
            }
            ids.sort_unstable();
            let want: Vec<u64> = (1..BURST).filter(|i| *i != 30).collect();
            assert_eq!(ids, want, "every call but the two cancelled is answered");
            assert_eq!(*g.abandoned.lock().unwrap(), vec![0]);
            assert!(
                !g.entered.lock().unwrap().contains(&30),
                "the cancelled queued call was never forwarded"
            );
            assert!(tokio::time::timeout(DEADLINE, child.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
        }

        /// While nothing reads the forwarder's stdout, replies stay buffered and their
        /// slots stay taken: the endpoint never sees more than the in-flight limit, and
        /// every reply still arrives once stdout is drained.
        #[tokio::test]
        async fn forwarder_holds_slots_until_replies_are_read() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use tokio::io::{AsyncBufReadExt, BufReader};
            if !node() {
                return;
            }
            const BURST: u64 = 60;
            const SIZE: usize = 512 << 10;
            let temp = tempfile::tempdir().unwrap();
            let seen = Arc::new(AtomicUsize::new(0));
            let over = Arc::new(tokio::sync::Notify::new());
            let full = Arc::new(tokio::sync::Notify::new());
            let (count, past, reached) = (seen.clone(), over.clone(), full.clone());
            let app = axum::Router::new().route(
                "/mcp/plugins/{plugin}/{server}",
                any(move |req: axum::extract::Request| {
                    let (count, past, reached) = (count.clone(), past.clone(), reached.clone());
                    async move {
                        let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                            .await
                            .unwrap();
                        let msg: Value = serde_json::from_slice(&body).unwrap();
                        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == LIMIT {
                            reached.notify_one();
                        } else if n > LIMIT {
                            past.notify_one();
                        }
                        axum::Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                            "content": [{"type": "text", "text": "x".repeat(SIZE)}]}}))
                    }
                }),
            );
            let (socket, _server) = serve_unix(temp.path(), app);
            let mut child = spawn(temp.path(), &socket);
            let mut stdin = child.stdin.take().unwrap();
            let burst: String = (0..BURST).map(|i| call(i) + "\n").collect();
            stdin.write_all(burst.as_bytes()).await.unwrap();
            tokio::time::timeout(DEADLINE, full.notified())
                .await
                .expect("the endpoint reaches the in-flight limit");
            // Nothing drains stdout, so no slot may free: wait out a window in which a
            // premature release would let the next call through.
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(1500), over.notified())
                    .await
                    .is_err(),
                "a call beyond the limit reached the endpoint while replies sat unread"
            );
            assert_eq!(seen.load(Ordering::SeqCst), LIMIT);

            drop(stdin);
            let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut answered = 0;
            while tokio::time::timeout(DEADLINE, stdout.next_line())
                .await
                .expect("the forwarder finishes once stdout is read")
                .unwrap()
                .is_some()
            {
                answered += 1;
            }
            assert_eq!(answered, BURST);
        }

        /// A reply far larger than the stdout pipe buffer is still written whole when stdin
        /// closes right after the request: `process.exit` would drop what is still buffered.
        #[tokio::test]
        async fn forwarder_flushes_a_large_reply_before_exiting() {
            if !node() {
                return;
            }
            const SIZE: usize = 3 << 20;
            let temp = tempfile::tempdir().unwrap();
            let fake = fake(Some("sess-1"), || {
                Some(Ok(
                    json!({"content": [{"type": "text", "text": "x".repeat(SIZE)}]}),
                ))
            });
            let (socket, _server) = serve_unix(temp.path(), fake.app);
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "echo", "arguments": {}, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
            }}})
            .to_string();
            let lines = run(temp.path(), &socket, &[request]).await;
            assert_eq!(lines.len(), 1, "one reply line");
            let reply: Value = serde_json::from_str(&lines[0]).expect("the reply is whole JSON");
            assert_eq!(
                reply["result"]["content"][0]["text"].as_str().map(str::len),
                Some(SIZE)
            );
        }

        #[tokio::test]
        async fn forwarder_bridges_stdio_to_the_endpoint_over_the_socket() {
            if !node() {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let fake = fake(Some("sess-1"), || {
                Some(Ok(
                    json!({"content": [{"type": "text", "text": "hi"}], "tools": []}),
                ))
            });
            let (app, seen) = recording(fake.app);
            let (socket, _server) = serve_unix(temp.path(), app);
            let modern_meta = json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
            });
            // Like an MCP client: each request waits for its reply, so the headers arrive in order.
            let script = temp.path().join("forward.mjs");
            std::fs::write(&script, FORWARDER).unwrap();
            let mut child = tokio::process::Command::new("node")
                .arg(&script)
                .arg(&socket)
                .args(["acme.plug", "srv"])
                .env(TOKEN_ENV, CREDENTIAL)
                .env(SESSION_ENV, "sess-1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(
                child.stdout.take().unwrap(),
            ));
            let exchanges = [
                (
                    json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "t", "version": "1"}}})
                    .to_string(),
                    true,
                ),
                (
                    json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
                    false,
                ),
                (list_request().to_string(), true),
                (
                    json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "echo", "arguments": {}, "_meta": modern_meta}})
                    .to_string(),
                    true,
                ),
                ("not json".to_string(), true),
            ];
            let mut replies = Vec::new();
            for (line, answered) in exchanges {
                stdin
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
                if answered {
                    let reply = tokio::time::timeout(DEADLINE, stdout.next_line())
                        .await
                        .expect("the forwarder answers")
                        .unwrap()
                        .expect("a reply line");
                    assert!(!reply.contains(CREDENTIAL));
                    replies.push(serde_json::from_str::<Value>(&reply).unwrap());
                }
            }
            drop(stdin);
            let status = tokio::time::timeout(DEADLINE, child.wait())
                .await
                .expect("the forwarder exits after stdin closes")
                .unwrap();
            assert!(status.success());
            assert_eq!(
                replies[0]["result"]["protocolVersion"], "2025-06-18",
                "{}",
                replies[0]
            );
            assert!(replies[1]["result"]["tools"].is_array(), "{}", replies[1]);
            assert!(replies[1]["result"].get("resultType").is_none());
            assert_eq!(
                replies[2]["result"]["content"][0]["text"], "hi",
                "{}",
                replies[2]
            );
            assert_eq!(
                replies[2]["result"]["resultType"], "complete",
                "{}",
                replies[2]
            );
            assert_eq!(
                replies[3],
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})
            );

            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 4, "the parse error never reaches the socket");
            for headers in seen.iter() {
                assert_eq!(headers[header::HOST], SOCKET_HOST);
                assert_eq!(
                    headers[header::AUTHORIZATION],
                    format!("Bearer {CREDENTIAL}")
                );
                assert_eq!(headers["x-aoe-session"], "sess-1");
            }
            assert!(
                seen[0].get("mcp-protocol-version").is_none(),
                "initialize negotiates the version"
            );
            let (modern, legacy): (Vec<_>, Vec<_>) = seen[1..]
                .iter()
                .partition(|h| h.get("mcp-method").is_some());
            assert_eq!(legacy.len(), 2, "the notification and tools/list");
            for headers in legacy {
                assert_eq!(
                    headers["mcp-protocol-version"], "2025-06-18",
                    "later messages carry it"
                );
                assert!(headers.get("mcp-name").is_none());
            }
            let [modern] = modern.as_slice() else {
                panic!("one 2026-07-28 request expected");
            };
            assert_eq!(modern["mcp-protocol-version"], "2026-07-28");
            assert_eq!(modern["mcp-method"], "tools/call");
            assert_eq!(modern["mcp-name"], "echo");
        }

        /// A line that is valid JSON but no message is refused without taking the
        /// forwarder down.
        #[tokio::test]
        async fn forwarder_refuses_non_object_messages() {
            if !node() {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let fake = fake(Some("sess-1"), || Some(Ok(json!({"tools": []}))));
            let (socket, _server) = serve_unix(temp.path(), fake.app);
            // MCP has no batching since 2025-06-18, so arrays are refused too.
            let lines = [
                "null",
                "42",
                "\"x\"",
                "[]",
                r#"[{"jsonrpc":"2.0","id":9,"method":"tools/list"}]"#,
            ]
            .map(str::to_string)
            .into_iter()
            .chain([list_request().to_string()])
            .collect::<Vec<_>>();
            let out = run(temp.path(), &socket, &lines).await;
            let replies: Vec<Value> = out
                .iter()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            let refused = replies
                .iter()
                .filter(|r| r["id"].is_null() && r["error"]["code"] == -32600)
                .count();
            assert_eq!(refused, 5, "{replies:?}");
            assert!(
                replies.iter().all(|r| r["id"] != 9),
                "a batch never reaches the endpoint"
            );
            assert!(
                replies
                    .iter()
                    .any(|r| r["id"] == 1 && r["result"]["tools"].is_array()),
                "the forwarder keeps serving: {replies:?}"
            );
        }

        #[tokio::test]
        async fn forwarder_turns_failures_into_jsonrpc_errors() {
            if !node() {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
            let app = axum::Router::new().route(
                "/mcp/plugins/{plugin}/{server}",
                any(move |body: String| async move {
                    let id = serde_json::from_str::<Value>(&body).unwrap()["id"].clone();
                    match id.as_i64() {
                        Some(1) => {
                            ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                        }
                        Some(2) => (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "x"})))
                            .into_response(),
                        _ => StatusCode::ACCEPTED.into_response(),
                    }
                }),
            );
            let (socket, _server) = serve_unix(temp.path(), app);
            let request =
                |id: i64| json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"}).to_string();
            let notification =
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();

            let out = by_id(
                &run(
                    temp.path(),
                    &socket,
                    &[request(1), request(2), request(3), notification.clone()],
                )
                .await,
            );
            assert_eq!(out.len(), 3, "{out:?}");
            assert_eq!(out["1"]["result"], json!({}), "SSE is unwrapped");
            for id in ["2", "3"] {
                assert_eq!(out[id]["error"]["code"], -32603, "{id}: {}", out[id]);
            }

            let missing = temp.path().join("missing.sock");
            let out = by_id(&run(temp.path(), &missing, &[request(7), notification]).await);
            assert_eq!(out.len(), 1, "a notification gets no reply: {out:?}");
            let message = out["7"]["error"]["message"].as_str().unwrap();
            assert!(message.contains("unreachable"), "{message}");
        }
    }

    #[tokio::test]
    async fn dropping_a_request_mid_call_sends_one_cancel() {
        let Fake {
            app,
            mut calls,
            mut notes,
        } = fake(Some("sess-1"), || None);
        let request = tokio::spawn({
            let app = app.clone();
            async move { rpc(&app, call_request(json!("req-7"))).await }
        });
        let (id, _, _) = tokio::time::timeout(DEADLINE, calls.recv())
            .await
            .expect("the call reaches the worker")
            .expect("the worker is still referenced");
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        drop(app);

        let mut seen = Vec::new();
        // Every handler holding the worker finishes, closing the channel.
        while let Some(note) = tokio::time::timeout(DEADLINE, notes.recv())
            .await
            .expect("the cancelled handler finishes")
        {
            seen.push(note);
        }
        assert!(id.starts_with("h-fake-"), "{id}");
        assert_eq!(
            seen,
            [(
                "mcp.cancel".to_string(),
                json!({"server": "srv", "session_id": "sess-1", "request_id": id}),
            )],
            "the cancel names the worker request, not the client's JSON-RPC id"
        );
    }
}
