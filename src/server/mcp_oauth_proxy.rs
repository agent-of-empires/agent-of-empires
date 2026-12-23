use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request, State};
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use indexmap::IndexMap;
use reqwest::Url;
use serde::Serialize;
use serde_json::value::{to_raw_value, RawValue};
use serde_json::{json, Value};

use super::auth::AuthenticatedOauthCaller;
use super::mcp::{has_switches, off_text, tool_policy};
use super::mcp_auth::TokenError;
use super::state::AppState;
use crate::acp::mcp_oauth_inject::forwards_server_header;
use crate::session::mcp::mcp_auth::McpAuthKeyId;

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_HEADER_TIMEOUT: Duration = super::mcp_plugins::MCP_SERVE_CALL_TIMEOUT;
const LOG_TARGET: &str = "server.mcp_oauth_proxy";
const REFUSAL_HEADER: HeaderName = HeaderName::from_static("aoe-mcp-proxy-refusal");
const LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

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
    let mut upstream = Upstream {
        id,
        url,
        method: parts.method,
        headers: forwarded(&parts.headers),
        body,
    };
    let command = Some(target.login_command.as_str());

    let mut token = match token {
        Ok(token) => token,
        Err(error) => return token_refusal(&error, command),
    };
    if !target.project_local {
        if let Some(refused) = switched_off(
            &state,
            &caller.session,
            &target.server,
            &mut upstream,
            &mut token,
            &target.login_command,
        )
        .await
        {
            return refused;
        }
    }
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

/// Pages searched for a tool's read-only hint before giving up and refusing the call.
const LIST_PAGES: usize = 20;
const LIST_MAX_BYTES: usize = 4 * 1024 * 1024;
const UNCLASSIFIED: &str = "A read or write tool switch applies, and the server's tool list could not be read to tell which this tool is.";

/// The answer to a `tools/call` of a switched-off tool. `tools/list` is filtered in front of the
/// agent, this holds the call itself back.
async fn switched_off(
    state: &AppState,
    session: &str,
    server: &str,
    upstream: &mut Upstream<'_>,
    token: &mut String,
    command: &str,
) -> Option<Response> {
    if upstream.method != Method::POST {
        return None;
    }
    let policy = tool_policy(state, Some(session), server).await;
    if policy.unrestricted() || !has_switches(state, session, server).await {
        return None;
    }
    // The upstream gets what was checked, not bytes it could read differently.
    let Some((message, body)) = checked(&upstream.body) else {
        return Some(refusal(
            StatusCode::BAD_REQUEST,
            "While tools are switched off, the aoe proxy takes one plain JSON-RPC message per request.",
        ));
    };
    upstream.body = body;
    if message["method"] != "tools/call" {
        return None;
    }
    let tool = message["params"]["name"].as_str().unwrap_or_default();
    let (allowed, why) = match policy.settled(tool) {
        Some(settled) => (settled, off_text(&policy)),
        None => {
            let meta = &message["params"]["_meta"];
            match listed_hint(state, upstream, token, command, tool, meta).await {
                Ok(Some(read_only)) => (policy.allows(tool, read_only), off_text(&policy)),
                Ok(None) => (false, UNCLASSIFIED),
                Err(answer) => return Some(answer),
            }
        }
    };
    (!allowed).then(|| refused_call(&upstream.body, why))
}

/// A tool error answering `call`, with its id as sent: a client may match it exactly.
fn refused_call(call: &[u8], why: &str) -> Response {
    #[derive(Serialize)]
    struct Answer<'a> {
        jsonrpc: &'static str,
        id: Option<&'a RawValue>,
        result: Value,
    }
    let fields: IndexMap<String, &RawValue> = serde_json::from_slice(call).unwrap_or_default();
    axum::Json(Answer {
        jsonrpc: "2.0",
        id: fields.get("id").copied(),
        result: json!({
            "resultType": "complete",
            "isError": true,
            "content": [{"type": "text", "text": why}],
        }),
    })
    .into_response()
}

const MAX_DEPTH: usize = 64;

/// One JSON-RPC message and the bytes to send for it, `None` when a server could read it
/// differently from what is checked here.
fn checked(body: &[u8]) -> Option<(Value, Bytes)> {
    let message: Value = serde_json::from_slice(body).ok()?;
    // Some servers match keys regardless of case, so another spelling could override a checked one.
    let envelope = ["jsonrpc", "id", "method", "params", "result", "error"];
    let plain = message
        .as_object()?
        .keys()
        .all(|key| envelope.contains(&key.as_str()));
    let renamed = message["params"].as_object().is_some_and(|params| {
        params
            .keys()
            .any(|key| key != "name" && key.to_lowercase() == "name")
    });
    if !plain || renamed {
        return None;
    }
    let sent = normalized(serde_json::from_slice(body).ok()?, MAX_DEPTH)?;
    Some((message, sent.get().to_owned().into()))
}

/// `raw` with each object key once, with the value that was checked, and every number as sent.
fn normalized(raw: &RawValue, depth: usize) -> Option<Box<RawValue>> {
    let text = raw.get();
    let inner = |value| normalized(value, depth.checked_sub(1)?);
    match text.as_bytes().first() {
        Some(b'{') => {
            let object: IndexMap<String, &RawValue> = serde_json::from_str(text).ok()?;
            let object = object
                .into_iter()
                .map(|(key, value)| Some((key, inner(value)?)));
            to_raw_value(&object.collect::<Option<IndexMap<_, _>>>()?).ok()
        }
        Some(b'[') => {
            let array: Vec<&RawValue> = serde_json::from_str(text).ok()?;
            to_raw_value(&array.into_iter().map(inner).collect::<Option<Vec<_>>>()?).ok()
        }
        _ => Some(raw.to_owned()),
    }
}

/// The upstream server's read-only hint for `tool`: `Ok(None)` when it cannot be found, `Err`
/// the answer the call gets instead, after a lost session or login.
async fn listed_hint(
    state: &AppState,
    upstream: &Upstream<'_>,
    token: &mut String,
    command: &str,
    tool: &str,
    meta: &Value,
) -> Result<Option<Option<bool>>, Response> {
    let mut headers = upstream.headers.clone();
    headers.remove("mcp-name");
    if headers.contains_key("mcp-method") {
        headers.insert("mcp-method", HeaderValue::from_static("tools/list"));
    }
    let mut cursor = Value::Null;
    for _ in 0..LIST_PAGES {
        // Unique per page: the upstream may match answers by id.
        let id = format!("aoe-tool-filter-{}", uuid::Uuid::new_v4());
        let mut params = serde_json::Map::new();
        if !meta.is_null() {
            params.insert("_meta".into(), meta.clone());
        }
        if !cursor.is_null() {
            params.insert("cursor".into(), cursor);
        }
        let Ok(body) = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": params,
        })) else {
            return Ok(None);
        };
        let list = Upstream {
            id: upstream.id,
            url: upstream.url.clone(),
            method: Method::POST,
            headers: headers.clone(),
            body: body.into(),
        };
        let mut response = list.send(token).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            *token = state
                .mcp_auth
                .fresh_token_forced(upstream.id, token)
                .await
                .map_err(|error| token_refusal(&error, Some(command)))?;
            response = list.send(token).await?;
        }
        // The forwarder reopens an expired session on the 404 of the call itself.
        if response.status() == StatusCode::NOT_FOUND {
            return Err(relay(response));
        }
        if !response.status().is_success() {
            return Ok(None);
        }
        let result = tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, list_result(response, &id))
            .await
            .ok()
            .flatten();
        let Some((result, tools)) = result
            .as_ref()
            .and_then(|result| Some((result, result["tools"].as_array()?)))
        else {
            return Ok(None);
        };
        if let Some(found) = tools.iter().find(|t| t["name"] == tool) {
            return Ok(Some(found["annotations"]["readOnlyHint"].as_bool()));
        }
        cursor = result["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    Ok(None)
}

/// The `result` of the answer to request `id`. An event stream is read only up to that answer,
/// since a server may keep it open.
async fn list_result(mut response: reqwest::Response, id: &str) -> Option<Value> {
    let stream = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let mut answer = ListAnswer {
        id,
        stream,
        pending: Vec::new(),
        data: String::new(),
    };
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.ok()? {
        size += chunk.len();
        if size > LIST_MAX_BYTES {
            return None;
        }
        if let Some(result) = answer.feed(&chunk) {
            return Some(result);
        }
    }
    answer.end()
}

/// A `tools/list` answer as it arrives, plain JSON or an event stream.
struct ListAnswer<'a> {
    id: &'a str,
    stream: bool,
    pending: Vec<u8>,
    /// The `data:` lines of the event being read.
    data: String,
}

impl ListAnswer<'_> {
    fn feed(&mut self, chunk: &[u8]) -> Option<Value> {
        self.pending.extend_from_slice(chunk);
        if !self.stream {
            return None;
        }
        while let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let data = std::mem::take(&mut self.data);
                if let Some(result) = self.result(data.as_bytes()) {
                    return Some(result);
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
            }
        }
        None
    }

    fn end(mut self) -> Option<Value> {
        if self.stream {
            self.feed(b"\n\n")
        } else {
            self.result(&self.pending)
        }
    }

    fn result(&self, message: &[u8]) -> Option<Value> {
        let mut message: Value = serde_json::from_slice(message).ok()?;
        (message["id"] == self.id)
            .then(|| message["result"].take())
            .filter(|result| !result.is_null())
    }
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
    fn a_tool_list_is_answered_before_the_event_stream_ends() {
        let expected = Some(serde_json::json!({"tools": []}));
        let answer = |stream| ListAnswer {
            id: "1",
            stream,
            pending: Vec::new(),
            data: String::new(),
        };
        let mut open = answer(true);
        let head = b"event: message\r\ndata: {\"id\":\"1\",\r\n";
        assert_eq!(open.feed(head), None);
        assert_eq!(
            open.feed(b"data: \"result\":{\"tools\":[]}}\r\n\r\n"),
            expected
        );
        let mut plain = answer(false);
        assert_eq!(plain.feed(br#"{"id":"1","result":{"tools":[]}}"#), None);
        assert_eq!(plain.end(), expected);
    }

    #[test]
    fn a_message_a_server_could_read_differently_is_refused() {
        let deep = format!(r#"{{"params":{}{}}}"#, "[".repeat(80), "]".repeat(80));
        for body in [
            r#"{"method":"tools/call","params":{"name":"a","Name":"b"}}"#,
            r#"{"method":"ping","Method":"tools/call"}"#,
            deep.as_str(),
        ] {
            assert!(checked(body.as_bytes()).is_none(), "{body}");
        }
    }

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
