//! Token-based authentication middleware for the web dashboard.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::principal::Principal;
use super::AppState;
use crate::session::mcp::mcp_auth::McpAuthKeyId;

/// Build a Set-Cookie header value with optional Secure flag for HTTPS tunnels.
fn build_cookie(token: &str, secure: bool, max_age_secs: u64) -> String {
    let mut cookie = format!(
        "aoe_token={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        token, max_age_secs
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Write the `aoe_token` Set-Cookie and the companion `x-aoe-token` header into a
/// response's header map.
fn write_token_headers(
    headers: &mut axum::http::HeaderMap,
    token: &str,
    behind_tunnel: bool,
    max_age_secs: u64,
) {
    let cookie = build_cookie(token, behind_tunnel, max_age_secs);
    headers.append(
        header::SET_COOKIE,
        cookie.parse().expect("cookie format must be valid"),
    );
    if let Ok(value) = token.parse() {
        headers.insert("x-aoe-token", value);
    }
}

/// Attach both the Set-Cookie and X-Aoe-Token headers to a response.
async fn attach_token_headers(response: &mut Response, state: &AppState) {
    let Some(current) = state.token_manager.current_token().await else {
        return;
    };
    let max_age = state.token_manager.lifetime_secs().await;
    write_token_headers(
        response.headers_mut(),
        &current,
        state.behind_tunnel,
        max_age,
    );
}

/// Extract all token candidates from the request (cookie, query parameter, and
/// Authorization header).
fn extract_tokens(request: &Request) -> Vec<(&str, TokenSource)> {
    let mut tokens = Vec::new();

    // Check cookie
    if let Some(cookie_header) = request.headers().get(header::COOKIE) {
        if let Ok(cookie_str) = cookie_header.to_str() {
            for cookie in cookie_str.split(';') {
                let cookie = cookie.trim();
                if let Some(value) = cookie.strip_prefix("aoe_token=") {
                    tokens.push((value, TokenSource::Cookie));
                }
            }
        }
    }

    // Check query parameter
    if let Some(query) = request.uri().query() {
        for param in query.split('&') {
            if let Some(value) = param.strip_prefix("token=") {
                tokens.push((value, TokenSource::QueryParam));
            }
        }
    }

    // Check Authorization: Bearer header
    if let Some(auth_header) = request.headers().get(header::AUTHORIZATION) {
        if let Ok(auth_str) = auth_header.to_str() {
            if let Some(value) = auth_str.strip_prefix("Bearer ") {
                tokens.push((value.trim(), TokenSource::Bearer));
            }
        }
    }

    tokens
}

/// Extract all WebSocket sub-protocol values from the request.
fn extract_ws_protocols(request: &Request) -> Vec<String> {
    let mut protocols = Vec::new();
    if let Some(header) = request.headers().get("sec-websocket-protocol") {
        if let Ok(proto_str) = header.to_str() {
            for proto in proto_str.split(',') {
                let trimmed = proto.trim();
                if !trimmed.is_empty() {
                    protocols.push(trimmed.to_string());
                }
            }
        }
    }
    protocols
}

/// The web client offers `aoe-auth` and `aoe-device.` sub-protocols with or without a token.
fn presents_ws_token(request: &Request) -> bool {
    extract_ws_protocols(request)
        .iter()
        .any(|proto| proto != "aoe-auth" && strip_ws_prefix(proto, "aoe-device").is_none())
}

/// Strip a possible trailing slash from a path so suffix matches are not bypassed by
/// `/api/sessions/123/acp/prompt/` (axum routes both forms to the same handler).
fn normalize_path(path: &str) -> &str {
    path.strip_suffix('/').unwrap_or(path)
}

/// Whether a path is served to programs, which get a JSON `401` rather than a redirect to the
/// login page when unauthenticated.
fn is_machine_endpoint(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path.starts_with("/api/")
        // Not under `/api/`, but refused with a 401 like it, never passed through.
        || path.starts_with("/plugin-icons/")
        || path.contains("/ws")
        || (path.starts_with("/sessions/") && path.ends_with("/live-ws"))
        || is_mcp_path(path)
}

/// Whether `path` is the daemon's `/mcp` server (vs. the unrelated REST API).
fn is_mcp_path(path: &str) -> bool {
    path == "/mcp" || path.starts_with("/mcp/")
}

/// Whether a request path is exempt from the passphrase session + device-binding check.
fn is_login_session_exempt(path: &str) -> bool {
    path == "/"
        || path == "/login"
        || path.starts_with("/session/")
        || path.starts_with("/plugins/")
        || path == "/api/login"
        || path == "/api/login/status"
        // The signed token in the body is the credential: a service worker cannot present
        // a device binding, so the handler binds the token to the device's stored
        // subscription and to the login session that subscription belongs to.
        || path == "/api/push/action"
        || path == "/api/login/passkey/start"
        || path == "/api/login/passkey/finish"
        || path == "/api/logout"
        || path == "/theme-bootstrap.js"
        || path.starts_with("/assets/")
        || path == "/manifest.json"
        || path == "/sw.js"
        || path.starts_with("/icon-")
        || path.starts_with("/fonts/")
}

/// Whether the request presents a notification action's signed capability instead of a
/// dashboard token. A service worker cannot renew a token cookie, so the capability, which
/// the handler verifies against this daemon's key, its device and its login session, is the
/// credential.
fn is_signed_capability_route(method: &axum::http::Method, path: &str) -> bool {
    *method == axum::http::Method::POST && normalize_path(path) == "/api/push/action"
}

/// Whether to append a sliding-window refresh of the `aoe_session` cookie on the response
/// for a session-authenticated request.
fn should_refresh_session_cookie(path: &str) -> bool {
    !is_login_session_exempt(path)
}

enum DerivedCaller {
    Plugin(AuthenticatedPluginCaller),
    Oauth(AuthenticatedOauthCaller),
}

pub(crate) fn local_caller(client_ip: IpAddr) -> bool {
    client_ip.to_canonical().is_loopback()
}

const FORWARDING_MARKERS: [&str; 9] = [
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "forwarded",
    "x-real-ip",
    "cf-connecting-ip",
    "cf-ray",
    "cdn-loop",
    "via",
];

pub(crate) fn direct_local_peer(peer: SocketAddr, headers: &axum::http::HeaderMap) -> bool {
    local_caller(peer.ip())
        && !FORWARDING_MARKERS
            .iter()
            .any(|name| headers.contains_key(*name))
}

impl DerivedCaller {
    fn admitted_from(&self, client_ip: IpAddr, direct_local: bool, login_enabled: bool) -> bool {
        match self {
            DerivedCaller::Plugin(_) => true,
            DerivedCaller::Oauth(_) => !login_enabled || direct_local || local_caller(client_ip),
        }
    }

    fn session(&self) -> Option<&str> {
        match self {
            DerivedCaller::Plugin(caller) => caller.session.as_deref(),
            DerivedCaller::Oauth(caller) => Some(&caller.session),
        }
    }

    fn log_accepted(&self, client_ip: IpAddr, path: &str) {
        match self {
            DerivedCaller::Plugin(caller) => tracing::trace!(
                target: "auth.middleware",
                ip = %client_ip,
                path = %path,
                plugin = %caller.plugin,
                server = %caller.server,
                "auth accepted via plugin-server credential"
            ),
            DerivedCaller::Oauth(caller) => tracing::trace!(
                target: "auth.middleware",
                ip = %client_ip,
                path = %path,
                key = %caller.key_id.as_str(),
                "auth accepted via MCP OAuth proxy credential"
            ),
        }
    }

    fn insert_into(self, request: &mut Request) {
        match self {
            DerivedCaller::Plugin(caller) => {
                request.extensions_mut().insert(caller);
            }
            DerivedCaller::Oauth(caller) => {
                request.extensions_mut().insert(caller);
            }
        }
    }
}

/// Whether a request path + method needs an elevated login session (step-up auth, 15-minute
/// passphrase confirmation window).
fn requires_elevation(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;

    let path = normalize_path(path);

    if method == Method::GET || method == Method::HEAD {
        return false;
    }

    // Settings + profile mutations. Settings saves gate in the handler, which
    // elevates the machine-wide leaves and only the profile leaves that need it.
    if path == "/api/default-profile" && method == Method::PATCH {
        return true;
    }
    if path == "/api/profiles" && method == Method::POST {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/profiles/") {
        // Per-profile writes.
        if method == Method::PATCH && (rest.ends_with("/settings") || rest.ends_with("/settings/"))
        {
            return false;
        }
        // Sets one `acp_defaults` model, which `PATCH .../settings` writes without elevation.
        if method == Method::PUT
            && matches!(
                rest.split('/').collect::<Vec<_>>().as_slice(),
                [_, "acp-defaults", _, "model"]
            )
        {
            return false;
        }
        return true;
    }

    // Lets aoe write into agents' own settings files.
    if path == "/api/hooks/approve" && method == Method::POST {
        return true;
    }

    // Adding or removing a passkey changes who can sign in.
    if method == Method::POST
        && (path == "/api/passkeys/register/start" || path == "/api/passkeys/register/finish")
    {
        return true;
    }
    if method == Method::DELETE && path.starts_with("/api/passkeys/") {
        return true;
    }

    // A session's own `mcp.access` layer widens what a leaked session credential can do.
    if method == Method::PATCH {
        if let Some(rest) = path.strip_prefix("/api/sessions/") {
            if matches!(rest.split('/').collect::<Vec<_>>().as_slice(), [id, "mcp-access"] if !id.is_empty())
            {
                return true;
            }
        }
    }

    // Device / login-session management.
    if path == "/api/login/logout-all" && method == Method::POST {
        return true;
    }
    // Adding a device: making its code, then allowing the one that used it.
    if method == Method::POST
        && (path == "/api/login/device-codes"
            || (path.starts_with("/api/login/device-codes/") && path.ends_with("/allow")))
    {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/login/sessions/") {
        if method == Method::DELETE && !rest.is_empty() {
            return true;
        }
    }

    false
}

/// Strip the leading `<prefix>.` from a subprotocol value when present, returning the
/// suffix.
fn strip_ws_prefix<'a>(proto: &'a str, prefix: &str) -> Option<&'a str> {
    let with_dot = proto.strip_prefix(prefix)?;
    with_dot.strip_prefix('.')
}

/// The device-binding secret string as the client sent it, from the header or WS subprotocol.
fn extract_device_binding_secret(request: &Request) -> Option<String> {
    if let Some(value) = request.headers().get("x-aoe-device-binding") {
        if let Ok(s) = value.to_str() {
            if super::login::decode_binding_secret(s).is_some() {
                return Some(s.to_string());
            }
        }
    }
    extract_ws_protocols(request).into_iter().find_map(|proto| {
        let secret = strip_ws_prefix(&proto, "aoe-device")?;
        super::login::decode_binding_secret(secret).map(|_| secret.to_string())
    })
}

/// Extract the device binding secret presented by the client.
pub(crate) fn extract_device_binding(request: &Request) -> Option<Vec<u8>> {
    if let Some(value) = request.headers().get("x-aoe-device-binding") {
        if let Ok(s) = value.to_str() {
            if let Some(bytes) = super::login::decode_binding_secret(s) {
                return Some(bytes);
            }
        }
    }
    for proto in extract_ws_protocols(request) {
        if let Some(secret) = strip_ws_prefix(&proto, "aoe-device") {
            if let Some(bytes) = super::login::decode_binding_secret(secret) {
                return Some(bytes);
            }
        }
    }
    None
}

#[derive(Debug, PartialEq)]
enum TokenSource {
    Cookie,
    QueryParam,
    WebSocketProtocol,
    Bearer,
    /// `X-AoE-Session` plus its matching `HMAC(secret, session_id)` bearer (see
    /// `session_credential_claim` and `session_is_live`).
    SessionCredential,
}

/// Request extension carrying the SHA-256 hash of the bearer token that authenticated this
/// request.
#[derive(Clone, Copy, Debug)]
pub struct AuthenticatedTokenHash(pub [u8; 32]);

/// Request extension carrying the hashed device-binding secret of the browser that made
/// the request, when it presented one. Matches the client hash push subscriptions store.
#[derive(Clone, Copy, Debug)]
pub struct AuthenticatedDeviceClient(pub [u8; 32]);

/// Request extension carrying the login session id used to authenticate the current
/// request.
#[derive(Clone, Debug)]
pub struct AuthenticatedBrowserSession(pub String);

/// Request extension carrying the AoE session id that authenticated the current request via
/// its own `X-AoE-Session` credential. Distinct from [`AuthenticatedBrowserSession`], which
/// carries a browser's passphrase login session.
#[derive(Clone, Debug)]
pub struct AuthenticatedCallerSession(pub String);

/// Request extension marking a `/mcp` request that authenticated with the scoped credential
/// injected into a session's `aoe` entry. It skips the passphrase login, so the tools confine
/// its [`AuthenticatedCallerSession`] to what its access level reaches.
#[derive(Clone, Copy, Debug)]
pub struct ScopedMcpCaller;

/// Request extension marking a request to a plugin MCP endpoint
/// `/mcp/plugins/{plugin}/{server}`. `session` is the calling session when it authenticated
/// with its derived per-plugin-server credential, `None` for the daemon-wide bearer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedPluginCaller {
    pub plugin: String,
    pub server: String,
    pub session: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedOauthCaller {
    pub key_id: McpAuthKeyId,
    pub session: String,
}

fn oauth_endpoint(path: &str) -> Option<McpAuthKeyId> {
    McpAuthKeyId::parse(path.strip_prefix("/mcp/oauth/")?)
}

/// The `(plugin, server)` of exactly `/mcp/plugins/{plugin}/{server}`.
fn plugin_endpoint(path: &str) -> Option<(&str, &str)> {
    let (plugin, server) = path.strip_prefix("/mcp/plugins/")?.split_once('/')?;
    (!plugin.is_empty() && !server.is_empty() && !server.contains('/')).then_some((plugin, server))
}

/// The `X-AoE-Session` header name carrying the id a session credential claims to be.
const SESSION_HEADER: &str = "x-aoe-session";

/// The session id `request` claims via `X-AoE-Session`, if its bearer token equals
/// `HMAC(secret, that session's id)`. Does not check that the session is live; callers must
/// also check [`session_is_live`].
///
/// Kept synchronous and called directly rather than wrapped in an async fn: `Request`'s body is
/// `Send` but not `Sync`, so an async fn taking `&Request` that also awaits breaks the caller's
/// future's `Send` bound, which `axum::middleware::from_fn` requires.
fn session_credential_claim(state: &AppState, request: &Request) -> Option<String> {
    let secret = state.mcp_session_secret.as_ref()?;
    let session_id = request
        .headers()
        .get(SESSION_HEADER)?
        .to_str()
        .ok()?
        .to_string();
    let presented = bearer_token(request)?;
    secret.verify(&session_id, presented).then_some(session_id)
}

/// Whether `session_id` names a session that still exists and is neither archived nor trashed.
async fn session_is_live(state: &AppState, session_id: &str) -> bool {
    state
        .instances
        .read()
        .await
        .iter()
        .any(|inst| inst.id == session_id && !inst.is_archived() && !inst.is_trashed())
}

/// [`session_credential_claim`], but only for `/mcp` itself and only while it is mounted: this
/// credential authenticates that surface alone, never the REST API, WebSocket routes or
/// `/mcp/plugins/...` or `/mcp/oauth/...`, which take a derived credential instead.
fn session_credential_claim_for_mcp(state: &AppState, request: &Request) -> Option<String> {
    let path = request.uri().path();
    if !state.mcp_config.enabled
        || !is_mcp_path(path)
        || path == "/mcp/plugins"
        || path.starts_with("/mcp/plugins/")
        || path == "/mcp/oauth"
        || path.starts_with("/mcp/oauth/")
    {
        return None;
    }
    session_credential_claim(state, request)
}

/// The session id a request to exactly `/mcp` claims via `X-AoE-Session`, if its bearer is
/// that session's scoped credential. Does not check that the session is live. Owned for the
/// same reason as [`plugin_credential_claim`].
fn scoped_mcp_claim(state: &AppState, request: &Request) -> Option<String> {
    if !state.mcp_config.enabled || request.uri().path() != "/mcp" {
        return None;
    }
    let secret = state.mcp_session_secret.as_ref()?;
    let session_id = request.headers().get(SESSION_HEADER)?.to_str().ok()?;
    let presented = extract_tokens(request)
        .into_iter()
        .find(|(_, source)| *source == TokenSource::Bearer)
        .map(|(value, _)| value)?;
    secret
        .verify_scoped_mcp(session_id, presented)
        .then(|| session_id.to_string())
}

fn attach_scoped_caller(request: &mut Request, session_id: String) {
    let extensions = request.extensions_mut();
    extensions.insert(AuthenticatedCallerSession(session_id));
    extensions.insert(ScopedMcpCaller);
}

/// A plugin endpoint request whose bearer is the credential derived for that exact
/// `(plugin, server)` and the session named by `X-AoE-Session`. Owned, because `Request` is not
/// `Sync` and must not be held across an await. Does not check that the session is live.
fn plugin_credential_claim(
    state: &AppState,
    request: &Request,
) -> Option<AuthenticatedPluginCaller> {
    let (plugin, server) = plugin_endpoint(request.uri().path())?;
    let secret = state.mcp_session_secret.as_ref()?;
    let session = request.headers().get(SESSION_HEADER)?.to_str().ok()?;
    let presented = bearer_token(request)?;
    secret
        .verify_plugin_server(plugin, server, session, presented)
        .then(|| AuthenticatedPluginCaller {
            plugin: plugin.to_string(),
            server: server.to_string(),
            session: Some(session.to_string()),
        })
}

fn oauth_credential_claim(state: &AppState, request: &Request) -> Option<AuthenticatedOauthCaller> {
    let key_id = oauth_endpoint(request.uri().path())?;
    let secret = state.mcp_oauth_proxy_secret.as_ref()?;
    let session = request.headers().get(SESSION_HEADER)?.to_str().ok()?;
    let presented = bearer_token(request)?;
    secret
        .verify_oauth_proxy(session, &key_id, presented)
        .then(|| AuthenticatedOauthCaller {
            key_id,
            session: session.to_string(),
        })
}

fn bearer_token(request: &Request) -> Option<&str> {
    extract_tokens(request)
        .into_iter()
        .find(|(_, source)| *source == TokenSource::Bearer)
        .map(|(value, _)| value)
}

fn derived_credential_claim(state: &AppState, request: &Request) -> Option<DerivedCaller> {
    plugin_credential_claim(state, request)
        .map(DerivedCaller::Plugin)
        .or_else(|| oauth_credential_claim(state, request).map(DerivedCaller::Oauth))
}

async fn live_derived_caller(
    state: &AppState,
    claim: Option<DerivedCaller>,
) -> Option<DerivedCaller> {
    let claim = claim?;
    let live = match claim.session() {
        Some(session) => session_is_live(state, session).await,
        None => false,
    };
    live.then_some(claim)
}

/// Each route kind accepts only its own live derived credential.
#[cfg(target_os = "linux")]
pub(super) async fn attach_socket_caller(
    state: &AppState,
    request: &mut Request,
) -> Result<(), StatusCode> {
    let path = request.uri().path();
    let claim = if path.starts_with("/mcp/plugins/") {
        if state.mcp_session_secret.is_none() {
            return Err(StatusCode::NOT_FOUND);
        }
        plugin_credential_claim(state, request).map(DerivedCaller::Plugin)
    } else if path.starts_with("/mcp/oauth/") {
        if state.mcp_oauth_proxy_secret.is_none() {
            return Err(StatusCode::NOT_FOUND);
        }
        oauth_credential_claim(state, request).map(DerivedCaller::Oauth)
    } else {
        None
    };
    let caller = live_derived_caller(state, claim)
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;
    caller.insert_into(request);
    Ok(())
}

/// The caller for a plugin endpoint request that authenticated by any means other than the
/// derived credential (daemon-wide bearer, login session, or an open gate): no session.
fn daemon_plugin_caller(path: &str) -> Option<AuthenticatedPluginCaller> {
    let (plugin, server) = plugin_endpoint(path)?;
    Some(AuthenticatedPluginCaller {
        plugin: plugin.to_string(),
        server: server.to_string(),
        session: None,
    })
}

/// `&mut Request` is `Send` without `Request: Sync`, so this can await.
async fn attach_caller_session(state: &AppState, request: &mut Request) {
    let claim = derived_credential_claim(state, request);
    let derived = live_derived_caller(state, claim).await;
    attach_resolved_caller(state, request, derived).await;
}

async fn attach_resolved_caller(
    state: &AppState,
    request: &mut Request,
    derived: Option<DerivedCaller>,
) {
    if let Some(caller) = derived {
        caller.insert_into(request);
        return;
    }
    if let Some(caller) = daemon_plugin_caller(request.uri().path()) {
        request.extensions_mut().insert(caller);
        return;
    }
    if let Some(claimed) = scoped_mcp_claim(state, request) {
        if session_is_live(state, &claimed).await {
            attach_scoped_caller(request, claimed);
            return;
        }
    }
    let Some(claimed) = session_credential_claim_for_mcp(state, request) else {
        return;
    };
    if session_is_live(state, &claimed).await {
        request
            .extensions_mut()
            .insert(AuthenticatedCallerSession(claimed));
    }
}

/// Pure elevation decision, extracted so the matrix is unit-testable without standing up
/// `AppState`.
fn elevation_verdict(
    login_enabled: bool,
    local_owner: bool,
    session_elevated: Option<bool>,
) -> bool {
    if !login_enabled || local_owner {
        return true;
    }
    session_elevated.unwrap_or(false)
}

/// Shared resolver for handler-side (body-shape) elevation gates.
pub(crate) async fn handler_elevated(
    state: &AppState,
    session: Option<&AuthenticatedBrowserSession>,
    local_owner: bool,
) -> bool {
    let session_elevated = match session {
        Some(AuthenticatedBrowserSession(id)) => Some(state.login_manager.is_elevated(id).await),
        None => None,
    };
    elevation_verdict(
        state.login_manager.is_enabled(),
        local_owner,
        session_elevated,
    )
}

/// A plugin page frame load and the page tickets it carries.
struct PageTicketClaim {
    plugin_id: String,
    page_id: String,
    tickets: Vec<String>,
}

/// A GET that cannot send the device binding header and what stands in for it.
enum UnboundClaim {
    PageTicket(PageTicketClaim),
    /// A plugin icon `<img>` load: the live session alone suffices.
    PluginIcon,
}

fn unbound_claim(request: &Request) -> Option<UnboundClaim> {
    if request.method() != axum::http::Method::GET {
        return None;
    }
    if let Some(id) = request.uri().path().strip_prefix("/plugin-icons/") {
        return (!id.is_empty() && !id.contains('/')).then_some(UnboundClaim::PluginIcon);
    }
    page_ticket_claim(request).map(UnboundClaim::PageTicket)
}

/// Set only for exactly `/api/plugins/{id}/pages/{page_id}`.
fn page_ticket_claim(request: &Request) -> Option<PageTicketClaim> {
    let rest = request.uri().path().strip_prefix("/api/plugins/")?;
    let (plugin_id, rest) = rest.split_once('/')?;
    let page_id = rest.strip_prefix("pages/")?;
    if plugin_id.is_empty() || page_id.is_empty() || page_id.contains('/') {
        return None;
    }
    Some(PageTicketClaim {
        plugin_id: plugin_id.to_string(),
        page_id: page_id.to_string(),
        tickets: super::login::extract_page_tickets(request),
    })
}

/// A bound session presents its binding. A frame load cannot, so on a plugin page route
/// a ticket that session minted for that exact page stands in for it; a plugin icon needs
/// only the live session.
async fn session_valid(
    state: &AppState,
    session_id: &str,
    binding: Option<&[u8]>,
    claim: Option<UnboundClaim>,
) -> bool {
    if let Some(binding) = binding {
        return state
            .login_manager
            .validate_session(session_id, binding)
            .await;
    }
    let claim = match claim {
        Some(UnboundClaim::PageTicket(claim)) => claim,
        Some(UnboundClaim::PluginIcon) => {
            return state.login_manager.session_live(session_id).await
        }
        None => return false,
    };
    for ticket in &claim.tickets {
        if state
            .login_manager
            .page_ticket_valid(ticket, session_id, &claim.plugin_id, &claim.page_id)
            .await
        {
            return true;
        }
    }
    false
}

/// Passphrase login wall used when the token gate is disabled (`--auth=passphrase`).
async fn run_passphrase_wall(
    state: &AppState,
    mut request: Request,
    client_ip: IpAddr,
    direct_local: bool,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let method = request.method().clone();

    // A verified derived credential on its own endpoint for a live session is already scoped to
    // one server of that session, so it skips the login.
    let claim = derived_credential_claim(state, &request);
    if let Some(caller) = live_derived_caller(state, claim)
        .await
        .filter(|caller| caller.admitted_from(client_ip, direct_local, true))
    {
        caller.log_accepted(client_ip, &path);
        caller.insert_into(&mut request);
        return next.run(request).await;
    }

    // The scoped credential of a live session is confined to that session's own tree by the
    // `/mcp` tools, so, like a plugin credential, it skips the login on `/mcp` alone.
    if let Some(claimed) = scoped_mcp_claim(state, &request) {
        if session_is_live(state, &claimed).await {
            tracing::debug!(
                target: "auth",
                ip = %client_ip,
                session = %claimed,
                "scoped /mcp credential accepted past the passphrase wall"
            );
            attach_scoped_caller(&mut request, claimed);
            return next.run(request).await;
        }
    }

    if is_login_session_exempt(&path) {
        return next.run(request).await;
    }

    let session_id = super::login::extract_login_session(&request);
    let presented_binding = extract_device_binding(&request);

    let has_valid_session = match &session_id {
        Some(id) => {
            let claim = unbound_claim(&request);
            session_valid(state, id, presented_binding.as_deref(), claim).await
        }
        None => false,
    };

    if !has_valid_session {
        if is_machine_endpoint(&path) {
            tracing::warn!(
                target: "auth",
                ip = %client_ip,
                path = %path,
                had_session_cookie = session_id.is_some(),
                had_device_binding = presented_binding.is_some(),
                "passphrase wall: rejecting api/ws with 401"
            );
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "error": "login_required",
                    "message": "Passphrase login required"
                })),
            )
                .into_response();
        }
        return axum::response::Redirect::temporary("/login").into_response();
    }

    let session_id = session_id.expect("valid session implies session_id exists");

    if requires_elevation(&method, &path) && !state.login_manager.is_elevated(&session_id).await {
        tracing::info!(
            target: "auth.passphrase",
            ip = %client_ip,
            path = %path,
            "passphrase wall: sensitive route required elevation; returning 403"
        );
        return (
            StatusCode::FORBIDDEN,
            crate::daemon::ApiErrorCode::ElevationRequired.header(),
            axum::Json(serde_json::json!({
                "error": "elevation_required",
                "message": "Re-enter the passphrase to continue"
            })),
        )
            .into_response();
    }

    request
        .extensions_mut()
        .insert(AuthenticatedBrowserSession(session_id.clone()));
    request.extensions_mut().insert(Principal::Device);
    // Not a live derived caller: the check at the top returned for one.
    attach_resolved_caller(state, &mut request, None).await;

    let mut response = next.run(request).await;

    // Refresh login session cookie (sliding window), unless the session was signed out
    // while the handler ran.
    if state.login_manager.session_live(&session_id).await {
        let login_cookie = super::login::build_login_cookie(&session_id, state.behind_tunnel);
        response.headers_mut().append(
            header::SET_COOKIE,
            login_cookie.parse().expect("cookie format must be valid"),
        );
    }

    response
}

#[derive(Clone, Copy, Debug)]
pub struct CredentialFreeCaller(pub IpAddr);

#[derive(Clone, Copy, Debug)]
pub struct CallerAddress(pub IpAddr);

pub(super) fn rate_limited_response(remaining_secs: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [("Retry-After", remaining_secs.to_string())],
        axum::Json(serde_json::json!({
            "error": "rate_limited",
            "message": format!(
                "Too many failed attempts. Try again in {} seconds.",
                remaining_secs
            )
        })),
    )
        .into_response()
}

pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(secret) = extract_device_binding_secret(&request) {
        request
            .extensions_mut()
            .insert(AuthenticatedDeviceClient(super::push::sha256_token(
                &secret,
            )));
    }
    // The listeners stamp the connection's identity as a `ConnectInfo`: the
    // Unix one from SO_PEERCRED, the TCP one from the accepted address. It is
    // read off the request rather than taken as an extractor, because the two
    // listeners stamp different payloads and a required extractor would fail
    // on the one that stamps the other.
    let (peer_uid, addr) = match request
        .extensions()
        .get::<ConnectInfo<super::peer::ConnectionPeer>>()
    {
        Some(ConnectInfo(super::peer::ConnectionPeer::UnixOwner { uid })) => {
            (Some(*uid), SocketAddr::from(([0, 0, 0, 0], 0)))
        }
        Some(ConnectInfo(super::peer::ConnectionPeer::Tcp(addr))) => (None, *addr),
        // A request with no stamped identity is a non-local caller, not a
        // failed request.
        None => (
            None,
            request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr)
                .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0))),
        ),
    };
    let client_ip = state.ingress(addr, request.headers()).client_ip;
    let direct_local = direct_local_peer(addr, request.headers());
    request
        .extensions_mut()
        .insert(CallerAddress(match peer_uid {
            Some(_) => IpAddr::from(std::net::Ipv4Addr::LOCALHOST),
            None => client_ip,
        }));

    if let Some(uid) = peer_uid {
        // The socket's owner is identified by the kernel, not by anything the
        // caller can present, so it needs none of the credential branches and
        // never reaches a state that can fail them.
        request
            .extensions_mut()
            .insert(Principal::LocalPeer { uid });
        attach_caller_session(&state, &mut request).await;
        return next.run(request).await;
    }

    if let Some(why) = super::access::credential_free_route(request.method(), request.uri().path())
    {
        if let Some(remaining_secs) = state.rate_limiter.check_locked_any(client_ip).await {
            return rate_limited_response(remaining_secs);
        }
        tracing::trace!(target: "auth.middleware", path = %super::router::log_route(&request), why, "credential-free route");
        request
            .extensions_mut()
            .insert(CredentialFreeCaller(client_ip));
        return next.run(request).await;
    }
    // The refusals below log the path, and this one may hold a key.
    if super::api::plugin_files::is_page_file_path(request.uri().path()) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    // Trace structured view ws specifically so we can see whether the browser ever reached
    // the server when the structured view live updates get stuck.
    if request.uri().path().contains("/acp/ws") {
        let token_sources: Vec<&'static str> = extract_tokens(&request)
            .iter()
            .map(|(_, src)| match src {
                TokenSource::Cookie => "cookie",
                TokenSource::QueryParam => "query",
                TokenSource::Bearer => "bearer",
                TokenSource::WebSocketProtocol => "ws-proto",
                TokenSource::SessionCredential => "session-credential",
            })
            .collect();
        let ws_protocols = extract_ws_protocols(&request);
        tracing::debug!(
            target: "auth",
            ip = %client_ip,
            token_sources = ?token_sources,
            ws_protocol_count = ws_protocols.len(),
            "auth_middleware entered for structured view ws"
        );
    }

    // Token gate disabled (--auth=none or --auth=passphrase).
    if state.token_manager.is_no_auth().await {
        static NO_AUTH_LOGGED: std::sync::Once = std::sync::Once::new();
        if state.login_manager.is_enabled() {
            NO_AUTH_LOGGED.call_once(|| {
                tracing::info!(
                    target: "auth.token",
                    "token gate disabled (--auth=passphrase); passphrase login wall remains active"
                );
            });
            request
                .extensions_mut()
                .insert(AuthenticatedTokenHash([0u8; 32]));
            return run_passphrase_wall(&state, request, client_ip, direct_local, next).await;
        }
        NO_AUTH_LOGGED.call_once(|| {
            tracing::info!(
                target: "auth.token",
                "running in no-auth mode; requests pass through without token check"
            );
        });
        request
            .extensions_mut()
            .insert(AuthenticatedTokenHash([0u8; 32]));
        request.extensions_mut().insert(Principal::TokenHolder);
        attach_caller_session(&state, &mut request).await;
        return next.run(request).await;
    }

    // Rate limit check BEFORE token validation
    if let Some(remaining_secs) = state
        .rate_limiter
        // Every budget, not just the token one: a valid bearer must not reset
        // a passphrase budget that is already counting down.
        .check_locked_any(client_ip)
        .await
    {
        tracing::warn!(
            target: "auth.rate_limit",
            ip = %client_ip,
            remaining_secs,
            "rejecting request from locked-out IP"
        );
        return rate_limited_response(remaining_secs);
    }

    // Steady-state path.
    let login_enabled = state.login_manager.is_enabled();
    let presented_session_id = if login_enabled {
        super::login::extract_login_session(&request)
    } else {
        None
    };
    let presented_binding = if login_enabled {
        extract_device_binding(&request)
    } else {
        None
    };
    let session_valid = match &presented_session_id {
        Some(id) => {
            let claim = unbound_claim(&request);
            session_valid(&state, id, presented_binding.as_deref(), claim).await
        }
        None => false,
    };

    if session_valid {
        let session_id = presented_session_id.expect("session_valid implies session_id exists");
        return handle_session_authenticated(&state, client_ip, request, next, session_id).await;
    }

    // A browser can drop the token cookie, a frame load's only credential, so the dashboard puts
    // a one-time ticket in the frame's address. It opens that page alone: the request gets no
    // principal and the response no token.
    let page_frame = match unbound_claim(&request) {
        Some(UnboundClaim::PageTicket(claim)) if !login_enabled => Some(claim),
        _ => None,
    };
    let ticket = request
        .uri()
        .query()
        .and_then(|q| q.strip_prefix("ticket="));
    if let (Some(claim), Some(ticket)) = (&page_frame, ticket) {
        let redeemed = state
            .login_manager
            .redeem_page_ticket(ticket, &claim.plugin_id, &claim.page_id)
            .await;
        if redeemed {
            return next.run(request).await;
        }
    }

    // Token-check path.
    let mut matched_source = None;
    let mut needs_upgrade = false;
    let mut matched_token_hash: Option<[u8; 32]> = None;
    let mut caller_session: Option<String> = None;
    let mut derived_caller: Option<DerivedCaller> = None;

    let claim = derived_credential_claim(&state, &request);
    if let Some(caller) = live_derived_caller(&state, claim)
        .await
        .filter(|caller| caller.admitted_from(client_ip, direct_local, login_enabled))
    {
        matched_source = Some(TokenSource::SessionCredential);
        derived_caller = Some(caller);
    }

    let mut scoped_caller = false;
    if let Some(claimed) = scoped_mcp_claim(&state, &request) {
        if session_is_live(&state, &claimed).await {
            matched_source = Some(TokenSource::SessionCredential);
            caller_session = Some(claimed);
            scoped_caller = true;
        }
    }

    if let Some(claimed_session_id) = session_credential_claim_for_mcp(&state, &request) {
        if session_is_live(&state, &claimed_session_id).await {
            matched_source = Some(TokenSource::SessionCredential);
            matched_token_hash = bearer_token(&request).map(super::push::sha256_token);
            caller_session = Some(claimed_session_id);
        }
    }

    if matched_source.is_none() {
        for (token_value, source) in extract_tokens(&request) {
            let (valid, upgrade) = state.token_manager.validate(token_value).await;
            if valid {
                matched_source = Some(source);
                needs_upgrade = upgrade;
                matched_token_hash = Some(super::push::sha256_token(token_value));
                break;
            }
        }
    }

    // WebSocket sub-protocol fallback.
    if matched_source.is_none() {
        for proto in extract_ws_protocols(&request) {
            let candidate = strip_ws_prefix(&proto, "aoe-token").unwrap_or(&proto);
            let (valid, upgrade) = state.token_manager.validate(candidate).await;
            if valid {
                matched_source = Some(TokenSource::WebSocketProtocol);
                needs_upgrade = upgrade;
                matched_token_hash = Some(super::push::sha256_token(candidate));
                break;
            }
        }
    }

    let Some(source) = matched_source else {
        // No valid token and no valid session.
        let path = request.uri().path();
        if is_signed_capability_route(request.method(), path) {
            return next.run(request).await;
        }
        if !is_machine_endpoint(path) {
            return next.run(request).await;
        }
        let tokens = extract_tokens(&request);
        let presented_token =
            tokens.iter().any(|(value, _)| !value.is_empty()) || presents_ws_token(&request);
        let locked = presented_token
            && state
                .rate_limiter
                .record_failure(client_ip, super::rate_limit::AuthBudget::Token)
                .await;
        let reason = if presented_token {
            "invalid"
        } else {
            "missing"
        };
        tracing::warn!(
            target: "auth.middleware",
            ip = %client_ip,
            path = %path,
            locked = locked,
            reason = %reason,
            "auth rejected"
        );
        let mut response = if page_frame.is_some() {
            super::api::plugins::page_sign_in_failed()
        } else {
            (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "error": "unauthorized",
                    "message": "Invalid or missing auth token"
                })),
            )
                .into_response()
        };
        if tokens
            .iter()
            .any(|(_, source)| matches!(source, TokenSource::Cookie))
        {
            response.headers_mut().append(
                header::SET_COOKIE,
                build_cookie("", state.behind_tunnel, 0)
                    .parse()
                    .expect("cookie format must be valid"),
            );
        }
        return response;
    };

    let derived_credential = derived_caller.is_some() || scoped_caller;
    // Token valid: record success, stamp owner, record device. A derived credential proves no
    // token, so it neither resets the IP's token budget nor makes its caller a token holder.
    if !derived_credential {
        state
            .rate_limiter
            .record_success(client_ip, super::rate_limit::AuthBudget::Token)
            .await;
    }
    tracing::trace!(
        target: "auth.middleware",
        ip = %client_ip,
        path = %request.uri().path(),
        source = ?source,
        "auth accepted via token (bootstrap)"
    );
    if let Some(hash) = matched_token_hash {
        request
            .extensions_mut()
            .insert(AuthenticatedTokenHash(hash));
    }
    if !derived_credential {
        request.extensions_mut().insert(Principal::TokenHolder);
    }
    if let Some(session_id) = caller_session {
        if scoped_caller {
            attach_scoped_caller(&mut request, session_id);
        } else {
            request
                .extensions_mut()
                .insert(AuthenticatedCallerSession(session_id));
        }
    }
    let path = request.uri().path().to_string();
    match derived_caller {
        Some(caller) => {
            caller.log_accepted(client_ip, &path);
            caller.insert_into(&mut request);
        }
        None => {
            if let Some(caller) = daemon_plugin_caller(&path) {
                request.extensions_mut().insert(caller);
            }
        }
    }
    // Refresh the token cookie on every token-authenticated answer so its Max-Age slides with use,
    // except immutable static assets: a shared cache could store X-Aoe-Token and hand it out.
    let should_attach_token = !path.starts_with("/assets/")
        && (matches!(
            source,
            TokenSource::QueryParam | TokenSource::Bearer | TokenSource::Cookie
        ) || needs_upgrade);

    let login_exempt = is_login_session_exempt(&path);
    // A verified derived credential is scoped to one server of a live session, so, like a
    // login-exempt path, it needs no login.
    if login_enabled && !login_exempt && !derived_credential {
        tracing::warn!(
            target: "auth",
            ip = %client_ip,
            path = %path,
            had_session_cookie = presented_session_id.is_some(),
            had_device_binding = presented_binding.is_some(),
            "valid token but no session on non-login-exempt path; returning login_required"
        );
        if is_machine_endpoint(&path) {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "error": "login_required",
                    "message": "Passphrase login required"
                })),
            )
                .into_response();
        } else {
            let mut response = axum::response::Redirect::temporary("/login").into_response();
            if should_attach_token {
                attach_token_headers(&mut response, &state).await;
            }
            return response;
        }
    }

    // Bootstrap routes and token-only mode have no passphrase session requirement.
    let mut response = next.run(request).await;
    // The browser replays a cached answer's headers, so its token could replace a newer one.
    let immutable = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("immutable"));
    if should_attach_token && !immutable {
        attach_token_headers(&mut response, &state).await;
    }
    response
}

/// Steady-state handler for a bound device.
async fn handle_session_authenticated(
    state: &Arc<AppState>,
    client_ip: IpAddr,
    mut request: Request,
    next: Next,
    session_id: String,
) -> Response {
    state
        .rate_limiter
        .record_success(client_ip, super::rate_limit::AuthBudget::Token)
        .await;
    tracing::trace!(
        target: "auth.middleware",
        ip = %client_ip,
        path = %request.uri().path(),
        "auth accepted via session+binding"
    );

    let owner_hash = match state.token_manager.current_token().await {
        Some(t) => super::push::sha256_token(&t),
        None => [0u8; 32],
    };
    request
        .extensions_mut()
        .insert(AuthenticatedTokenHash(owner_hash));

    let path = request.uri().path().to_string();
    let method = request.method().clone();

    if requires_elevation(&method, &path) && !state.login_manager.is_elevated(&session_id).await {
        tracing::info!(
            target: "auth.passphrase",
            ip = %client_ip,
            path = %path,
            "sensitive route required elevation; returning 403 elevation_required"
        );
        return (
            StatusCode::FORBIDDEN,
            crate::daemon::ApiErrorCode::ElevationRequired.header(),
            axum::Json(serde_json::json!({
                "error": "elevation_required",
                "message": "Re-enter the passphrase to continue"
            })),
        )
            .into_response();
    }

    request
        .extensions_mut()
        .insert(AuthenticatedBrowserSession(session_id.clone()));
    request.extensions_mut().insert(Principal::Device);
    attach_caller_session(state, &mut request).await;

    let mut response = next.run(request).await;

    // A session signed out while the handler ran gets no refresh: it would replace the
    // cookie of the session this browser signed in with since.
    if should_refresh_session_cookie(&path) && state.login_manager.session_live(&session_id).await {
        let login_cookie = super::login::build_login_cookie(&session_id, state.behind_tunnel);
        response.headers_mut().append(
            header::SET_COOKIE,
            login_cookie.parse().expect("cookie format must be valid"),
        );
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_request_with_headers(headers: Vec<(&'static str, &'static str)>) -> Request {
        let mut builder = Request::builder().uri("/api/sessions");
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn elevation_requires_owner_authority_or_an_elevated_session() {
        for (enabled, owner, elevated, expected) in [
            (false, false, None, true),
            (true, true, None, true),
            (true, true, Some(false), true),
            (true, false, None, false),
            (true, false, Some(false), false),
            (true, false, Some(true), true),
        ] {
            assert_eq!(elevation_verdict(enabled, owner, elevated), expected);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_locked_ip_is_refused_even_with_a_valid_bearer() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("secret-token".to_string()),
            |_| {},
        );
        let app = axum::Router::new()
            .route("/api/probe", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));
        let get =
            || {
                let mut request = Request::builder()
                    .uri("/api/probe")
                    .header("host", "localhost")
                    .header("authorization", "Bearer secret-token")
                    .body(axum::body::Body::empty())
                    .unwrap();
                request.extensions_mut().insert(ConnectInfo(
                    super::super::peer::ConnectionPeer::Tcp("127.0.0.1:1234".parse().unwrap()),
                ));
                app.clone().oneshot(request)
            };

        assert_eq!(get().await.unwrap().status(), StatusCode::OK);
        let ip = "127.0.0.1".parse().unwrap();
        let budget = super::super::rate_limit::AuthBudget::Token;
        state.rate_limiter.lock_for_test(ip, budget).await;
        let res = get().await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        let secs: u64 = res.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(secs > 0);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "rate_limited");
        assert!(payload["message"]
            .as_str()
            .unwrap()
            .contains(&secs.to_string()));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cookie_only_session_slides_the_token_cookie_and_header() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("secret-token".to_string()),
            |_| {},
        );
        let app = axum::Router::new()
            .route("/api/probe", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));
        let mut request = Request::builder()
            .uri("/api/probe")
            .header("host", "localhost")
            .header("cookie", "aoe_token=secret-token")
            .body(axum::body::Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(super::super::peer::ConnectionPeer::Tcp(
                "127.0.0.1:1234".parse().unwrap(),
            )));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookies: Vec<&str> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("aoe_token=secret-token;")
                    && cookie.contains("Max-Age=3600")),
            "{cookies:?}"
        );
        assert_eq!(
            response
                .headers()
                .get("x-aoe-token")
                .and_then(|v| v.to_str().ok()),
            Some("secret-token")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn static_assets_and_immutable_answers_do_not_attach_token_headers() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("secret-token".to_string()),
            |_| {},
        );
        let app = axum::Router::new()
            .route(
                "/assets/index-abc123.js",
                axum::routing::get(|| async { "js" }),
            )
            .route(
                "/api/media",
                axum::routing::get(|| async {
                    let cache = "private, max-age=31536000, immutable";
                    ([(header::CACHE_CONTROL, cache)], "png")
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));
        for path in ["/assets/index-abc123.js", "/api/media"] {
            let mut request = Request::builder()
                .uri(path)
                .header("host", "localhost")
                .header("cookie", "aoe_token=secret-token")
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(super::super::peer::ConnectionPeer::Tcp(
                    "127.0.0.1:1234".parse().unwrap(),
                )));
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.headers().get("x-aoe-token").is_none(), "{path}");
            assert_eq!(
                response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .count(),
                0
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn middleware_stamps_the_principal_of_each_credential() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            Some("test-token".to_string()),
            |_| {},
        );
        let app = axum::Router::new()
            .route(
                "/api/probe",
                axum::routing::get(|principal: Option<axum::Extension<Principal>>| async move {
                    format!("{:?}", principal.map(|p| p.0))
                }),
            )
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
        let uid = nix::unistd::geteuid().as_raw();
        let tcp = || {
            ConnectInfo(super::super::peer::ConnectionPeer::Tcp(
                "127.0.0.1:1234".parse().unwrap(),
            ))
        };
        for (peer, bearer, expected) in [
            (
                ConnectInfo(super::super::peer::ConnectionPeer::UnixOwner { uid }),
                None,
                format!("Some(LocalPeer {{ uid: {uid} }})"),
            ),
            (tcp(), Some("test-token"), "Some(TokenHolder)".to_string()),
        ] {
            let mut request = Request::builder()
                .uri("/api/probe")
                .header("host", "localhost");
            if let Some(token) = bearer {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let mut request = request.body(axum::body::Body::empty()).unwrap();
            request.extensions_mut().insert(peer);
            let response = app.clone().oneshot(request).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(body, expected.as_bytes());
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tcp_never_inherits_unix_owner_login_or_elevation_authority() {
        use crate::server::login::LoginManager;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        for token in [None, Some("test-token")] {
            for ingress in [false, true] {
                let state =
                    crate::server::test_support::build_test_app_state_with_policy_configured(
                        Vec::new(),
                        vec!["localhost".into()],
                        Vec::new(),
                        token.map(str::to_string),
                        |state| {
                            state.login_manager = Arc::new(LoginManager::new(Some("passphrase")));
                            state.behind_tunnel = ingress;
                        },
                    );
                let app = crate::server::test_support::build_router_for_test(state);
                for forwarded in [
                    None,
                    Some(("x-forwarded-for", "203.0.113.5")),
                    Some(("forwarded", "invalid")),
                    Some(("x-real-ip", "")),
                    Some(("cf-connecting-ip", "127.0.0.1")),
                ] {
                    for address in ["127.0.0.1:1234", "[::1]:1234"] {
                        let mut request = Request::builder()
                            .uri("/api/sessions")
                            .header("host", "localhost");
                        if let Some(token) = token {
                            request = request.header("authorization", format!("Bearer {token}"));
                        }
                        if let Some((name, value)) = forwarded {
                            request = request.header(name, value);
                        }
                        let mut request = request.body(axum::body::Body::empty()).unwrap();
                        request.extensions_mut().insert(ConnectInfo(
                            super::super::peer::ConnectionPeer::Tcp(address.parse().unwrap()),
                        ));
                        assert_eq!(
                            app.clone().oneshot(request).await.unwrap().status(),
                            StatusCode::UNAUTHORIZED,
                            "{address} ingress={ingress} forwarded={forwarded:?}"
                        );
                    }
                }
                let mut request = Request::builder()
                    .uri("/api/about")
                    .header("host", "localhost")
                    .body(axum::body::Body::empty())
                    .unwrap();
                request.extensions_mut().insert(ConnectInfo(
                    super::super::peer::ConnectionPeer::UnixOwner {
                        uid: nix::unistd::geteuid().as_raw(),
                    },
                ));
                assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn live_terminal_routes_require_machine_credentials() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        for suffix in ["live-ws", "terminal/live-ws", "container-terminal/live-ws"] {
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vec!["localhost".into()],
                Vec::new(),
                Some("test-token".into()),
                |_| {},
            );
            let app = crate::server::test_support::build_router_for_test(state);
            for trailing in ["", "/"] {
                for authorization in [None, Some("Bearer wrong-token")] {
                    let mut request = Request::builder()
                        .uri(format!("/sessions/missing/{suffix}{trailing}"))
                        .header("host", "localhost");
                    if let Some(authorization) = authorization {
                        request = request.header("authorization", authorization);
                    }
                    let response = app
                        .clone()
                        .oneshot(request.body(axum::body::Body::empty()).unwrap())
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                }
            }
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/api/about")
                        .header("host", "localhost")
                        .header("authorization", "Bearer test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    /// A response for a session that was signed out while its handler ran must not set that
    /// session's cookie again: it would replace the cookie of the session signed in since.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_cookie_refresh_for_a_session_signed_out_during_the_request() {
        use crate::server::login::LoginManager;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let binding = [0xAB; 32];
        for token in [None, Some("secret-token")] {
            let login = Arc::new(LoginManager::new(Some("passphrase")));
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vec!["localhost".to_string()],
                Vec::new(),
                token.map(str::to_string),
                |state| state.login_manager = login.clone(),
            );
            let app = axum::Router::new()
                .route(
                    "/api/probe",
                    axum::routing::get({
                        let login = login.clone();
                        move |axum::extract::Query(q): axum::extract::Query<
                            std::collections::HashMap<String, String>,
                        >| async move {
                            if let Some(id) = q.get("revoke") {
                                login.revoke_session(id).await;
                            }
                            "ok"
                        }
                    }),
                )
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    auth_middleware,
                ));

            for revoke in [false, true] {
                let session_id = login
                    .create_session(&binding, "203.0.113.7", "test-agent")
                    .await;
                let uri = if revoke {
                    format!("/api/probe?revoke={session_id}")
                } else {
                    "/api/probe".to_string()
                };
                let mut request = Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .header("cookie", format!("aoe_session={session_id}"))
                    .header("x-aoe-device-binding", URL_SAFE_NO_PAD.encode(binding))
                    .body(axum::body::Body::empty())
                    .unwrap();
                request.extensions_mut().insert(ConnectInfo(
                    "203.0.113.7:5555".parse::<SocketAddr>().unwrap(),
                ));
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{token:?} revoke={revoke}"
                );
                let refreshed = response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .filter_map(|value| value.to_str().ok())
                    .any(|value| value.starts_with(&format!("aoe_session={session_id}")));
                assert_eq!(refreshed, !revoke, "{token:?} revoke={revoke}");
            }
        }
    }

    #[test]
    fn extract_device_binding_reads_header_or_ws_subprotocol() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let raw = [0xAB; 32];
        let encoded = URL_SAFE_NO_PAD.encode(raw);
        let from_header = build_request_with_headers(vec![(
            "x-aoe-device-binding",
            Box::leak(encoded.clone().into_boxed_str()),
        )]);
        assert_eq!(
            extract_device_binding(&from_header).as_deref(),
            Some(&raw[..])
        );

        let proto = format!("aoe-token.tok123, aoe-device.{encoded}");
        let from_ws = build_request_with_headers(vec![(
            "sec-websocket-protocol",
            Box::leak(proto.into_boxed_str()),
        )]);
        assert_eq!(extract_device_binding(&from_ws).as_deref(), Some(&raw[..]));

        assert!(extract_device_binding(&build_request_with_headers(vec![])).is_none());
        let malformed = build_request_with_headers(vec![(
            "x-aoe-device-binding",
            "not-base64-and-wrong-length",
        )]);
        assert!(extract_device_binding(&malformed).is_none());

        assert_eq!(strip_ws_prefix("aoe-token.abc", "aoe-token"), Some("abc"));
        assert_eq!(strip_ws_prefix("aoe-device.xyz", "aoe-device"), Some("xyz"));
        // No leading dot -> not a prefixed value, just a coincidentally matching string.
        assert_eq!(strip_ws_prefix("aoe-tokenabc", "aoe-token"), None);
        assert_eq!(strip_ws_prefix("graphql-ws", "aoe-token"), None);
    }

    /// Regression test for the token-cookie clobber bug: the middleware appends its
    /// cookie instead of replacing whatever the handler already set.
    #[test]
    fn write_token_headers_preserves_prior_set_cookie() {
        use axum::http::{HeaderMap, HeaderValue};

        let mut headers = HeaderMap::new();
        headers.insert(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "aoe_session=abc; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000",
            ),
        );
        write_token_headers(&mut headers, "tok123", false, 14400);

        let cookies: Vec<String> = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_string)
            .collect();
        assert_eq!(
            cookies.len(),
            2,
            "both Set-Cookie values must survive: {cookies:?}"
        );
        for needle in ["aoe_session=abc", "aoe_token=tok123"] {
            assert!(cookies.iter().any(|c| c.contains(needle)), "{cookies:?}");
        }
        assert_eq!(
            headers.get("x-aoe-token").and_then(|v| v.to_str().ok()),
            Some("tok123")
        );

        let insecure = build_cookie("mytoken", false, 14400);
        for needle in [
            "aoe_token=mytoken",
            "HttpOnly",
            "SameSite=Strict",
            "Max-Age=14400",
        ] {
            assert!(insecure.contains(needle), "{insecure:?} lacks {needle}");
        }
        assert!(!insecure.contains("Secure"));
        assert!(build_cookie("mytoken", true, 14400).contains("Secure"));
    }

    /// The login-bootstrap allow-list, and the sliding-window refresh that tracks it.
    /// A refresh on an exempt path would clobber the logout that just cleared the
    /// cookie, so the two must stay in lockstep apart from `/api/login/elevate`,
    /// which is session-gated and so does slide the window.
    #[test]
    fn login_session_exempt_paths_are_not_refreshed() {
        let exempt = [
            "/",
            "/login",
            "/session/abc",
            "/session/2626c6af68754732",
            "/plugins/github/prs",
            "/api/login",
            "/api/login/status",
            "/api/login/passkey/start",
            "/api/login/passkey/finish",
            "/api/logout",
            // A service worker action carries its signed capability, not a binding.
            "/api/push/action",
            // Static assets: pre-load the SPA shell before any auth.
            "/theme-bootstrap.js",
            "/assets/index.css",
            "/assets/index-abc123.js",
            "/manifest.json",
            "/sw.js",
            "/icon-192.png",
            "/fonts/inter.woff2",
        ];
        for path in exempt {
            assert!(is_login_session_exempt(path), "{path} is exempt");
            assert!(
                !should_refresh_session_cookie(path),
                "{path} is not refreshed"
            );
        }

        // Everything else stays gated, including real data/API and websocket attach
        // routes that can carry a device binding. `/api/login/foo` is not `/api/login`
        // and `/logins` is not `/login`.
        let gated = [
            "/api/sessions",
            "/api/plugins",
            "/api/plugins/github/pages/prs",
            "/pluginsx",
            "/plugin-icons/github",
            "/api/sessions/abc/acp/ws",
            "/api/settings",
            "/api/login/elevate",
            "/sessions/abc/ws",
            "/api/sessions/abc/ws",
            "/api/login/foo",
            "/api/login/passkey",
            "/api/passkeys",
            "/api/passkeys/register/start",
            "/logins",
        ];
        for path in gated {
            assert!(!is_login_session_exempt(path), "{path} is gated");
            assert!(
                should_refresh_session_cookie(path),
                "{path} slides the window"
            );
        }
    }

    /// The passphrase wall gates profile management and device/login-session
    /// management. Settings saves are body-gated in their handlers instead, which
    /// re-issue the same 403 per leaf.
    #[test]
    fn requires_elevation_paths() {
        use axum::http::Method;

        let gated = [
            (Method::PATCH, "/api/default-profile"),
            // A trailing slash must not bypass the gate.
            (Method::PATCH, "/api/default-profile/"),
            (Method::POST, "/api/profiles"),
            (Method::PATCH, "/api/profiles/work/rename"),
            (Method::DELETE, "/api/profiles/work"),
            // Only the one-model PUT is exempt, not other writes under acp-defaults.
            (Method::PUT, "/api/profiles/work/acp-defaults/claude"),
            (
                Method::DELETE,
                "/api/profiles/work/acp-defaults/claude/model",
            ),
            (Method::PATCH, "/api/sessions/abc123/mcp-access"),
            (Method::POST, "/api/login/logout-all"),
            (Method::DELETE, "/api/login/sessions/abc123"),
            (Method::POST, "/api/login/device-codes"),
            (Method::POST, "/api/login/device-codes/"),
            (Method::POST, "/api/login/device-codes/abc123/allow"),
            (Method::POST, "/api/login/device-codes/abc123/allow/"),
            (Method::POST, "/api/passkeys/register/start"),
            (Method::POST, "/api/passkeys/register/finish"),
            (Method::DELETE, "/api/passkeys/abc123"),
            (Method::POST, "/api/hooks/approve"),
        ];
        for (method, path) in gated {
            assert!(requires_elevation(&method, path), "{method} {path}");
        }

        let ungated = [
            (Method::PATCH, "/api/settings"),
            (Method::PATCH, "/api/profiles/work/settings"),
            (Method::PATCH, "/api/profiles/work/settings/"),
            (Method::PUT, "/api/profiles/work/acp-defaults/claude/model"),
            // Session traffic: attach, prompt, approve, spawn, delete.
            (Method::GET, "/api/sessions/abc/ws"),
            (Method::GET, "/api/sessions/abc/ws-readonly"),
            (Method::GET, "/sessions/abc/acp/ws"),
            (Method::POST, "/api/sessions/abc/acp/prompt"),
            (Method::POST, "/api/sessions/abc/acp/cancel"),
            (Method::POST, "/api/sessions/abc/acp/approvals/nonce1"),
            (Method::POST, "/api/sessions"),
            (Method::DELETE, "/api/sessions/abc"),
            (Method::POST, "/api/sessions/abc/send"),
            (Method::PATCH, "/api/sessions/abc"),
            (Method::POST, "/api/sessions/abc/ensure"),
            (Method::PATCH, "/api/sessions/abc/notifications"),
            (Method::DELETE, "/api/workspaces"),
            (Method::POST, "/api/projects"),
            (Method::DELETE, "/api/projects/myproj"),
            (Method::PATCH, "/api/projects/myproj"),
            (Method::POST, "/api/push/subscribe"),
            (Method::POST, "/api/push/unsubscribe"),
            // Cosmetic UI state and the update banner grant no capability; the
            // handlers still enforce read_only.
            (Method::PATCH, "/api/setup"),
            (Method::POST, "/api/app-state/dismiss-update"),
            (Method::PATCH, "/api/app-state/web-ui-state"),
            // Read-only GETs, even on settings and profile paths.
            (Method::GET, "/api/settings"),
            (Method::GET, "/api/profiles"),
            (Method::GET, "/api/profiles/work/settings"),
            (Method::GET, "/api/sessions"),
            (Method::GET, "/api/sessions/abc"),
            (Method::GET, "/api/devices"),
            // Out of scope entirely.
            (Method::GET, "/api/about"),
            (Method::POST, "/api/login"),
            (Method::POST, "/api/login/elevate"),
            (Method::POST, "/api/login/passkey/start"),
            (Method::POST, "/api/login/passkey/finish"),
            (Method::GET, "/api/passkeys"),
            (Method::POST, "/api/logout"),
        ];
        for (method, path) in ungated {
            assert!(!requires_elevation(&method, path), "{method} {path}");
        }
    }

    /// A service worker cannot renew the dashboard token cookie, so a notification button
    /// has to reach its handler in token mode on the signed capability alone.
    #[tokio::test]
    async fn a_signed_capability_reaches_the_action_route_without_a_token() {
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dir = tempfile::tempdir().unwrap();
        let push = crate::server::push::PushState::init(dir.path()).unwrap();
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".to_string()],
            Vec::new(),
            Some("secret-token".to_string()),
            |state| {
                state.push = Some(Arc::new(push));
                state.push_enabled = true;
                // The action handler refuses a read-only daemon before it looks at the
                // capability, so its 403 (not the gate's 401) proves the request arrived.
                state.read_only = true;
            },
        );
        let post = |uri: &'static str| {
            let mut req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "localhost")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"token":"stale"}"#))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(
                "203.0.113.7:5555".parse::<SocketAddr>().unwrap(),
            ));
            let app = crate::server::test_support::build_router_for_test(state.clone());
            async move { app.oneshot(req).await.unwrap().status() }
        };

        assert_eq!(post("/api/push/action").await, StatusCode::FORBIDDEN);
        // Every other push route still needs the token.
        assert_eq!(post("/api/push/subscribe").await, StatusCode::UNAUTHORIZED);
    }

    /// Plugin page deep links and plugin icon `<img>` loads cannot carry a device binding
    /// header: the shell loads on a bare session cookie, an icon on a live session, and
    /// APIs stay gated.
    #[tokio::test]
    async fn plugin_shell_and_icon_load_remote_without_binding_header() {
        use crate::server::login::LoginManager;
        use tower::ServiceExt;

        for token in [None, Some("secret-token")] {
            let login = Arc::new(LoginManager::new(Some("passphrase")));
            let session_id = login
                .create_session(&[0xAB; 32], "203.0.113.7", "test-agent")
                .await;
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vec!["localhost".to_string()],
                Vec::new(),
                token.map(str::to_string),
                |state| state.login_manager = login,
            );
            let cookie = match token {
                Some(t) => format!("aoe_session={session_id}; aoe_token={t}"),
                None => format!("aoe_session={session_id}"),
            };

            let get = |uri: &str, cookie: Option<&str>| {
                let mut req = Request::builder().uri(uri).header("host", "localhost");
                if let Some(cookie) = cookie {
                    req = req.header("cookie", cookie);
                }
                let mut req = req.body(axum::body::Body::empty()).unwrap();
                req.extensions_mut().insert(ConnectInfo(
                    "203.0.113.7:5555".parse::<SocketAddr>().unwrap(),
                ));
                let app = crate::server::test_support::build_router_for_test(state.clone());
                async move { app.oneshot(req).await.unwrap().status() }
            };

            // 404 when the build embeds no dashboard; either way auth let it through.
            let shell = get("/plugins/github/prs", Some(&cookie)).await;
            assert!(
                matches!(shell, StatusCode::OK | StatusCode::NOT_FOUND),
                "{token:?}: {shell}"
            );
            // The handler's own 404 for an unknown plugin, not the wall's 401: the session
            // alone suffices, with or without the token.
            let session_only = format!("aoe_session={session_id}");
            for with_session in [&cookie, &session_only] {
                assert_eq!(
                    get("/plugin-icons/absent.plugin", Some(with_session)).await,
                    StatusCode::NOT_FOUND,
                    "{token:?} {with_session}"
                );
            }
            let token_only = token.map(|t| format!("aoe_token={t}"));
            let mut anonymous = vec![None];
            anonymous.extend(token_only.as_deref().map(Some));
            for anonymous in anonymous {
                assert_eq!(
                    get("/plugin-icons/absent.plugin", anonymous).await,
                    StatusCode::UNAUTHORIZED,
                    "{token:?} {anonymous:?}"
                );
            }
            for api in [
                "/api/sessions",
                "/api/plugins/github/pages/prs",
                "/plugin-icons/absent.plugin/extra",
            ] {
                assert_eq!(
                    get(api, Some(&cookie)).await,
                    StatusCode::UNAUTHORIZED,
                    "{token:?} {api}"
                );
            }
        }
    }

    #[tokio::test]
    async fn only_a_presented_credential_spends_the_token_budget() {
        use crate::server::login::LoginManager;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use tower::ServiceExt;

        struct Row {
            label: &'static str,
            uri: &'static str,
            headers: Vec<(&'static str, String)>,
            passphrase: bool,
            behind_tunnel: bool,
            failures: u32,
            reason: &'static str,
            token_cookie: Option<&'static str>,
        }

        const CLEARED: &str = "aoe_token=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0";
        const CLEARED_SECURE: &str =
            "aoe_token=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure";
        const API: &str = "/api/login/status";
        const WS: &str = "/api/sessions/status/ws";

        let device_secret = URL_SAFE_NO_PAD.encode([0xAB; 32]);
        let device_protocol = format!("aoe-device.{device_secret}");
        let upgrade = |protocols: &str| {
            vec![
                ("connection", "upgrade".to_string()),
                ("upgrade", "websocket".to_string()),
                ("sec-websocket-version", "13".to_string()),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==".to_string()),
                ("sec-websocket-protocol", protocols.to_string()),
            ]
        };
        let row = |label, uri, headers: Vec<(&'static str, String)>, failures, token_cookie| Row {
            label,
            uri,
            headers,
            passphrase: false,
            behind_tunnel: false,
            failures,
            reason: if failures == 0 { "missing" } else { "invalid" },
            token_cookie,
        };

        let rows = vec![
            row("no credential", API, vec![], 0, None),
            row("no credential on mcp", "/mcp", vec![], 0, None),
            row(
                "whitespace bearer",
                API,
                vec![("authorization", "Bearer   ".to_string())],
                0,
                None,
            ),
            row(
                "empty token query",
                "/api/login/status?token=",
                vec![],
                0,
                None,
            ),
            row(
                "empty token cookie",
                API,
                vec![("cookie", "aoe_token=".to_string())],
                0,
                Some(CLEARED),
            ),
            row(
                "ws auth and device protocols only",
                WS,
                upgrade(&format!("aoe-auth, {device_protocol}")),
                0,
                None,
            ),
            row(
                "wrong bearer",
                API,
                vec![("authorization", "Bearer wrong-token".to_string())],
                1,
                None,
            ),
            row(
                "wrong token query",
                "/api/login/status?token=wrong-token",
                vec![],
                1,
                None,
            ),
            row(
                "wrong token cookie",
                API,
                vec![("cookie", "aoe_token=wrong-token".to_string())],
                1,
                Some(CLEARED),
            ),
            row(
                "wrong ws protocol token",
                WS,
                upgrade(&format!("aoe-auth, wrong-token, {device_protocol}")),
                1,
                None,
            ),
            row(
                "wrong ws aoe-token protocol",
                WS,
                upgrade(&format!(
                    "aoe-auth, aoe-token.wrong-token, {device_protocol}"
                )),
                1,
                None,
            ),
            Row {
                passphrase: true,
                ..row(
                    "bogus login session",
                    API,
                    vec![("cookie", "aoe_session=bogus-session-id".to_string())],
                    0,
                    None,
                )
            },
            Row {
                passphrase: true,
                ..row(
                    "bogus login session with wrong bearer",
                    API,
                    vec![
                        ("cookie", "aoe_session=bogus-session-id".to_string()),
                        ("authorization", "Bearer wrong-token".to_string()),
                    ],
                    1,
                    None,
                )
            },
            Row {
                behind_tunnel: true,
                ..row(
                    "empty token cookie behind tunnel",
                    API,
                    vec![("cookie", "aoe_token=".to_string())],
                    0,
                    Some(CLEARED_SECURE),
                )
            },
        ];

        let mut mismatches = Vec::new();
        for row in rows {
            let state = crate::server::test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vec!["localhost".to_string()],
                Vec::new(),
                Some("secret-token".to_string()),
                |state| {
                    if row.passphrase {
                        state.login_manager = Arc::new(LoginManager::new(Some("passphrase")));
                    }
                    state.behind_tunnel = row.behind_tunnel;
                },
            );
            let mut builder = Request::builder().uri(row.uri).header("host", "localhost");
            for (name, value) in &row.headers {
                builder = builder.header(*name, value);
            }
            let mut request = builder.body(axum::body::Body::empty()).unwrap();
            let peer = "203.0.113.7:5555".parse::<SocketAddr>().unwrap();
            request.extensions_mut().insert(ConnectInfo(peer));

            let (logs_guard, logs) = crate::server::test_helpers::capture_logs();
            let response = crate::server::test_support::build_router_for_test(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            drop(logs_guard);
            let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
            let status = response.status();
            let token_cookies: Vec<String> = response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .filter(|value| value.starts_with("aoe_token="))
                .map(str::to_string)
                .collect();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let error = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|json| json["error"].as_str().map(str::to_string));
            let failures =
                crate::server::test_support::token_auth_failures_for_test(&state, peer.ip()).await;

            if status != StatusCode::UNAUTHORIZED || error.as_deref() != Some("unauthorized") {
                mismatches.push(format!(
                    "{}: expected 401 unauthorized, got {status} {error:?}",
                    row.label
                ));
            }
            if failures != row.failures {
                mismatches.push(format!(
                    "{}: expected {} token failures, got {failures}",
                    row.label, row.failures
                ));
            }
            if !logs.contains(&format!("reason={}", row.reason)) {
                mismatches.push(format!(
                    "{}: expected log reason={}, got {logs:?}",
                    row.label, row.reason
                ));
            }
            let expected_cookies: Vec<String> =
                row.token_cookie.map(str::to_string).into_iter().collect();
            if token_cookies != expected_cookies {
                mismatches.push(format!(
                    "{}: expected aoe_token Set-Cookie {expected_cookies:?}, got {token_cookies:?}",
                    row.label
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn a_direct_local_peer_is_loopback_without_any_forwarding_header() {
        let headers = |names: &[&'static str]| {
            let mut map = axum::http::HeaderMap::new();
            for name in names {
                map.append(*name, "203.0.113.9".parse().unwrap());
            }
            map
        };
        let peer = |text: &str| text.parse::<SocketAddr>().unwrap();
        assert!(direct_local_peer(peer("127.0.0.1:1"), &headers(&[])));
        assert!(direct_local_peer(peer("[::1]:1"), &headers(&[])));
        assert!(direct_local_peer(
            peer("[::ffff:127.0.0.1]:1"),
            &headers(&["accept"])
        ));
        assert!(!direct_local_peer(peer("192.0.2.9:1"), &headers(&[])));
        assert!(!direct_local_peer(peer("0.0.0.0:0"), &headers(&[])));
        for marker in FORWARDING_MARKERS {
            assert!(
                !direct_local_peer(peer("127.0.0.1:1"), &headers(&[marker])),
                "{marker}"
            );
        }
    }

    /// Session and plugin credentials are scoped to `/mcp`; they must not also authenticate
    /// unrelated REST API routes, least of all the home terminal, a host shell outside any sandbox.
    #[tokio::test]
    async fn session_and_plugin_credentials_do_not_authenticate_non_mcp_routes() {
        use crate::server::session_credential::McpSessionSecret;
        use crate::session::Instance;
        use tower::ServiceExt;

        let inst = Instance::new("caller", "/repo");
        let id = inst.id.clone();
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("mcp_session_secret"))
            .expect("load_or_generate");
        let bearers = [
            secret.credential_for(&id),
            secret.scoped_mcp_credential_for(&id),
            secret.plugin_server_credential_for("acme.desks", "main", &id),
        ];
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![inst],
            vec!["localhost".to_string()],
            Vec::new(),
            Some("daemon-token".to_string()),
            |state| state.mcp_session_secret = Some(Arc::new(secret)),
        );
        let app = crate::server::test_support::build_router_for_test(state);

        for bearer in &bearers {
            for (method, uri) in [
                ("GET", "/api/sessions"),
                ("GET", "/api/home-terminal"),
                ("POST", "/api/home-terminal"),
                ("DELETE", "/api/home-terminal?index=1"),
                ("GET", "/api/home-terminal/live-ws"),
            ] {
                let mut req = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", "localhost")
                    .header("authorization", format!("Bearer {bearer}"))
                    .header("x-aoe-session", &id)
                    .body(axum::body::Body::empty())
                    .unwrap();
                req.extensions_mut().insert(ConnectInfo(
                    "203.0.113.7:5555".parse::<SocketAddr>().unwrap(),
                ));
                let status = app.clone().oneshot(req).await.unwrap().status();
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
            }
        }
    }
}
