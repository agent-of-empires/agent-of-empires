use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request, State};
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use reqwest::Url;

use super::auth::AuthenticatedOauthCaller;
use super::mcp_auth::TokenError;
use super::state::AppState;
use crate::session::mcp::mcp_auth::McpAuthKeyId;

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = super::mcp_plugins::MCP_SERVE_CALL_TIMEOUT;
const LOG_TARGET: &str = "server.mcp_oauth_proxy";
const REFUSAL_HEADER: HeaderName = HeaderName::from_static("aoe-mcp-proxy-refusal");
const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

pub(crate) fn forwards_server_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-")
        && !name.starts_with("x-aoe-")
        && !name.starts_with("x-forwarded-")
        && name != "x-real-ip"
}

fn forwards_response_header(name: &HeaderName) -> bool {
    *name == CONTENT_TYPE || name.as_str().starts_with("mcp-")
}

pub(super) fn service(state: Arc<AppState>) -> axum::routing::MethodRouter {
    axum::routing::any(proxy_endpoint).with_state(state)
}

pub(super) async fn proxy_endpoint(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<AuthenticatedOauthCaller>>,
    request: Request,
) -> Response {
    if let Some(refused) = super::api::cityhall_block(&state) {
        return refused;
    }
    let Some(Extension(caller)) = caller else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !matches!(
        *request.method(),
        Method::GET | Method::POST | Method::DELETE
    ) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let id = &caller.key_id;
    let (target, token) = match state.mcp_auth.proxy_target(id).await {
        Ok(found) => found,
        Err(error) => return token_refusal(&error, None),
    };
    let Ok(url) = crate::mcp_oauth::resource_url(&target.resource) else {
        return refusal(
            StatusCode::BAD_GATEWAY,
            "The stored MCP server address is not allowed.",
        );
    };
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The MCP request is too large for the aoe proxy.",
        );
    };
    let upstream = Upstream {
        id,
        url,
        method: parts.method,
        headers: forwarded(&parts.headers),
        body,
    };
    let command = Some(target.login_command.as_str());

    let token = match token {
        Ok(token) => token,
        Err(error) => return token_refusal(&error, command),
    };
    let response = match upstream.send(&token).await {
        Ok(response) => response,
        Err(refused) => return refused,
    };
    if response.status() != StatusCode::UNAUTHORIZED {
        return relay(response);
    }
    let replay = may_replay(&upstream.method, &upstream.body, response.headers());

    let token = match state.mcp_auth.fresh_token_forced(id, &token).await {
        Ok(token) => token,
        Err(TokenError::Rejected) if !replay => return relay(response),
        Err(error) => return token_refusal(&error, command),
    };
    if !replay {
        return relay(response);
    }
    drop(response);
    let response = match upstream.send(&token).await {
        Ok(response) => response,
        Err(refused) => return refused,
    };
    relay(response)
}

const SAFE_TO_REPLAY: &[&str] = &[
    "initialize",
    "ping",
    "tools/list",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "prompts/list",
    "prompts/get",
    "completion/complete",
];

fn may_replay(method: &Method, body: &[u8], headers: &HeaderMap) -> bool {
    let rejected_token = headers
        .get_all(axum::http::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.to_ascii_lowercase().contains("invalid_token"));
    if rejected_token || method != Method::POST {
        return true;
    }
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    match message.get("method").and_then(|method| method.as_str()) {
        Some(method) => SAFE_TO_REPLAY.contains(&method) || method.starts_with("notifications/"),
        None => false,
    }
}

struct Upstream<'a> {
    id: &'a McpAuthKeyId,
    url: Url,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
}

impl Upstream<'_> {
    async fn send(&self, token: &str) -> Result<reqwest::Response, Response> {
        let unreachable = || {
            refusal(
                StatusCode::BAD_GATEWAY,
                "The MCP server could not be reached.",
            )
        };
        let Some(client) = client() else {
            return Err(unreachable());
        };
        let mut request = client
            .request(self.method.clone(), self.url.clone())
            .headers(self.headers.clone())
            .bearer_auth(token);
        if !self.body.is_empty() {
            request = request.body(self.body.clone());
        }
        let Ok(sent) = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, request.send()).await else {
            tracing::warn!(
                target: LOG_TARGET,
                key = %self.id.as_str(),
                "MCP OAuth proxy timed out waiting for the MCP server"
            );
            return Err(refusal(
                StatusCode::GATEWAY_TIMEOUT,
                "The MCP server did not answer in time.",
            ));
        };
        let response = sent.map_err(|error| {
            tracing::warn!(
                target: LOG_TARGET,
                key = %self.id.as_str(),
                error = %error.without_url(),
                "MCP OAuth proxy could not reach the MCP server"
            );
            unreachable()
        })?;
        if response.status().is_redirection() {
            tracing::warn!(
                target: LOG_TARGET,
                key = %self.id.as_str(),
                status = response.status().as_u16(),
                "MCP OAuth proxy refused to follow a redirect"
            );
            return Err(refusal(
                StatusCode::BAD_GATEWAY,
                "The MCP server answered with a redirect, which the aoe proxy does not follow.",
            ));
        }
        Ok(response)
    }
}

fn client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Some(client);
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .ok()?;
    Some(CLIENT.get_or_init(|| client))
}

fn kept(headers: &HeaderMap, keep: impl Fn(&HeaderName) -> bool) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for (name, value) in headers {
        if keep(name) {
            kept.append(name.clone(), value.clone());
        }
    }
    kept
}

fn forwarded(headers: &HeaderMap) -> HeaderMap {
    kept(headers, |name| {
        *name == CONTENT_TYPE
            || *name == ACCEPT
            || *name == LAST_EVENT_ID
            || name.as_str().starts_with("mcp-")
            || forwards_server_header(name.as_str())
    })
}

fn relay(response: reqwest::Response) -> Response {
    let status = response.status();
    let headers = kept(response.headers(), forwards_response_header);
    let mut relayed = Response::new(Body::from_stream(response.bytes_stream()));
    *relayed.status_mut() = status;
    *relayed.headers_mut() = headers;
    relayed
}

fn refusal(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (REFUSAL_HEADER, HeaderValue::from_static("1")),
        ],
        message.into(),
    )
        .into_response()
}

fn token_refusal(error: &TokenError, command: Option<&str>) -> Response {
    let login = |command: &str| {
        format!("This MCP server needs a new login. Run `{command}`, then restart this session.")
    };
    match (error, command) {
        (TokenError::NeedsLogin | TokenError::Rejected, Some(command)) => {
            refusal(StatusCode::FORBIDDEN, login(command))
        }
        (TokenError::NeedsLogin | TokenError::Rejected | TokenError::NotLoggedIn, _) => refusal(
            StatusCode::FORBIDDEN,
            "This MCP server is not logged in. Run `aoe mcp login <server>`, then restart this session.",
        ),
        (TokenError::Transient(_) | TokenError::Interrupted, _) => refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Refreshing the MCP server token failed; try again.",
        ),
        (TokenError::Store(_), _) => refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The MCP login store could not be read.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_401_that_cannot_have_run_the_call_is_replayed() {
        let none = HeaderMap::new();
        let mut rejected = HeaderMap::new();
        rejected.insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer error=\"invalid_token\""),
        );
        let call = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#;
        let list = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let note = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let cases: [(&Method, &[u8], &HeaderMap, bool); 8] = [
            (&Method::POST, call, &none, false),
            (&Method::POST, call, &rejected, true),
            (&Method::POST, list, &none, true),
            (&Method::POST, note, &none, true),
            (&Method::POST, b"[{}]", &none, false),
            (&Method::POST, b"not json", &none, false),
            (&Method::GET, b"", &none, true),
            (&Method::DELETE, b"", &none, true),
        ];
        for (method, body, headers, expected) in cases {
            assert_eq!(
                may_replay(method, body, headers),
                expected,
                "{method} {}",
                String::from_utf8_lossy(body)
            );
        }
    }
}
