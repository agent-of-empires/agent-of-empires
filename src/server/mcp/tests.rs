use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::server::test_helpers::vecs;
use crate::server::test_support;
use crate::session::Instance;

const TOKEN: &str = "mcp-test-token";

fn app_with_state(
    mcp_enabled: bool,
    prior: Vec<Instance>,
) -> (axum::Router, std::sync::Arc<crate::server::AppState>) {
    let state = test_support::build_test_app_state_with_policy_configured(
        prior,
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        |state| state.mcp_config.enabled = mcp_enabled,
    );
    (test_support::build_router_for_test(state.clone()), state)
}

fn app(mcp_enabled: bool, prior: Vec<Instance>) -> axum::Router {
    app_with_state(mcp_enabled, prior).0
}

/// Builds app state with `mcp_enabled` and a session-credential secret, under the given
/// daemon token policy (`None` means `--auth=none`).
fn mcp_session_secret_state(
    prior: Vec<Instance>,
    token: Option<&str>,
) -> (
    std::sync::Arc<super::AppState>,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    mcp_session_secret_state_configured(prior, token, |_| {})
}

/// Like [`mcp_session_secret_state`], plus a `configure` callback for tests that need to
/// mutate other state fields (e.g. `login_manager`) before the state's `Arc` is built.
fn mcp_session_secret_state_configured(
    prior: Vec<Instance>,
    token: Option<&str>,
    configure: impl FnOnce(&mut super::AppState),
) -> (
    std::sync::Arc<super::AppState>,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let secret = std::sync::Arc::new(
        crate::server::session_credential::McpSessionSecret::load_or_generate(
            &dir.path().join("mcp_session_secret"),
        )
        .expect("load_or_generate"),
    );
    let secret_for_state = secret.clone();
    let state = test_support::build_test_app_state_with_policy_configured(
        prior,
        vecs(&["localhost"]),
        Vec::new(),
        token.map(str::to_string),
        |state| {
            state.mcp_config.enabled = true;
            state.mcp_session_secret = Some(secret_for_state);
            configure(state);
        },
    );
    (state, secret)
}

/// Like [`app`] with `mcp_enabled`, plus a session-credential secret so a caller can
/// authenticate as a specific session via `X-AoE-Session` + its HMAC bearer.
fn app_with_mcp_session_secret(
    prior: Vec<Instance>,
) -> (
    axum::Router,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    let (state, secret) = mcp_session_secret_state(prior, Some(TOKEN));
    (test_support::build_router_for_test(state), secret)
}

/// Like [`app_with_mcp_session_secret`], but with the daemon token gate disabled
/// (`--auth=none`).
fn app_with_mcp_session_secret_no_auth(
    prior: Vec<Instance>,
) -> (
    axum::Router,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    let (state, secret) = mcp_session_secret_state(prior, None);
    (test_support::build_router_for_test(state), secret)
}

async fn send(app: &axum::Router, mut req: Request<axum::body::Body>) -> axum::response::Response {
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            5555,
        ))));
    app.clone().oneshot(req).await.unwrap()
}

/// POST one JSON-RPC message to `/mcp` with exactly the given headers and body, no
/// automatic protocol metadata. Use [`rpc_with_headers`] for ordinary calls; this is for
/// tests that need to control the modern per-request metadata themselves.
async fn rpc_raw(
    app: &axum::Router,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Option<Value>) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    for (name, value) in extra_headers {
        req = req.header(*name, *value);
    }
    let resp = send(
        app,
        req.body(axum::body::Body::from(body.to_string())).unwrap(),
    )
    .await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).ok())
}

const PROTOCOL_META: &str = "io.modelcontextprotocol/protocolVersion";

/// The per-request `_meta` every `2026-07-28` client sends.
fn protocol_meta() -> Value {
    json!({
        PROTOCOL_META: "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

/// A `tools/call` for `whoami` as a modern client sends it: the three protocol headers
/// (`MCP-Protocol-Version`, SEP-2243 `Mcp-Method`/`Mcp-Name`) are the caller's to add.
fn modern_whoami_body() -> String {
    let mut call = tools_call(1, "whoami", json!({}));
    call["params"]["_meta"] = protocol_meta();
    call.to_string()
}

/// POST one JSON-RPC message to `/mcp`, with arbitrary extra headers beyond the bearer
/// (e.g. `X-AoE-Session`). Ordinary (non-`initialize`, non-notification) requests get the
/// per-request protocol metadata every real `2026-07-28` client must send: the
/// `MCP-Protocol-Version` and SEP-2243 `Mcp-Method`/`Mcp-Name` headers, plus `params._meta`.
/// Use [`rpc_raw`] to control that metadata directly.
async fn rpc_with_headers(
    app: &axum::Router,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    mut body: Value,
) -> (StatusCode, Option<Value>) {
    let method = body["method"].as_str().unwrap_or("").to_string();
    let mut headers: Vec<(&str, String)> = extra_headers
        .iter()
        .map(|(name, value)| (*name, value.to_string()))
        .collect();
    if body.get("id").is_some() && method != "initialize" {
        let params = body
            .as_object_mut()
            .expect("jsonrpc message is an object")
            .entry("params")
            .or_insert_with(|| json!({}));
        params["_meta"] = protocol_meta();
        headers.push(("MCP-Protocol-Version", "2026-07-28".to_string()));
        headers.push(("Mcp-Method", method.clone()));
        if method == "tools/call" {
            if let Some(name) = params["name"].as_str() {
                headers.push(("Mcp-Name", name.to_string()));
            }
        }
    }
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    rpc_raw(app, token, &header_refs, body).await
}

/// POST one JSON-RPC message to `/mcp`; returns the status and the JSON-RPC response.
async fn rpc(app: &axum::Router, token: Option<&str>, body: Value) -> (StatusCode, Option<Value>) {
    rpc_with_headers(app, token, &[], body).await
}

async fn assert_serves_tools(app: &axum::Router) {
    let (status, message) = rpc(
        app,
        Some(TOKEN),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = message.unwrap()["result"]["tools"].clone();
    assert!(tools.as_array().is_some_and(|tools| !tools.is_empty()));
}

/// The whole `tools/call` result, so a test can read a tool error.
async fn call_result(app: &axum::Router, name: &str, arguments: Value) -> Value {
    let (status, message) = rpc(
        app,
        Some(TOKEN),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    message.unwrap()["result"].clone()
}

async fn call(app: &axum::Router, name: &str, arguments: Value) -> Value {
    let (status, message) = rpc(
        app,
        Some(TOKEN),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = message.unwrap()["result"].clone();
    assert_ne!(result["isError"], json!(true), "{result}");
    structured_content(name, &result)
}

/// Every tool the server can list, `send_to_parent` included.
fn all_tools() -> Vec<rmcp::model::Tool> {
    (super::McpServer::tool_router()
        + super::McpServer::control_router()
        + super::McpServer::wait_router()
        + super::McpServer::requests_router())
    .list_all()
}

/// A successful result's `structuredContent`, checked as a strict MCP 2025-06-18 client
/// checks it: an object that validates against the tool's `outputSchema`, with the text
/// content carrying the same JSON.
fn structured_content(name: &str, result: &Value) -> Value {
    let tool = all_tools().into_iter().find(|tool| tool.name == name);
    let schema = tool.and_then(|tool| tool.output_schema).expect(name);
    let validator = jsonschema::validator_for(&Value::Object(schema.as_ref().clone())).unwrap();
    let content = result["structuredContent"].clone();
    assert!(content.is_object(), "{name}: {result}");
    if let Err(error) = validator.validate(&content) {
        panic!("{name}: {error}: {content}");
    }
    let text = result["content"][0]["text"].as_str().expect(name);
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap(),
        content,
        "{name}"
    );
    content
}

fn session_in(title: &str, group: &str, parent: Option<&str>) -> Instance {
    let mut inst = Instance::new(title, "/repo");
    inst.group_path = group.to_string();
    inst.parent_session_id = parent.map(str::to_string);
    inst
}

#[tokio::test]
async fn route_exists_only_when_setting_is_on() {
    let off = app(false, vec![]);
    let (status, _) = rpc(&off, Some(TOKEN), json!({"jsonrpc": "2.0"})).await;
    let unrouted = Request::builder()
        .method("POST")
        .uri("/nope")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let nope = send(&off, unrouted).await.status();
    assert_eq!(status, nope, "off behaves like any unrouted path");
    // The dashboard build answers unknown paths from a GET-only SPA fallback.
    let expected = if cfg!(feature = "web") {
        StatusCode::METHOD_NOT_ALLOWED
    } else {
        StatusCode::NOT_FOUND
    };
    assert_eq!(status, expected);

    assert_serves_tools(&app(true, vec![])).await;
}

/// With passphrase login on, a remote caller without a login session gets a JSON `401`, not a
/// redirect to the login page, whether or not it presents a valid token.
#[tokio::test]
async fn login_wall_answers_mcp_with_401_not_a_redirect() {
    for token in [None, Some(TOKEN)] {
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vecs(&["localhost"]),
            Vec::new(),
            token.map(str::to_string),
            |state| {
                state.mcp_config.enabled = true;
                state.login_manager = std::sync::Arc::new(crate::server::login::LoginManager::new(
                    Some("passphrase"),
                ));
            },
        );
        let app = test_support::build_router_for_test(state);

        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(token) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let mut req = req
            .body(axum::body::Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            ))
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [203, 0, 113, 7],
                5555,
            ))));
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "token {token:?}");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "login_required", "token {token:?}");
    }
}

#[tokio::test]
async fn requests_without_a_valid_token_are_rejected() {
    let app = app(true, vec![]);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    for token in [None, Some("wrong-token")] {
        let (status, _) = rpc(&app, token, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "token {token:?}");
    }
}

/// This server has no session store, so a protocol version negotiated by `initialize` is never
/// remembered on a later call. A plain `tools/call` without the per-request metadata must be
/// refused rather than served a result shaped for a version the caller never declared.
#[tokio::test]
async fn ordinary_call_without_per_request_protocol_metadata_is_refused() {
    let app = app(true, vec![]);

    let (status, message) =
        rpc_raw(&app, Some(TOKEN), &[], tools_call(1, "whoami", json!({}))).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{message:?}");
    assert_eq!(message.unwrap()["error"]["code"], json!(-32020));
}

/// A handshake client is never told it may use a version whose ordinary calls are refused.
#[tokio::test]
async fn initialize_never_negotiates_a_version_that_needs_the_handshake() {
    let app = app(true, vec![]);

    let (_, message) = rpc(
        &app,
        Some(TOKEN),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        }),
    )
    .await;

    let message = message.unwrap();
    assert_eq!(message["error"]["code"], json!(-32022), "{message}");
    assert_eq!(
        message["error"]["data"]["supported"],
        json!(["2026-07-28"]),
        "{message}"
    );
}

/// A modern client that sends the metadata on every call gets `resultType` back, so stripping
/// it is scoped to peers actually on an older protocol version.
#[tokio::test]
async fn tools_call_result_includes_result_type_for_a_modern_client() {
    let app = app(true, vec![]);

    let (status, message) =
        rpc_with_headers(&app, Some(TOKEN), &[], tools_call(1, "whoami", json!({}))).await;

    assert_eq!(status, StatusCode::OK);
    let result = message.unwrap()["result"].clone();
    assert_eq!(result["resultType"], json!("complete"), "{result}");
}

#[tokio::test]
async fn read_only_reads_work_but_cityhall_denies_mcp() {
    for cityhall in [false, true] {
        let state = test_support::build_test_app_state_with_policy_configured(
            vec![],
            vecs(&["localhost"]),
            Vec::new(),
            Some(TOKEN.to_string()),
            |state| {
                state.mcp_config.enabled = true;
                state.read_only = true;
                state.cityhall_mode = cityhall;
            },
        );
        let app = test_support::build_router_for_test(state);
        let (status, message) = rpc(
            &app,
            Some(TOKEN),
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "list_sessions", "arguments": {}}
            }),
        )
        .await;
        if cityhall {
            assert_eq!(status, StatusCode::FORBIDDEN);
        } else {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                message.unwrap()["result"]["structuredContent"]["sessions"],
                json!([])
            );
        }
    }
}

#[tokio::test]
async fn tools_list_advertises_each_tool_with_an_output_schema() {
    let app = app(true, vec![]);
    // No `initialize` first: the server keeps no session state between requests.
    let (status, message) = rpc(
        &app,
        Some(TOKEN),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = message.unwrap()["result"]["tools"].clone();
    let mut names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "approve",
            "create_session",
            "find_session",
            "list_approvals",
            "list_sessions",
            "read_output",
            "request_access",
            "request_adopt",
            "request_link",
            "send",
            "set_mcp_access",
            "suggest_session",
            "wait_for",
            "whoami"
        ]
    );
    let list = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "list_sessions")
        .unwrap();
    let mut params: Vec<&str> = list["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    params.sort_unstable();
    assert_eq!(params, ["children_of", "group", "state"]);
    // A model can't approve hooks, add callbacks or override the launch command.
    let create = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "create_session")
        .unwrap();
    let properties = create["inputSchema"]["properties"].as_object().unwrap();
    for field in [
        "trust_hooks",
        "trust_review",
        "callback_url",
        "command_override",
        "extra_args",
        "extra_env",
        "hook_env",
        "fork_from",
        "import_acp_session_id",
    ] {
        assert!(!properties.contains_key(field), "{field}");
    }
    assert!(properties.contains_key("prompt") && properties.contains_key("parent_session_id"));
}

/// MCP 2025-06-18 types `outputSchema` as `{type: "object", ...}`; a strict client rejects the
/// whole tool list over one tool without it, so an `Option`, enum or array result can't be one.
#[test]
fn every_tool_declares_an_object_output_schema() {
    let tools = all_tools();
    assert!(tools.iter().any(|tool| tool.name == "send_to_parent"));
    for tool in tools {
        let schema = tool.output_schema.as_deref().expect(&tool.name);
        assert_eq!(schema.get("type"), Some(&json!("object")), "{}", tool.name);
    }
}

#[tokio::test]
async fn whoami_is_null() {
    let app = app(true, vec![]);
    assert_eq!(
        call(&app, "whoami", json!({})).await,
        json!({"session": null, "mcp_access": null})
    );
}

/// The daemon-wide bearer still authenticates `/mcp` with no `X-AoE-Session` header, even
/// once a session-credential secret exists; `whoami` has no caller identity to report.
#[tokio::test]
async fn whoami_is_null_for_the_plain_daemon_bearer_even_with_a_secret_configured() {
    let (app, _secret) = app_with_mcp_session_secret(vec![]);
    assert_eq!(
        call(&app, "whoami", json!({})).await,
        json!({"session": null, "mcp_access": null})
    );
}

/// `--auth=none` skips the token gate entirely, but a caller presenting a valid session
/// credential should still resolve its own identity.
#[tokio::test]
async fn whoami_resolves_the_calling_session_under_auth_none() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (app, secret) = app_with_mcp_session_secret_no_auth(vec![inst]);
    let bearer = secret.credential_for(&id);

    let (status, message) = rpc_with_headers(
        &app,
        Some(&bearer),
        &[("x-aoe-session", &id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let result = message.unwrap()["result"].clone();
    assert_ne!(result["isError"], json!(true), "{result}");
    assert_eq!(structured_content("whoami", &result)["session"]["id"], id);
}

/// `--auth=passphrase` bypasses the passphrase wall entirely for a real Unix-socket peer
/// (the common case for an agent calling its own daemon); that bypass must not also
/// suppress caller-session identity for a request that otherwise carries a valid
/// credential.
#[tokio::test]
async fn whoami_resolves_the_calling_session_under_auth_passphrase_on_loopback() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (state, secret) = mcp_session_secret_state_configured(vec![inst], None, |state| {
        state.login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    });
    let app = test_support::build_router_for_test(state);
    let bearer = secret.credential_for(&id);

    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "whoami")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header("x-aoe-session", &id)
        .body(axum::body::Body::from(modern_whoami_body()))
        .unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(
        crate::server::peer::ConnectionPeer::UnixOwner {
            uid: nix::unistd::geteuid().as_raw(),
        },
    ));
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let message: Option<Value> = serde_json::from_slice(&bytes).ok();

    assert_eq!(status, StatusCode::OK);
    let result = message.unwrap()["result"].clone();
    assert_ne!(result["isError"], json!(true), "{result}");
    assert_eq!(structured_content("whoami", &result)["session"]["id"], id);
}

/// Off-box, a valid session credential must not bypass the passphrase wall: that wall
/// exists precisely to stop a leaked credential from being used remotely.
#[tokio::test]
async fn session_credential_does_not_bypass_the_passphrase_wall_for_a_remote_caller() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (state, secret) = mcp_session_secret_state_configured(vec![inst], None, |state| {
        state.login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    });
    let app = test_support::build_router_for_test(state);
    let bearer = secret.credential_for(&id);

    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header("x-aoe-session", &id)
        .body(axum::body::Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [203, 0, 113, 7],
            5555,
        ))));
    let resp = app.oneshot(req).await.unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "login_required");
}

/// A browser-authenticated request (valid device-bound login session) that also happens to
/// carry a valid `/mcp` session credential must still resolve caller identity: the two are
/// orthogonal, and this is the one dispatch path that grants access without ever reaching
/// `attach_caller_session`.
#[tokio::test]
async fn whoami_resolves_the_calling_session_for_a_browser_authenticated_request() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let login = std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    let binding = [0xAB; 32];
    let browser_session_id = login
        .create_session(&binding, "203.0.113.7", "test-agent")
        .await;
    let (state, secret) = mcp_session_secret_state_configured(vec![inst], Some(TOKEN), |state| {
        state.login_manager = login;
    });
    let app = test_support::build_router_for_test(state);
    let bearer = secret.credential_for(&id);

    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("cookie", format!("aoe_session={browser_session_id}"))
        .header("x-aoe-device-binding", URL_SAFE_NO_PAD.encode(binding))
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "whoami")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header("x-aoe-session", &id)
        .body(axum::body::Body::from(modern_whoami_body()))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [203, 0, 113, 7],
            5555,
        ))));
    let resp = app.oneshot(req).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let message: Value = serde_json::from_slice(&bytes).unwrap();
    let result = message["result"].clone();
    assert_ne!(result["isError"], json!(true), "{result}");
    assert_eq!(structured_content("whoami", &result)["session"]["id"], id);
}

fn tools_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
}

#[tokio::test]
async fn whoami_resolves_the_calling_session_for_a_valid_credential() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (app, secret) = app_with_mcp_session_secret(vec![inst]);
    let bearer = secret.credential_for(&id);

    let (status, message) = rpc_with_headers(
        &app,
        Some(&bearer),
        &[("x-aoe-session", &id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let result = message.unwrap()["result"].clone();
    assert_ne!(result["isError"], json!(true), "{result}");
    let whoami = structured_content("whoami", &result);
    assert_eq!(whoami["session"]["id"], id);
    assert_eq!(whoami["mcp_access"], "full");
}

#[tokio::test]
async fn session_credential_is_rejected_when_the_header_names_a_different_session() {
    let a = session_in("a", "work", None);
    let b = session_in("b", "work", None);
    let (a_id, b_id) = (a.id.clone(), b.id.clone());
    let (app, secret) = app_with_mcp_session_secret(vec![a, b]);
    // Bearer is valid for `a`, but the header claims to be `b`.
    let bearer_for_a = secret.credential_for(&a_id);

    let (status, _) = rpc_with_headers(
        &app,
        Some(&bearer_for_a),
        &[("x-aoe-session", &b_id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_credential_is_rejected_for_an_unknown_session() {
    let (app, secret) = app_with_mcp_session_secret(vec![]);
    let bearer = secret.credential_for("no-such-session");

    let (status, _) = rpc_with_headers(
        &app,
        Some(&bearer),
        &[("x-aoe-session", "no-such-session")],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_credential_is_rejected_for_a_trashed_session() {
    let mut inst = session_in("trashed", "work", None);
    inst.trash();
    let id = inst.id.clone();
    let (app, secret) = app_with_mcp_session_secret(vec![inst]);
    let bearer = secret.credential_for(&id);

    let (status, _) = rpc_with_headers(
        &app,
        Some(&bearer),
        &[("x-aoe-session", &id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_credential_is_rejected_for_an_archived_session() {
    let mut inst = session_in("archived", "work", None);
    inst.archive();
    let id = inst.id.clone();
    let (app, secret) = app_with_mcp_session_secret(vec![inst]);
    let bearer = secret.credential_for(&id);

    let (status, _) = rpc_with_headers(
        &app,
        Some(&bearer),
        &[("x-aoe-session", &id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_credential_is_rejected_when_the_bearer_does_not_match_the_hmac() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (app, _secret) = app_with_mcp_session_secret(vec![inst]);

    let (status, _) = rpc_with_headers(
        &app,
        Some("not-the-real-hmac"),
        &[("x-aoe-session", &id)],
        tools_call(1, "whoami", json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_honours_state_group_and_children_of() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let ordering_path = crate::session::get_app_dir()
        .unwrap()
        .join("workspace-ordering.json");
    let ordering_bytes = br#"{"order":["manual-last"]}"#;
    std::fs::write(&ordering_path, ordering_bytes).unwrap();
    let parent = session_in("parent", "work", None);
    let child = session_in("child", "work/sub", Some(&parent.id));
    let other = session_in("other", "elsewhere", None);
    let lookalike = session_in("lookalike", "workshop", None);
    let mut trashed = session_in("trashed", "work", None);
    trashed.trash();
    let (parent_id, child_id) = (parent.id.clone(), child.id.clone());
    let (app, state) = app_with_state(true, vec![parent, child, other, lookalike, trashed]);
    let canonical = state.runtime.snapshot(&state).await.unwrap();
    let unpublished = session_in("unpublished", "work/sub", Some(&parent_id));
    state.instances.write().await.push(unpublished);

    let titles = |envelope: Value| -> Vec<String> {
        let mut titles: Vec<String> = envelope["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["title"].as_str().unwrap().to_string())
            .collect();
        titles.sort();
        titles
    };

    // (arguments, expected titles)
    let cases = [
        (json!({}), vec!["child", "lookalike", "other", "parent"]),
        (
            json!({"state": "all"}),
            vec!["child", "lookalike", "other", "parent", "trashed"],
        ),
        (json!({"group": "work"}), vec!["child", "parent"]),
        (json!({"group": "work/sub"}), vec!["child"]),
        (
            json!({"group": "work", "state": "all"}),
            vec!["child", "parent", "trashed"],
        ),
        (json!({"children_of": parent_id}), vec!["child"]),
        (json!({"children_of": child_id}), vec![]),
    ];
    for (arguments, expected) in cases {
        let envelope = call(&app, "list_sessions", arguments.clone()).await;
        assert_eq!(
            envelope["workspace_ordering"],
            json!(canonical.value.contents.workspace_ordering),
            "filters retain the published workspace ordering",
        );
        assert_eq!(titles(envelope), expected, "{arguments}");
    }
    let request = Request::builder()
        .uri("/api/sessions?state=all")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let rest: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        call(&app, "list_sessions", json!({"state": "all"})).await,
        rest
    );
    state.runtime.publish(&state).await.unwrap();
    assert_eq!(
        titles(call(&app, "list_sessions", json!({"children_of": parent_id})).await),
        ["child", "unpublished"],
        "a new published revision makes the child visible",
    );
    assert_eq!(std::fs::read(ordering_path).unwrap(), ordering_bytes);
}

/// The code of a tool error, or `None` for a result that isn't one.
fn error_code(result: &Value) -> Option<&str> {
    (result["isError"] == json!(true))
        .then(|| result["structuredContent"]["code"].as_str().unwrap())
}

fn structured_session(id: &str) -> Instance {
    let mut inst = Instance::new(id, &format!("/tmp/aoe-{id}"));
    inst.id = id.to_string();
    inst.source_profile = "default".into();
    inst.view = crate::session::View::Structured;
    inst.status = crate::session::Status::Idle;
    inst
}

/// An MCP router over `prior`, with those rows on disk as the canonical store expects.
async fn seeded_app(
    prior: Vec<Instance>,
    read_only: bool,
) -> (axum::Router, std::sync::Arc<crate::server::AppState>) {
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    test_support::seed_instances_on_disk_for_test("default", prior.clone());
    let state = test_support::build_test_app_state_with_policy_configured(
        prior,
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        |state| {
            state.mcp_config.enabled = true;
            state.read_only = read_only;
        },
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    (test_support::build_router_for_test(state.clone()), state)
}

fn user_prompt(text: &str) -> crate::acp::Event {
    crate::acp::Event::UserPromptSent {
        text: text.into(),
        attachments: Vec::new(),
        prompt_id: None,
        merged_prompt_ids: Vec::new(),
        synthesized: false,
        origin_plugin: None,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    }
}

fn seed_events(state: &crate::server::AppState, id: &str, events: &[crate::acp::Event]) {
    for (seq, event) in events.iter().enumerate() {
        state
            .acp_event_store
            .record(id, seq as u64 + 1, event)
            .expect("seed");
    }
    state
        .acp_supervisor
        .hydrate_seqs([(id.to_string(), state.acp_event_store.highest_seq(id))]);
}

/// `send` reports what the dispatch decided and, for a turn, the seq `read_output` resumes
/// from; a queued prompt has a row id and no seq.
#[tokio::test]
#[serial_test::serial]
async fn send_reports_the_dispatch_and_the_prompts_seq() {
    let caps = |steering| crate::acp::Event::PromptCapabilities {
        image: false,
        audio: false,
        embedded_context: false,
        load_session: None,
        steering,
    };
    // (case, events already on disk, disposition, queue reason)
    let cases = [
        ("idle", vec![], "sent", None),
        (
            "mid-turn, steerable",
            vec![caps(true), user_prompt("an earlier turn")],
            "steered",
            None,
        ),
        (
            "mid-turn, not steerable",
            vec![caps(false), user_prompt("an earlier turn")],
            "queued",
            Some("turn_active"),
        ),
    ];
    for (case, events, disposition, reason) in cases {
        let _guard = crate::session::test_support::isolate_app_dir();
        let id = "mcp-send";
        let (app, state) = seeded_app(vec![structured_session(id)], false).await;
        let _cmds = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        seed_events(&state, id, &events);

        let sent = call(
            &app,
            "send",
            json!({"session_id": id, "message": "the new prompt"}),
        )
        .await;
        assert_eq!(sent["disposition"], disposition, "{case}: {sent}");
        assert_eq!(sent["reason"].as_str(), reason, "{case}: {sent}");
        let recorded = state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .find_map(|(seq, e)| {
                matches!(&e, crate::acp::Event::UserPromptSent { text, .. } if text == "the new prompt")
                    .then_some(seq)
            });
        assert_eq!(sent["seq"].as_u64(), recorded, "{case}: {sent}");
        if disposition != "queued" {
            let origin = state
                .acp_event_store
                .replay_from(id, 0)
                .into_iter()
                .find_map(|(_, e)| match e {
                    crate::acp::Event::UserPromptSent { text, origin, .. }
                        if text == "the new prompt" =>
                    {
                        Some(origin)
                    }
                    _ => None,
                });
            assert_eq!(origin, Some(crate::daemon::PromptOrigin::Mcp), "{case}");
        }
        assert_eq!(
            sent["queued_id"].is_string(),
            disposition == "queued",
            "{case}: {sent}"
        );
    }
}

/// Routine MCP access must not unsnooze or unignore a managed session: a send
/// is refused with its own code, and reading leaves the row's markers intact.
#[tokio::test]
#[serial_test::serial]
async fn mcp_send_and_read_leave_an_ignored_managed_session_alone() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let managed = {
        let mut inst = structured_session("mcp-managed");
        inst.parent_session_id = Some("mcp-manager".into());
        inst.ignore();
        inst.snooze(30);
        inst.ignore();
        inst
    };
    let ignored_at = managed.ignored_at;
    let snoozed_until = managed.snoozed_until;
    let (app, state) = seeded_app(vec![structured_session("mcp-manager"), managed], false).await;

    let refused = call_result(
        &app,
        "send",
        json!({"session_id": "mcp-managed", "message": "hello"}),
    )
    .await;
    assert_eq!(error_code(&refused), Some("ignored"), "{refused}");

    let read = call(&app, "read_output", json!({"session_id": "mcp-managed"})).await;
    assert_eq!(read["view"], "structured", "{read}");

    let instances = state.instances.read().await;
    let row = instances
        .iter()
        .find(|inst| inst.id == "mcp-managed")
        .unwrap();
    assert_eq!(
        row.ignored_at, ignored_at,
        "MCP access must not clear ignore"
    );
    assert_eq!(
        row.snoozed_until, snoozed_until,
        "MCP access must not unsnooze"
    );
    assert_eq!(row.parent_session_id.as_deref(), Some("mcp-manager"));
}

/// A terminal send re-reads the canonical row under the instance lock: an ignore committed
/// after the dashboard snapshot refuses before any keys are typed.
#[tokio::test]
#[serial_test::serial]
async fn mcp_terminal_send_refuses_an_ignore_committed_after_the_snapshot() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut live = Instance::new("mcp-ignored-pane", "/tmp/aoe-mcp-ignored-pane");
    live.source_profile = "default".into();
    let id = live.id.clone();
    let (app, _state) = seeded_app(vec![live.clone()], false).await;

    // A local CLI or another process marks the stored row ignored; the in-memory
    // snapshot the pre-check reads still looks live.
    let mut ignored = live;
    ignored.ignore();
    test_support::seed_instances_on_disk_for_test("default", vec![ignored]);

    let refused = call_result(&app, "send", json!({"session_id": id, "message": "hello"})).await;
    assert_eq!(error_code(&refused), Some("ignored"), "{refused}");
}

/// An ignored row whose pane is still coming up is refused as ignored rather than
/// left to the transient "still starting" status: the person who hid it is not told
/// to retry into it.
#[tokio::test]
#[serial_test::serial]
async fn mcp_send_reports_ignored_before_a_pane_is_ready() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut live = Instance::new("mcp-ignored-starting", "/tmp/aoe-mcp-ignored-starting");
    live.source_profile = "default".into();
    live.status = crate::session::Status::Creating;
    let id = live.id.clone();
    let (app, _state) = seeded_app(vec![live.clone()], false).await;

    // A peer ignores the row while its pane is still starting; the snapshot this
    // daemon holds still shows it live.
    let mut ignored = live;
    ignored.ignore();
    test_support::seed_instances_on_disk_for_test("default", vec![ignored]);

    let refused = call_result(&app, "send", json!({"session_id": id, "message": "hello"})).await;
    assert_eq!(error_code(&refused), Some("ignored"), "{refused}");
}

/// A structured transcript reads as text from a cursor, pages on from `next_since`, and comes
/// back raw on request.
#[tokio::test]
#[serial_test::serial]
async fn read_output_pages_a_structured_transcript() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-read";
    let (app, state) = seeded_app(vec![structured_session(id)], false).await;
    seed_events(
        &state,
        id,
        &[
            user_prompt("what is two plus two"),
            crate::acp::Event::AgentMessageChunk {
                text: "four".into(),
                message_id: None,
            },
        ],
    );

    let first = call(&app, "read_output", json!({"session_id": id})).await;
    let text = first["text"].as_str().unwrap();
    assert!(
        text.contains("[User]") && text.contains("what is two plus two"),
        "{text}"
    );
    assert!(
        text.contains("[Assistant]") && text.contains("four"),
        "{text}"
    );
    assert_eq!(first["next_since"], 2);
    assert_eq!(first["has_more"], false);

    let after = call(&app, "read_output", json!({"session_id": id, "since": 2})).await;
    assert_eq!(after["text"], "", "{after}");
    assert_eq!(after["next_since"], 2);

    let raw = call(&app, "read_output", json!({"session_id": id, "raw": true})).await;
    let seqs: Vec<u64> = raw["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, [1, 2]);
    assert!(raw.get("text").is_none(), "{raw}");
}

/// Tools that work on a read-only server. Every other tool must refuse with `read_only`, so a
/// new tool lands in one list or the other.
const READ_ONLY_OK: &[&str] = &[
    "list_sessions",
    "whoami",
    "read_output",
    "wait_for",
    "list_approvals",
];

/// Arguments that satisfy a mutating tool's schema, so a refusal comes from the read-only gate.
fn mutating_tool_args(tool: &str, id: &str) -> Value {
    match tool {
        "create_session" => json!({"path": "/tmp", "tool": "claude", "view": "structured"}),
        "send" => {
            json!({"session_id": id, "message": "hi"})
        }
        "send_to_parent" => json!({"message": "hi"}),
        "set_mcp_access" => json!({"session_id": id, "mcp_access": "tree"}),
        "request_access" => json!({"mcp_access": "full", "reason": "r"}),
        "find_session" => json!({"keywords": ["q"], "reason": "r"}),
        "request_link" | "request_adopt" => json!({"session_id": id, "reason": "r"}),
        "suggest_session" => json!({"title": "t", "prompt": "p", "reason": "r"}),
        "approve" => json!({"session_id": id, "nonce": "n", "decision": "allow"}),
        other => panic!("{other} is neither in READ_ONLY_OK nor given arguments here"),
    }
}

/// `/mcp` has no read-only layer, so each mutating tool refuses itself; reading stays open.
#[tokio::test]
#[serial_test::serial]
async fn every_tool_outside_the_allowlist_refuses_while_read_only() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-read-only";
    let (app, state) = seeded_app(vec![structured_session(id)], true).await;
    let tools = all_tools();
    for allowed in READ_ONLY_OK {
        assert!(
            tools.iter().any(|tool| tool.name == *allowed),
            "{allowed} in READ_ONLY_OK is not a tool"
        );
    }
    for tool in tools.iter().filter(|t| !READ_ONLY_OK.contains(&&*t.name)) {
        let result = call_result(&app, &tool.name, mutating_tool_args(&tool.name, id)).await;
        assert_eq!(
            error_code(&result),
            Some("read_only"),
            "{}: {result}",
            tool.name
        );
        assert_eq!(
            result["structuredContent"]["message"],
            crate::server::api::READ_ONLY_MESSAGE
        );
    }
    assert_eq!(state.instances.read().await.len(), 1);
    assert!(state.acp_event_store.replay_from(id, 0).is_empty());
    let read = call(&app, "read_output", json!({"session_id": id})).await;
    assert_eq!(read["view"], "structured");
}

/// A structured create stores its prompt as the pending initial turn and its parent link, which
/// defaults to the calling session; a refusal comes back with the HTTP error code it carried.
#[tokio::test]
#[serial_test::serial]
async fn create_session_stores_a_structured_prompt_and_its_parent() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::Storage::new_unwatched("test").unwrap();
    let mut parent = Instance::new("parent", "/tmp/aoe-mcp-parent");
    parent.id = "parent".into();
    parent.source_profile = "test".into();
    parent.group_path = "team".into();
    let mut child = Instance::new("child", "/tmp/aoe-mcp-child");
    child.id = "child".into();
    child.source_profile = "test".into();
    child.parent_session_id = Some("parent".into());
    let mut elsewhere = Instance::new("elsewhere", "/tmp/aoe-mcp-elsewhere");
    elsewhere.id = "elsewhere".into();
    elsewhere.source_profile = "other".into();
    test_support::seed_instances_on_disk_for_test("test", vec![parent.clone(), child.clone()]);
    test_support::seed_instances_on_disk_for_test("other", vec![elsewhere.clone()]);
    let (launcher, _launches) = test_support::counting_failing_launcher();
    let secret = std::sync::Arc::new(
        crate::server::session_credential::McpSessionSecret::load_or_generate(
            &crate::session::get_app_dir()
                .unwrap()
                .join("mcp_session_secret"),
        )
        .unwrap(),
    );
    let state_secret = secret.clone();
    let state = test_support::build_test_app_state_impl(
        vec![parent, child, elsewhere],
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        false,
        |state| {
            state.mcp_config.enabled = true;
            state.mcp_session_secret = Some(state_secret);
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state.clone());
    let project = tempfile::tempdir().unwrap();
    // A repository whose hooks nobody has trusted yet.
    let hooked = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(hooked.path().join(".agent-of-empires")).unwrap();
    std::fs::write(
        hooked.path().join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"make setup\"]\n",
    )
    .unwrap();
    let create = |path: &std::path::Path, parent_id: &str| {
        json!({
            "path": path, "tool": "claude", "view": "structured",
            "title": "worker", "prompt": "review the diff", "parent_session_id": parent_id,
        })
    };

    // (path, parent, code); each refusal writes no row.
    let refusals = [
        (project.path(), "missing", "parent_not_found"),
        // `trust_hooks` isn't in the input, so a model can never approve them itself.
        (hooked.path(), "parent", "hooks_need_trust"),
    ];
    for (path, parent_id, code) in refusals {
        let refused = call_result(&app, "create_session", create(path, parent_id)).await;
        assert_eq!(error_code(&refused), Some(code), "{refused}");
        assert_eq!(state.instances.read().await.len(), 3, "{code}");
    }

    let created = call(&app, "create_session", create(project.path(), "parent")).await;
    assert_eq!(created["prompt_sent"], true, "{created}");
    assert_eq!(created["prompt_delivery"], "pending_initial_turn");
    let id = created["session"]["id"].as_str().unwrap();
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .unwrap();
    assert_eq!(row.parent_session_id.as_deref(), Some("parent"));
    assert_eq!(row.group_path, "team");
    let turn = row.pending_initial_turn.unwrap();
    assert_eq!(turn.text, "review the diff");
    assert_eq!(turn.origin, crate::daemon::PromptOrigin::Mcp);
    assert_eq!(turn.origin_session, None);

    // A caller that names no parent becomes it where the new session is in its profile; a group only places it.
    // (caller, extra arguments, parent, group)
    let cases = [
        ("parent", json!({}), Some("parent"), "team"),
        ("child", json!({}), Some("child"), ""),
        (
            "parent",
            json!({"group": "reviews"}),
            Some("parent"),
            "reviews",
        ),
        ("elsewhere", json!({}), None, ""),
    ];
    for (n, (caller, extra, parent, group)) in cases.into_iter().enumerate() {
        let mut arguments = json!({
            "path": project.path(), "tool": "claude", "view": "structured", "title": "spawned",
            "prompt": "go",
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let call = tools_call(4 + n as i64, "create_session", arguments);
        let created = rpc_as(&app, &secret, caller, call).await;
        assert_ne!(created["isError"], json!(true), "{caller}: {created}");
        let id = created["structuredContent"]["session"]["id"]
            .as_str()
            .unwrap();
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.parent_session_id.as_deref(), parent, "{caller} {extra}");
        assert_eq!(row.group_path, group, "{caller} {extra}");
        let turn = row.pending_initial_turn.as_ref().unwrap();
        assert_eq!(
            turn.origin_session.as_deref(),
            Some(caller),
            "{caller} {extra}"
        );
    }
}

/// A scoped caller's `create_session` always makes the caller the parent, also where the
/// unscoped fallback would leave the new session top-level (an explicit group).
#[tokio::test]
#[serial_test::serial]
async fn scoped_create_session_always_makes_the_caller_the_parent() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::Storage::new_unwatched("test").unwrap();
    let mut caller = Instance::new("caller", "/tmp/aoe-mcp-scoped-caller");
    caller.id = "caller".into();
    caller.source_profile = "test".into();
    caller.group_path = "team".into();
    let mut kid = Instance::new("kid", "/tmp/aoe-mcp-scoped-kid");
    kid.id = "kid".into();
    kid.source_profile = "test".into();
    kid.parent_session_id = Some("caller".into());
    let mut boxed = Instance::new("boxed", "/tmp/aoe-mcp-scoped-boxed");
    boxed.id = "boxed".into();
    boxed.source_profile = "test".into();
    boxed.sandbox_info = Some(
        serde_json::from_value(json!({
            "enabled": true, "image": "img", "container_name": "boxed",
        }))
        .unwrap(),
    );
    test_support::seed_instances_on_disk_for_test(
        "test",
        vec![caller.clone(), kid.clone(), boxed.clone()],
    );
    let (launcher, _launches) = test_support::counting_failing_launcher();
    let secret = std::sync::Arc::new(
        crate::server::session_credential::McpSessionSecret::load_or_generate(
            &crate::session::get_app_dir()
                .unwrap()
                .join("mcp_session_secret"),
        )
        .unwrap(),
    );
    let state_secret = secret.clone();
    let state = test_support::build_test_app_state_impl(
        vec![caller, kid, boxed],
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        false,
        |state| {
            state.mcp_config.enabled = true;
            state.mcp_session_secret = Some(state_secret);
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state.clone());
    let project = tempfile::tempdir().unwrap();
    let bearer = secret.scoped_mcp_credential_for("caller");

    let boxed_bearer = secret.scoped_mcp_credential_for("boxed");
    let (status, message) = rpc_with_headers(
        &app,
        Some(&boxed_bearer),
        &[("x-aoe-session", "boxed")],
        tools_call(
            20,
            "create_session",
            json!({
                "path": project.path(), "tool": "claude", "view": "structured",
                "sandbox": false, "yolo_mode": true,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let refused = message.unwrap()["result"].clone();
    assert_eq!(error_code(&refused), Some("out_of_scope"), "{refused}");
    assert!(
        state
            .instances
            .read()
            .await
            .iter()
            .all(|row| row.parent_session_id.as_deref() != Some("boxed")),
        "a sandboxed caller started nothing"
    );

    for (n, extra) in [json!({}), json!({"group": "reviews"})]
        .into_iter()
        .enumerate()
    {
        let mut arguments = json!({
            "path": project.path(), "tool": "claude", "view": "structured", "title": "spawned",
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, message) = rpc_with_headers(
            &app,
            Some(&bearer),
            &[("x-aoe-session", "caller")],
            tools_call(1 + n as i64, "create_session", arguments),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let created = message.unwrap()["result"].clone();
        assert_ne!(created["isError"], json!(true), "{extra}: {created}");
        let id = created["structuredContent"]["session"]["id"]
            .as_str()
            .unwrap();
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.parent_session_id.as_deref(), Some("caller"), "{extra}");
    }

    // A sub-session caller parents its own sessions too, whether it names no parent or itself.
    let kid_bearer = secret.scoped_mcp_credential_for("kid");
    for (n, extra) in [json!({}), json!({"parent_session_id": "kid"})]
        .into_iter()
        .enumerate()
    {
        let mut arguments = json!({
            "path": project.path(), "tool": "claude", "view": "structured", "title": "spawned",
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, message) = rpc_with_headers(
            &app,
            Some(&kid_bearer),
            &[("x-aoe-session", "kid")],
            tools_call(10 + n as i64, "create_session", arguments),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let created = message.unwrap()["result"].clone();
        assert_ne!(created["isError"], json!(true), "{extra}: {created}");
        let id = created["structuredContent"]["session"]["id"]
            .as_str()
            .unwrap();
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.parent_session_id.as_deref(), Some("kid"), "{extra}");
    }
}

/// A terminal session's `send` and `read_output` refuse what HTTP refuses, and read a live pane.
#[tokio::test]
#[serial_test::serial]
async fn terminal_sessions_send_and_read_through_their_pane() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut live = Instance::new("mcp-pane", "/tmp/aoe-mcp-pane");
    live.source_profile = "default".into();
    let mut stopped = Instance::new("mcp-stopped", "/tmp/aoe-mcp-stopped");
    stopped.source_profile = "default".into();
    let (live_id, stopped_id) = (live.id.clone(), stopped.id.clone());
    let mut child = Instance::new("mcp-pane-child", "/tmp/aoe-mcp-pane-child");
    child.source_profile = "default".into();
    child.parent_session_id = Some(live_id.clone());
    let child_id = child.id.clone();
    let pane = live.tmux_session().unwrap();
    let (app, _state, secret) = seeded_app_with_secret(vec![live, stopped, child], false).await;

    // (tool, arguments, error code)
    let refusals = [
        (
            "send",
            json!({"session_id": live_id, "message": "\n"}),
            "invalid_request",
        ),
        (
            "send",
            json!({"session_id": "nope", "message": "hi"}),
            "not_found",
        ),
        ("read_output", json!({"session_id": "nope"}), "not_found"),
        (
            "read_output",
            json!({"session_id": stopped_id}),
            "not_running",
        ),
    ];
    for (tool, arguments, code) in refusals {
        let result = call_result(&app, tool, arguments.clone()).await;
        assert_eq!(
            error_code(&result),
            Some(code),
            "{tool} {arguments}: {result}"
        );
    }

    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let mut args: Vec<String> = [
        "new-session",
        "-d",
        "-s",
        pane.name(),
        "printf 'pane-says-hello\\n'; exec cat",
    ]
    .map(str::to_string)
    .to_vec();
    crate::tmux::utils::append_pane_base_index_args(&mut args, pane.name());
    let started = crate::tmux::tmux_command().args(&args).status().unwrap();
    assert!(started.success());
    let _cleanup = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.name());
    let pane_shows = |needle: &'static str| {
        let (app, live_id) = (app.clone(), live_id.clone());
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let arguments = json!({"session_id": live_id, "lines": 5});
                    let result = call_result(&app, "read_output", arguments).await;
                    let text = result["structuredContent"]["text"].as_str().unwrap_or("");
                    if text.contains(needle) {
                        return result;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the pane never showed {needle:?}"))
        }
    };
    let read = pane_shows("pane-says-hello").await;
    assert_eq!(read["structuredContent"]["view"], "terminal");
    assert!(read["structuredContent"].get("next_since").is_none());

    // A shell pane reads as not running, so send once `cat` owns it; the pane echoes the keys.
    crate::tmux::test_helpers::wait_for_pane_command(
        &crate::tmux::test_helpers::only_pane_id(pane.name()),
        "cat",
    );
    let arguments = json!({"session_id": live_id, "message": "typed-by-mcp\n"});
    let sent = call(&app, "send", arguments).await;
    assert_eq!(sent["disposition"], "sent", "{sent}");
    assert!(sent.get("seq").is_none(), "{sent}");
    pane_shows("typed-by-mcp").await;

    // A terminal parent gets `send_to_parent` typed into its pane, as `send` types it.
    let call = tools_call(9, "send_to_parent", json!({"message": "from-the-child\n"}));
    let sent = rpc_as(&app, &secret, &child_id, call).await;
    assert_eq!(sent["structuredContent"]["disposition"], "sent", "{sent}");
    assert!(sent["structuredContent"].get("seq").is_none(), "{sent}");
    pane_shows("from-the-child").await;
}

/// MCP `send` types into the pane its dialog check read, or refuses, even when the live target
/// moves to another pane after the check, or the checked pane leaves the session. A draft typed
/// after the check refuses at once rather than being waited out.
#[tokio::test]
#[serial_test::serial]
async fn an_mcp_send_types_into_the_pane_it_checked() {
    use crate::tmux::test_helpers::{
        on_draft_seen, on_input_checked, only_pane_id, split_pane, wait_for_pane_command,
        TmuxTestSession, INPUT_BOX_SCRIPT,
    };
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let _guard = crate::session::test_support::isolate_app_dir();
    let shows = |pane: &str, text: &str| {
        crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", pane])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(text))
    };
    let start_cat = |name: &str| {
        let mut args: Vec<String> = ["new-session", "-d", "-s", name, "exec cat"]
            .map(str::to_string)
            .to_vec();
        crate::tmux::utils::append_pane_base_index_args(&mut args, name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .status()
            .unwrap()
            .success());
    };
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        Unpin,
        Kill,
        Move,
        Draft,
    }
    // (case, what happens to the checked pane after the check besides losing its pin, the code)
    for (case, then, want) in [
        ("unpinned", Then::Unpin, None),
        ("killed", Then::Kill, Some("not_running")),
        ("moved", Then::Move, Some("send_failed")),
        ("drafted-after-check", Then::Draft, Some("input_line_busy")),
    ] {
        let mut live = Instance::new("mcp-checked", "/tmp/aoe-mcp-checked");
        live.source_profile = "default".into();
        let live_id = live.id.clone();
        let session = live.tmux_session().unwrap();
        let (app, _state, _secret) = seeded_app_with_secret(vec![live], false).await;
        start_cat(session.name());
        let _cleanup = TmuxTestSession::from_name(session.name());
        let other = TmuxTestSession::new("mcp_checked_other");
        start_cat(other.name());
        let first = only_pane_id(session.name());
        wait_for_pane_command(&first, "cat");
        let checked = split_pane(
            session.name(),
            if then == Then::Draft {
                INPUT_BOX_SCRIPT
            } else {
                "exec cat"
            },
        );
        wait_for_pane_command(&checked, "cat");
        if then == Then::Draft {
            // The draft's clear, at the send's first read of it, would let a wait type.
            let target = checked.clone();
            on_draft_seen(&checked, move || {
                assert!(crate::tmux::tmux_command()
                    .args(["send-keys", "-t", &target, "C-u"])
                    .status()
                    .unwrap()
                    .success());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while shows(&target, "half typed") {
                    assert!(std::time::Instant::now() < deadline, "the draft clears");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let pin =
            crate::tmux::vt::register_live_target_for_test(session.name(), dir.path(), &checked);
        let (target, to) = (checked.clone(), format!("={}:", other.name()));
        // The hook runs on the check's blocking thread, where a panic would read as an
        // unreadable pane; it reports to the test thread instead.
        let (mutated, mutation) = std::sync::mpsc::channel();
        on_input_checked(&checked, move || {
            drop(pin);
            let action = match then {
                Then::Kill => vec!["kill-pane", "-t", &target],
                Then::Move => vec!["join-pane", "-d", "-s", &target, "-t", &to],
                Then::Draft => vec!["send-keys", "-t", &target, "-l", "half typed"],
                Then::Unpin => {
                    let _ = mutated.send(true);
                    return;
                }
            };
            let done = crate::tmux::tmux_command()
                .args(action)
                .status()
                .is_ok_and(|status| status.success());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while then == Then::Draft
                && !shows(&target, "❯ half typed")
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = mutated.send(done && (then != Then::Draft || shows(&target, "❯ half typed")));
        });

        let arguments = json!({"session_id": live_id, "message": "typed-by-mcp"});
        let result = call_result(&app, "send", arguments).await;
        assert!(
            mutation
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the check ran its hook"),
            "{case}: the mutation failed"
        );
        // `display-message -t` falls back to another pane for a gone one; the pane list doesn't.
        let panes = crate::tmux::tmux_command()
            .args(["list-panes", "-a", "-F", "#{pane_id} #{session_name}"])
            .output()
            .unwrap();
        assert!(
            panes.status.success(),
            "{case}: list-panes: {}",
            String::from_utf8_lossy(&panes.stderr)
        );
        let checked_session = String::from_utf8_lossy(&panes.stdout)
            .lines()
            .find_map(|line| {
                line.strip_prefix(&format!("{checked} "))
                    .map(str::to_string)
            });
        match then {
            Then::Kill => assert_eq!(checked_session, None, "{case}: still there"),
            Then::Move => assert_eq!(checked_session.as_deref(), Some(other.name()), "{case}"),
            Then::Unpin | Then::Draft => {}
        }

        if then == Then::Unpin {
            assert_eq!(
                result["structuredContent"]["disposition"], "sent",
                "{case}: {result}"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !shows(&checked, "typed-by-mcp") {
                assert!(std::time::Instant::now() < deadline, "{case}: never typed");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        } else {
            assert_eq!(error_code(&result), want, "{case}: {result}");
            // A killed pane is shown gone by the pane list above; any other is captured.
            if then != Then::Kill {
                assert!(
                    !captured(&checked).contains("typed-by-mcp"),
                    "{case}: typed after the check"
                );
            }
        }
        assert!(
            !captured(&first).contains("typed-by-mcp"),
            "{case}: typed into the other pane"
        );
    }
}

/// MCP `send` never types without a pane its check read. A snapshot that says `Stopped` reads
/// `Gone` before any capture, so it is refused as not running even while its pane is live.
#[tokio::test]
#[serial_test::serial]
async fn an_mcp_send_without_a_checked_pane_is_refused() {
    use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_command, TmuxTestSession};
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut stopped = Instance::new("mcp-stopped", "/tmp/aoe-mcp-stopped");
    stopped.source_profile = "default".into();
    stopped.status = crate::session::Status::Stopped;
    let id = stopped.id.clone();
    let session = stopped.tmux_session().unwrap();
    let (app, _state, _secret) = seeded_app_with_secret(vec![stopped], false).await;
    let mut args: Vec<String> = ["new-session", "-d", "-s", session.name(), "exec cat"]
        .map(str::to_string)
        .to_vec();
    crate::tmux::utils::append_pane_base_index_args(&mut args, session.name());
    assert!(crate::tmux::tmux_command()
        .args(&args)
        .status()
        .unwrap()
        .success());
    let _cleanup = TmuxTestSession::from_name(session.name());
    let pane = only_pane_id(session.name());
    wait_for_pane_command(&pane, "cat");

    let arguments = json!({"session_id": id, "message": "typed-by-mcp"});
    let result = call_result(&app, "send", arguments).await;
    assert_eq!(
        error_code(&result),
        Some("not_running"),
        "stopped-snapshot: {result}"
    );
    assert_eq!(
        result["structuredContent"]["message"], "The terminal session is not running",
        "stopped-snapshot: {result}"
    );
    assert!(
        !captured(&pane).contains("typed-by-mcp"),
        "stopped-snapshot: typed without a checked pane"
    );
}

/// The pane's screen; a failed capture fails the test rather than reading as nothing typed.
fn captured(pane: &str) -> String {
    let out = crate::tmux::tmux_command()
        .args(["capture-pane", "-p", "-t", pane])
        .output()
        .expect("tmux capture-pane");
    assert!(
        out.status.success(),
        "capture {pane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A retried `idempotency_key` answers with the first create's session and delivers nothing:
/// a terminal pane is not typed into again, and a structured session stores no prompt.
#[tokio::test]
#[serial_test::serial]
async fn a_keyed_retry_returns_the_first_session_and_delivers_nothing() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut terminal = Instance::new("keyed-terminal", "/tmp/aoe-mcp-keyed-terminal");
    terminal.source_profile = "default".into();
    terminal.idempotency_key = Some("k-terminal".into());
    let mut structured = structured_session("keyed-structured");
    structured.idempotency_key = Some("k-structured".into());
    let (terminal_id, structured_id) = (terminal.id.clone(), structured.id.clone());
    let (app, state) = seeded_app(vec![terminal, structured], false).await;

    // (view, key, the session the first create made)
    let retries = [
        ("terminal", "k-terminal", terminal_id.as_str()),
        ("structured", "k-structured", structured_id.as_str()),
    ];
    for (view, key, id) in retries {
        let created = call(
            &app,
            "create_session",
            json!({
                "path": "/tmp/aoe-mcp-keyed", "tool": "claude", "view": view,
                "prompt": "do it again", "idempotency_key": key,
            }),
        )
        .await;
        assert_eq!(created["session"]["id"], id, "{view}: {created}");
        assert_eq!(created["fresh"], false, "{view}");
        assert_eq!(created["prompt_delivery"], "replayed", "{view}");
        assert_eq!(created["prompt_sent"], false, "{view}");
        assert_eq!(state.instances.read().await.len(), 2, "{view}");
    }
    let rows = state.instances.read().await;
    let stored = rows.iter().find(|row| row.id == structured_id).unwrap();
    assert!(stored.pending_initial_turn.is_none());
}

/// Text pages stop at the last event that fits whole, so following `next_since` reads every
/// event once; one event that alone is too big comes back whole on its own page.
#[tokio::test]
#[serial_test::serial]
async fn read_output_pages_text_by_rendered_size_without_skipping() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let (long, huge) = ("mcp-long", "mcp-huge");
    let (app, state) = seeded_app(
        vec![structured_session(long), structured_session(huge)],
        false,
    )
    .await;
    let filler = "x".repeat(1_500);
    let prompts: Vec<crate::acp::Event> = (0..60)
        .map(|i| user_prompt(&format!("marker-{i:03} {filler}")))
        .collect();
    seed_events(&state, long, &prompts);

    let (mut since, mut pages, mut text) = (0u64, 0, String::new());
    loop {
        let page = call(
            &app,
            "read_output",
            json!({"session_id": long, "since": since}),
        )
        .await;
        let chunk = page["text"].as_str().unwrap();
        assert!(chunk.len() <= 48_000, "page {pages}: {} bytes", chunk.len());
        assert!(!chunk.contains("truncated"), "page {pages} dropped text");
        assert!(page.get("truncated").is_none(), "{page}");
        text.push_str(chunk);
        pages += 1;
        since = page["next_since"].as_u64().unwrap();
        if page["has_more"] == false {
            break;
        }
        assert!(pages < 10, "the cursor never reached the end");
    }
    assert!(pages > 1, "a ~90 KB transcript fits no single page");
    let found: Vec<usize> = (0..60)
        .filter_map(|i| text.find(&format!("marker-{i:03}")))
        .collect();
    assert_eq!(found.len(), 60, "an event was skipped");
    assert!(found.windows(2).all(|w| w[0] < w[1]), "out of order");
    assert_eq!(since, 60);

    seed_events(
        &state,
        huge,
        &[user_prompt(&"y".repeat(60_000)), user_prompt("after")],
    );
    let first = call(&app, "read_output", json!({"session_id": huge})).await;
    let whole = first["text"].as_str().unwrap();
    assert!(whole.contains(&"y".repeat(60_000)), "{} bytes", whole.len());
    assert!(
        !whole.contains("after"),
        "the next event shares the oversized page"
    );
    assert_eq!(first["next_since"], 1);
    assert_eq!(first["has_more"], true);
    let next = call(&app, "read_output", json!({"session_id": huge, "since": 1})).await;
    assert!(next["text"].as_str().unwrap().contains("after"), "{next}");
}

/// A message that strips to nothing is refused in either view, and nothing is recorded or queued.
#[tokio::test]
#[serial_test::serial]
async fn send_refuses_an_empty_message() {
    for (view, message) in [("structured", "  "), ("terminal", "\n")] {
        let _guard = crate::session::test_support::isolate_app_dir();
        let id = "mcp-send-empty";
        let session = if view == "structured" {
            structured_session(id)
        } else {
            let mut inst = Instance::new(id, &format!("/tmp/aoe-{id}"));
            inst.id = id.to_string();
            inst.source_profile = "default".into();
            inst
        };
        let (app, state) = seeded_app(vec![session], false).await;
        let _cmds = state
            .acp_supervisor
            .test_insert_worker_cmd_recording(id)
            .await;
        let refused =
            call_result(&app, "send", json!({"session_id": id, "message": message})).await;
        assert_eq!(
            error_code(&refused),
            Some("invalid_request"),
            "{view}: {refused}"
        );
        assert!(
            state.acp_event_store.replay_from(id, 0).is_empty(),
            "{view}"
        );
        assert!(
            state
                .session_service
                .queued_prompts_snapshot(id)
                .await
                .is_empty(),
            "{view}"
        );
    }
}

/// A prompt that strips to nothing is refused before a session is created, as `send` refuses it.
#[tokio::test]
#[serial_test::serial]
async fn create_session_refuses_an_empty_prompt() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let (app, state) = seeded_app(Vec::new(), false).await;
    for (view, prompt) in [
        ("terminal", "\n"),
        ("terminal", "\u{1b}[201~"),
        ("structured", "  "),
    ] {
        let refused = call_result(
            &app,
            "create_session",
            json!({"path": "/tmp/aoe-mcp-empty", "tool": "claude", "view": view, "prompt": prompt}),
        )
        .await;
        assert_eq!(
            error_code(&refused),
            Some("invalid_request"),
            "{view} {prompt:?}: {refused}"
        );
    }
    assert!(state.instances.read().await.is_empty());
}

/// A prompt of paste escapes alone strips to nothing for a terminal session, so an omitted view
/// refuses it before the create runs. The `idempotency_key` is left unused, so a corrected retry
/// with that key is a fresh create rather than a replay that delivers nothing.
#[tokio::test]
#[serial_test::serial]
async fn create_session_refuses_an_empty_prompt_before_the_create_uses_its_key() {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.acp.structured_view_agents = vec!["claude".into()];
    })
    .expect("configure the Agent's default view");
    crate::session::Storage::new_unwatched("test").unwrap();
    test_support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = test_support::build_test_app_state_impl(
        Vec::new(),
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        false,
        |state| state.mcp_config.enabled = true,
        std::convert::identity,
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state.clone());
    let project = tempfile::tempdir().unwrap();
    let key = "empty-then-corrected";

    let refused = call_result(
        &app,
        "create_session",
        json!({
            "path": project.path(),
            "tool": "claude",
            "prompt": "\u{1b}[200~\u{1b}[201~",
            "idempotency_key": key,
        }),
    )
    .await;
    assert_eq!(error_code(&refused), Some("invalid_request"), "{refused}");
    assert!(
        state.instances.read().await.is_empty(),
        "the refused create kept a session"
    );

    let created = call(
        &app,
        "create_session",
        json!({
            "path": project.path(),
            "tool": "claude",
            "prompt": "review the diff",
            "idempotency_key": key,
        }),
    )
    .await;
    assert_eq!(created["fresh"], true, "{created}");
    assert_ne!(created["prompt_delivery"], "replayed", "{created}");
}

/// An omitted view is the Daemon's to resolve, so its prompt follows the view the create opened
/// the session in: an Agent named for Structured view whose adapter is missing opens terminal,
/// and nothing is stored as a Structured turn.
#[tokio::test]
#[serial_test::serial]
async fn create_session_delivers_an_omitted_views_prompt_in_the_opened_view() {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.acp.structured_view_agents = vec!["claude".into()];
        config.acp.auto_install_adapters = false;
    })
    .expect("configure the Agent's default view");
    crate::session::Storage::new_unwatched("test").unwrap();
    test_support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = test_support::build_test_app_state_impl(
        Vec::new(),
        vecs(&["localhost"]),
        Vec::new(),
        Some(TOKEN.to_string()),
        false,
        |state| state.mcp_config.enabled = true,
        std::convert::identity,
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state.clone());
    let project = tempfile::tempdir().unwrap();

    let created = call(
        &app,
        "create_session",
        json!({"path": project.path(), "tool": "claude", "prompt": "review the diff"}),
    )
    .await;
    let id = created["session"]["id"].as_str().unwrap();
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .unwrap();
    assert!(!row.is_structured(), "{created}");
    assert_eq!(created["prompt_delivery"], "not_running", "{created}");
    assert_eq!(created["prompt_sent"], false, "{created}");
    assert!(row.pending_initial_turn.is_none(), "{created}");
    assert!(
        state
            .session_service
            .queued_prompts_snapshot(id)
            .await
            .is_empty(),
        "{created}"
    );
}

/// The other half of the same create: an omitted view that opens Structured submits the prompt
/// now that the view is known, instead of storing it with the create, and reports the dispatch.
/// A worker that cannot start leaves the prompt queued behind it instead.
#[tokio::test]
#[serial_test::serial]
async fn create_session_submits_an_omitted_views_prompt_into_the_structured_view() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.acp.structured_view_agents = vec!["claude".into()];
    })
    .expect("configure the Agent's default view");
    crate::session::Storage::new_unwatched("test").unwrap();
    test_support::seed_instances_on_disk_for_test("test", Vec::new());

    // (case, the launcher the worker starts through, the delivery it decides)
    for (case, succeeds, delivery) in [
        ("sent", true, "sent"),
        ("queued", false, "pending_initial_turn"),
    ] {
        let state = test_support::build_test_app_state_impl(
            Vec::new(),
            vecs(&["localhost"]),
            Vec::new(),
            Some(TOKEN.to_string()),
            false,
            |state| state.mcp_config.enabled = true,
            move |supervisor| {
                supervisor.with_launcher(if succeeds {
                    test_support::succeeding_launcher()
                } else {
                    test_support::counting_failing_launcher().0
                })
            },
        );
        test_support::refresh_canonical_metadata_for_test(&state).await;
        let app = test_support::build_router_for_test(state.clone());
        let project = tempfile::tempdir().unwrap();

        let created = call(
            &app,
            "create_session",
            json!({"path": project.path(), "tool": "claude", "prompt": "review the diff"}),
        )
        .await;
        let id = created["session"]["id"].as_str().unwrap();
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .unwrap();
        assert!(row.is_structured(), "{case}: {created}");
        assert!(row.pending_initial_turn.is_none(), "{case}: {created}");
        assert_eq!(created["prompt_delivery"], delivery, "{case}: {created}");
        let prompt = state
            .acp_event_store
            .replay_from(id, 0)
            .into_iter()
            .find_map(|(_, event)| match event {
                crate::acp::Event::UserPromptSent { text, origin, .. } => Some((text, origin)),
                _ => None,
            });
        assert_eq!(created["prompt_sent"], true, "{case}: {created}");
        assert!(created["prompt_error"].is_null(), "{case}: {created}");
        if delivery == "sent" {
            assert_eq!(
                prompt,
                Some((
                    "review the diff".to_string(),
                    crate::daemon::PromptOrigin::Mcp
                )),
                "{case}: {created}"
            );
        } else {
            assert_eq!(prompt, None, "{case}: {created}");
            let queued = state.session_service.queued_prompts_snapshot(id).await;
            assert_eq!(
                queued
                    .iter()
                    .map(|row| row.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["review the diff"],
                "{case}: {created}"
            );
        }
    }
}

fn approval_requested(
    nonce: &str,
    options: Vec<crate::acp::approvals::ApprovalOption>,
) -> crate::acp::Event {
    use crate::acp::approvals::{is_choice_list, Approval, Nonce};
    crate::acp::Event::ApprovalRequested {
        approval: Approval {
            nonce: Nonce(nonce.into()),
            tool_call: crate::acp::state::ToolCall {
                id: format!("call-{nonce}"),
                name: "Bash".into(),
                kind: "execute".into(),
                args_preview: json!({"command": "cargo test\nmore"}).to_string(),
                prompt: None,
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
            destructive: false,
            choice: is_choice_list(&options),
            options,
            plan: None,
            requested_at: crate::time::Timestamp::now(),
            resolved: None,
        },
    }
}

/// Waits until a `wait_for` has subscribed to the status broadcast.
async fn await_subscriber(state: &crate::server::AppState, before: usize) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while state.status_tx.receiver_count() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "wait_for never subscribed"
        );
        tokio::task::yield_now().await;
    }
}

/// Moves a session's status as the daemon does: in the store, then on the broadcast.
async fn move_status(state: &crate::server::AppState, id: &str, to: crate::session::Status) {
    let mut instances = state.instances.write().await;
    let inst = instances.iter_mut().find(|i| i.id == id).unwrap();
    let old = inst.status;
    inst.status = to;
    crate::server::push::publish_status_change(&state.status_tx, inst, old);
}

/// `wait_for` answers a broadcast status change at once, and the current status with
/// `timed_out` when the deadline passes first.
#[tokio::test]
#[serial_test::serial]
async fn wait_for_returns_on_a_status_broadcast_or_times_out() {
    use crate::session::Status;
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-wait";
    let mut session = structured_session(id);
    session.status = Status::Running;
    let (app, state) = seeded_app(vec![session], false).await;

    let timed_out = call(&app, "wait_for", json!({"session_id": id, "timeout_s": 0})).await;
    assert_eq!(timed_out["status"], "Running", "{timed_out}");
    assert_eq!(timed_out["timed_out"], true);
    assert_eq!(timed_out["pending_approvals"], json!([]));

    let subscribers = state.status_tx.receiver_count();
    let waiter = tokio::spawn({
        let app = app.clone();
        async move {
            call(
                &app,
                "wait_for",
                json!({"session_id": id, "timeout_s": 300}),
            )
            .await
        }
    });
    await_subscriber(&state, subscribers).await;
    // A status outside `states` does not end the wait.
    move_status(&state, id, Status::Starting).await;
    move_status(&state, id, Status::Idle).await;
    let woke = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("wait_for returned on the broadcast")
        .unwrap();
    assert_eq!(woke["status"], "Idle", "{woke}");
    assert_eq!(woke["timed_out"], false);

    let unknown = call_result(
        &app,
        "wait_for",
        json!({"session_id": "nope", "timeout_s": 0}),
    )
    .await;
    assert_eq!(error_code(&unknown), Some("not_found"));

    // A session being deleted is gone, whether the wait sees it start or end that way, and
    // even when `states` names it.
    let subscribers = state.status_tx.receiver_count();
    let waiter = tokio::spawn({
        let app = app.clone();
        async move {
            call_result(
                &app,
                "wait_for",
                json!({"session_id": id, "states": ["Running"], "timeout_s": 300}),
            )
            .await
        }
    });
    await_subscriber(&state, subscribers).await;
    move_status(&state, id, Status::Deleting).await;
    let deleted = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("wait_for returned on the deletion")
        .unwrap();
    assert_eq!(error_code(&deleted), Some("not_found"), "{deleted}");
    for timeout_s in [0, 300] {
        let named = call_result(
            &app,
            "wait_for",
            json!({"session_id": id, "states": ["Deleting"], "timeout_s": timeout_s}),
        )
        .await;
        assert_eq!(error_code(&named), Some("not_found"), "{named}");
    }
}

/// `wait_for` matches the status HTTP reports: a live session whose agent cannot report
/// status is Running, on the first read and on a broadcast of its stored Unknown.
#[tokio::test]
#[serial_test::serial]
async fn wait_for_sees_a_session_without_detection_as_running() {
    use crate::session::Status;
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-wait-shell";
    let mut session = structured_session(id);
    session.view = crate::session::View::Terminal;
    session.tool = "my-shell".into();
    session.status = Status::Unknown;
    let (app, state) = seeded_app(vec![session], false).await;
    let args = json!({"session_id": id, "states": ["Running"], "timeout_s": 0});
    let first = call(&app, "wait_for", args).await;
    assert_eq!(first["status"], "Running", "{first}");
    assert_eq!(first["timed_out"], false);

    // Polling reads a pane it has no detector for as Unknown or Idle; both wake the wait.
    for polled in [Status::Unknown, Status::Idle] {
        move_status(&state, id, Status::Stopped).await;
        let subscribers = state.status_tx.receiver_count();
        let waiter = tokio::spawn({
            let app = app.clone();
            async move {
                call(
                    &app,
                    "wait_for",
                    json!({"session_id": id, "states": ["Running"], "timeout_s": 300}),
                )
                .await
            }
        });
        await_subscriber(&state, subscribers).await;
        move_status(&state, id, polled).await;
        let woke = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
            .await
            .expect("wait_for returned on the broadcast")
            .unwrap();
        assert_eq!(woke["status"], "Running", "{polled:?} {woke}");
        assert_eq!(woke["timed_out"], false);
    }
}

/// A notified Idle ends a wait for Idle even when the next turn has started by the time the
/// waiter runs: both changes are committed before it reads either.
#[tokio::test]
#[serial_test::serial]
async fn wait_for_keeps_an_idle_notification_that_running_already_followed() {
    use crate::session::Status;
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-wait-idle-then-running";
    let mut session = structured_session(id);
    session.status = Status::Running;
    let (app, state) = seeded_app(vec![session], false).await;
    let subscribers = state.status_tx.receiver_count();
    let waiter = tokio::spawn({
        let app = app.clone();
        async move {
            call(
                &app,
                "wait_for",
                json!({"session_id": id, "states": ["Idle"], "timeout_s": 300}),
            )
            .await
        }
    });
    await_subscriber(&state, subscribers).await;
    move_status(&state, id, Status::Idle).await;
    move_status(&state, id, Status::Running).await;
    let woke = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("wait_for returned on the Idle broadcast")
        .unwrap();
    assert_eq!(woke["status"], "Idle", "{woke}");
    assert_eq!(woke["timed_out"], false);
}

/// With `after_seq`, an `Idle` read before that turn ended is the previous turn's, so the
/// wait goes on; once the turn ends the result carries the transcript after the prompt.
#[tokio::test]
#[serial_test::serial]
async fn wait_for_after_seq_waits_for_that_turn_and_returns_its_messages() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-wait-seq";
    let (app, state) = seeded_app(vec![structured_session(id)], false).await;
    let prompt = user_prompt("what is two plus two");
    seed_events(&state, id, std::slice::from_ref(&prompt));
    let args = json!({"session_id": id, "after_seq": 1, "timeout_s": 0});

    let pending = call(&app, "wait_for", args).await;
    assert_eq!(pending["status"], "Idle", "{pending}");
    assert_eq!(pending["timed_out"], true, "{pending}");

    let subscribers = state.status_tx.receiver_count();
    let waiter = tokio::spawn({
        let app = app.clone();
        async move {
            call(
                &app,
                "wait_for",
                json!({"session_id": id, "after_seq": 1, "timeout_s": 300}),
            )
            .await
        }
    });
    await_subscriber(&state, subscribers).await;
    let rest = [
        crate::acp::Event::AgentMessageChunk {
            text: "four".into(),
            message_id: None,
        },
        crate::acp::Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        },
    ];
    for (seq, event) in (2..).zip(&rest) {
        state.acp_event_store.record(id, seq, event).expect("seed");
    }
    move_status(&state, id, crate::session::Status::Running).await;
    move_status(&state, id, crate::session::Status::Idle).await;
    let done = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("wait_for returned once the turn ended")
        .unwrap();
    assert_eq!(done["status"], "Idle", "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    let messages = done["messages"].as_str().unwrap();
    assert!(messages.contains("four"), "{messages}");
    assert!(!messages.contains("two plus two"), "{messages}");
    assert_eq!(done["next_since"], 3);
    assert_eq!(done["has_more"], false);
}

/// A failed turn-end query is not a confirmed turn end: the wait times out instead.
#[tokio::test]
#[serial_test::serial]
async fn wait_for_after_seq_does_not_settle_when_the_event_query_fails() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-wait-seq-query-fails";
    let (app, state) = seeded_app(vec![structured_session(id)], false).await;
    seed_events(&state, id, &[user_prompt("what is two plus two")]);
    state
        .acp_event_store
        .hold_writer()
        .execute_batch("DROP TABLE acp_events")
        .expect("break the store");

    let result = call(
        &app,
        "wait_for",
        json!({"session_id": id, "after_seq": 1, "timeout_s": 0}),
    )
    .await;
    assert_eq!(result["timed_out"], true, "{result}");
}

/// Approvals seeded through the event log are listed, by `wait_for` too, and each decision
/// kind reaches the agent; a choice list takes only a named option, and an unknown nonce errors.
#[tokio::test]
#[serial_test::serial]
async fn approvals_are_listed_and_settled_by_nonce() {
    use crate::acp::approvals::{ApprovalDecision, ApprovalOption, ApprovalOptionKind};
    let _guard = crate::session::test_support::isolate_app_dir();
    let id = "mcp-approve";
    let mut session = structured_session(id);
    session.status = crate::session::Status::Waiting;
    let (app, state) = seeded_app(vec![session], false).await;

    // Without a running worker nothing can settle them, so none are listed.
    let answers = vec![
        ApprovalOption {
            option_id: "red".into(),
            name: "Red".into(),
            kind: ApprovalOptionKind::AllowOnce,
        },
        ApprovalOption {
            option_id: "blue".into(),
            name: "Blue".into(),
            kind: ApprovalOptionKind::AllowOnce,
        },
    ];
    let nonces = ["n-allow", "n-always", "n-deny", "n-choice"];
    let events: Vec<_> = nonces
        .iter()
        .map(|nonce| {
            let options = if *nonce == "n-choice" {
                answers.clone()
            } else {
                Vec::new()
            };
            approval_requested(nonce, options)
        })
        .collect();
    seed_events(&state, id, &events);
    let listed = call(&app, "list_approvals", json!({"session_id": id})).await;
    assert_eq!(listed["approvals"], json!([]), "{listed}");
    let no_worker = call_result(
        &app,
        "approve",
        json!({"session_id": id, "nonce": "n-allow", "decision": "allow"}),
    )
    .await;
    assert_eq!(error_code(&no_worker), Some("not_running"), "{no_worker}");

    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording(id)
        .await;
    let mut parked = std::collections::HashMap::new();
    for nonce in nonces {
        parked.insert(
            nonce,
            state.acp_supervisor.test_park_approval(id, nonce).await,
        );
    }

    let listed = call(&app, "list_approvals", json!({"session_id": id})).await;
    let approvals = listed["approvals"].as_array().unwrap();
    let listed_nonces: Vec<&str> = approvals
        .iter()
        .map(|a| a["nonce"].as_str().unwrap())
        .collect();
    assert_eq!(listed_nonces, nonces);
    assert_eq!(approvals[0]["tool_name"], "Bash");
    assert_eq!(approvals[0]["summary"], "cargo test");
    assert_eq!(approvals[3]["choice"], true);
    assert_eq!(approvals[3]["options"][1]["option_id"], "blue");
    assert_eq!(approvals[3]["options"][1]["kind"], "allow_once");

    let waited = call(&app, "wait_for", json!({"session_id": id, "timeout_s": 0})).await;
    assert_eq!(waited["status"], "Waiting", "{waited}");
    assert_eq!(waited["timed_out"], false);
    assert_eq!(waited["pending_approvals"].as_array().unwrap().len(), 4);

    // (arguments, error code) for refusals that leave the approval pending.
    let refused = [
        (
            json!({"nonce": "n-choice", "decision": "allow"}),
            "invalid_request",
        ),
        (
            json!({"nonce": "n-choice", "decision": "option"}),
            "invalid_request",
        ),
        (
            json!({"nonce": "n-choice", "decision": "option", "option_id": "green"}),
            "invalid_request",
        ),
        (
            json!({"nonce": "n-unknown", "decision": "allow"}),
            "not_found",
        ),
    ];
    for (mut arguments, code) in refused {
        arguments["session_id"] = id.into();
        let result = call_result(&app, "approve", arguments.clone()).await;
        assert_eq!(error_code(&result), Some(code), "{arguments}: {result}");
    }

    // (nonce, arguments, what the agent receives)
    let settled = [
        (
            "n-allow",
            json!({"decision": "allow"}),
            (ApprovalDecision::Allow, None),
        ),
        (
            "n-always",
            json!({"decision": "always"}),
            (ApprovalDecision::AllowAlways, None),
        ),
        (
            "n-deny",
            json!({"decision": "deny"}),
            (ApprovalDecision::Deny, None),
        ),
        (
            "n-choice",
            json!({"decision": "option", "option_id": "blue"}),
            (ApprovalDecision::Allow, Some("blue".to_string())),
        ),
    ];
    for (nonce, mut arguments, want) in settled {
        arguments["session_id"] = id.into();
        arguments["nonce"] = nonce.into();
        let approved = call(&app, "approve", arguments).await;
        assert_eq!(approved["approved"], true, "{nonce}");
        let answer = parked.remove(nonce).unwrap().await.unwrap();
        assert_eq!(answer, Some(want), "{nonce}");
    }

    // The log still lists it until the agent records the resolution, but the agent no longer
    // holds the nonce.
    let again = call_result(
        &app,
        "approve",
        json!({"session_id": id, "nonce": "n-allow", "decision": "allow"}),
    )
    .await;
    assert_eq!(error_code(&again), Some("not_found"), "{again}");
}

/// A terminal session has no approvals or turns: none are listed, `approve` is refused, and
/// `after_seq` is ignored.
#[tokio::test]
#[serial_test::serial]
async fn terminal_sessions_have_no_approvals() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut session = Instance::new("term", "/tmp/aoe-term");
    session.source_profile = "default".into();
    let id = session.id.clone();
    let (app, _state) = seeded_app(vec![session], false).await;

    let listed = call(&app, "list_approvals", json!({"session_id": id})).await;
    assert_eq!(listed["approvals"], json!([]));
    // It has no event seqs, so `after_seq` does not hold an `Idle` wait open.
    let waited = call(
        &app,
        "wait_for",
        json!({"session_id": id, "after_seq": 5, "timeout_s": 0}),
    )
    .await;
    assert_eq!(waited["status"], "Idle", "{waited}");
    assert_eq!(waited["timed_out"], false, "{waited}");
    assert!(waited.get("messages").is_none(), "{waited}");
    let refused = call_result(
        &app,
        "approve",
        json!({"session_id": id, "nonce": "n", "decision": "allow"}),
    )
    .await;
    assert_eq!(error_code(&refused), Some("invalid_request"), "{refused}");
}

/// [`seeded_app`] with a session-credential secret, so a test can call as a seeded session.
async fn seeded_app_with_secret(
    prior: Vec<Instance>,
    read_only: bool,
) -> (
    axum::Router,
    std::sync::Arc<crate::server::AppState>,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    test_support::seed_instances_on_disk_for_test("default", prior.clone());
    let (state, secret) = mcp_session_secret_state_configured(prior, Some(TOKEN), |state| {
        state.read_only = read_only;
    });
    test_support::refresh_canonical_metadata_for_test(&state).await;
    (
        test_support::build_router_for_test(state.clone()),
        state,
        secret,
    )
}

/// One JSON-RPC request made as session `id` with its credential; returns its `result`.
async fn rpc_as(
    app: &axum::Router,
    secret: &crate::server::session_credential::McpSessionSecret,
    id: &str,
    body: Value,
) -> Value {
    let bearer = secret.credential_for(id);
    let (status, message) =
        rpc_with_headers(app, Some(&bearer), &[("x-aoe-session", id)], body).await;
    assert_eq!(status, StatusCode::OK);
    message.unwrap()["result"].clone()
}

/// `send_to_parent` is listed only to a caller whose parent is live, refuses any other caller
/// with `no_parent`, and otherwise delivers into the parent as `send` does.
#[tokio::test]
#[serial_test::serial]
async fn send_to_parent_is_listed_and_delivers_only_for_a_live_parent() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let parent = structured_session("mcp-parent");
    let mut child = structured_session("mcp-child");
    child.parent_session_id = Some(parent.id.clone());
    let orphan = structured_session("mcp-orphan");
    let mut trashed_parent = structured_session("mcp-trashed-parent");
    trashed_parent.trash();
    let mut stranded = structured_session("mcp-stranded");
    stranded.parent_session_id = Some(trashed_parent.id.clone());
    let mut archived_parent = structured_session("mcp-archived-parent");
    archived_parent.archive();
    let mut shelved = structured_session("mcp-shelved");
    shelved.parent_session_id = Some(archived_parent.id.clone());
    let mut dangling = structured_session("mcp-dangling");
    dangling.parent_session_id = Some("no-such-session".into());
    let rows = vec![
        parent,
        child,
        orphan,
        trashed_parent,
        stranded,
        archived_parent,
        shelved,
        dangling,
    ];
    let (app, state, secret) = seeded_app_with_secret(rows, false).await;
    let _cmds = state
        .acp_supervisor
        .test_insert_worker_cmd_recording("mcp-parent")
        .await;

    let message = json!({"message": "child is done"});
    // (caller, listed); `None` is the plain daemon bearer.
    let cases = [
        (None, false),
        (Some("mcp-orphan"), false),
        (Some("mcp-stranded"), false),
        (Some("mcp-shelved"), false),
        (Some("mcp-dangling"), false),
        (Some("mcp-child"), true),
    ];
    for (caller, listed) in cases {
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let call = tools_call(2, "send_to_parent", message.clone());
        let (tools, result) = match caller {
            Some(id) => (
                rpc_as(&app, &secret, id, list).await,
                rpc_as(&app, &secret, id, call).await,
            ),
            None => (
                rpc(&app, Some(TOKEN), list).await.1.unwrap()["result"].clone(),
                call_result(&app, "send_to_parent", message.clone()).await,
            ),
        };
        let names: Vec<&str> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.contains(&"send_to_parent"), listed, "{caller:?}");
        if listed {
            let sent = &result["structuredContent"];
            assert_eq!(sent["disposition"], "sent", "{result}");
            assert_eq!(sent["parent_session_id"], "mcp-parent", "{result}");
            let recorded = state
                .acp_event_store
                .replay_from("mcp-parent", 0)
                .into_iter()
                .find_map(|(seq, e)| {
                    matches!(&e, crate::acp::Event::UserPromptSent { text, .. } if text == "child is done")
                        .then_some(seq)
                });
            assert!(recorded.is_some(), "{result}");
            assert_eq!(sent["seq"].as_u64(), recorded, "{result}");
        } else {
            assert_eq!(
                error_code(&result),
                Some("no_parent"),
                "{caller:?}: {result}"
            );
        }
    }
    for id in ["mcp-trashed-parent", "mcp-archived-parent"] {
        assert!(state.acp_event_store.replay_from(id, 0).is_empty(), "{id}");
    }

    // Read-only refuses it before anything is delivered.
    let (app, state, secret) = seeded_app_with_secret(
        vec![structured_session("mcp-parent"), {
            let mut child = structured_session("mcp-child");
            child.parent_session_id = Some("mcp-parent".into());
            child
        }],
        true,
    )
    .await;
    let result = rpc_as(
        &app,
        &secret,
        "mcp-child",
        tools_call(3, "send_to_parent", message),
    )
    .await;
    assert_eq!(error_code(&result), Some("read_only"), "{result}");
    assert!(state
        .acp_event_store
        .replay_from("mcp-parent", 0)
        .is_empty());
}

/// `send` and `send_to_parent` record the authenticated calling session as the sender; a
/// credential-less call has none, and a sender named in the arguments is ignored.
#[tokio::test]
#[serial_test::serial]
async fn mcp_send_attributes_the_authenticated_calling_session() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let parent = structured_session("mcp-attr-parent");
    let mut child = structured_session("mcp-attr-child");
    child.parent_session_id = Some(parent.id.clone());
    let peer = structured_session("mcp-attr-peer");
    let other = structured_session("mcp-attr-other");
    let (parent_id, child_id) = (parent.id.clone(), child.id.clone());
    let (peer_id, other_id) = (peer.id.clone(), other.id.clone());
    let (app, state, secret) =
        seeded_app_with_secret(vec![parent, child, peer, other], false).await;
    // A turn in flight queues the next send, so each case targets its own session.
    let mut _cmds = Vec::new();
    for id in [&parent_id, &peer_id, &other_id] {
        _cmds.push(
            state
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await,
        );
    }
    let forged = json!({"origin_session": "forged", "sender": "forged"});
    let with_forged = |mut args: Value| {
        args.as_object_mut()
            .unwrap()
            .extend(forged.as_object().unwrap().clone());
        args
    };

    // (text, tool, arguments, target, caller, expected sender)
    let cases = [
        (
            "via send",
            "send",
            json!({"session_id": peer_id, "message": "via send"}),
            &peer_id,
            Some(&child_id),
            Some(child_id.clone()),
        ),
        (
            "via parent",
            "send_to_parent",
            json!({"message": "via parent"}),
            &parent_id,
            Some(&child_id),
            Some(child_id.clone()),
        ),
        (
            "no caller",
            "send",
            json!({"session_id": other_id, "message": "no caller"}),
            &other_id,
            None,
            None,
        ),
    ];
    for (text, tool, arguments, target, caller, expected) in cases {
        let arguments = with_forged(arguments);
        let sent = match caller {
            Some(caller) => {
                let result = rpc_as(&app, &secret, caller, tools_call(3, tool, arguments)).await;
                assert_ne!(result["isError"], json!(true), "{text}: {result}");
                result["structuredContent"].clone()
            }
            None => call(&app, tool, arguments).await,
        };
        assert!(sent["seq"].is_u64(), "{text}: {sent}");
        let origin_session = state
            .acp_event_store
            .replay_from(target, 0)
            .into_iter()
            .find_map(|(_, e)| match e {
                crate::acp::Event::UserPromptSent {
                    text: t,
                    origin_session,
                    ..
                } if t == text => Some(origin_session),
                _ => None,
            });
        assert_eq!(origin_session, Some(expected), "{text}");
    }
}

/// The scoped credential passes the passphrase login on `/mcp` from a remote address, which no
/// other session credential does, and names its session.
#[tokio::test]
async fn scoped_credential_passes_the_passphrase_wall_on_mcp_only() {
    let inst = session_in("caller", "work", None);
    let id = inst.id.clone();
    let (state, secret) = mcp_session_secret_state_configured(vec![inst], None, |state| {
        state.login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    });
    let app = test_support::build_router_for_test(state);
    let scoped = secret.scoped_mcp_credential_for(&id);
    let plain = secret.credential_for(&id);
    let derived = secret.plugin_server_credential_for("plug", "srv", &id);

    let remote = |uri: &str, bearer: &str| {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "tools/call")
            .header("Mcp-Name", "whoami")
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header("x-aoe-session", &id)
            .body(axum::body::Body::from(modern_whoami_body()))
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [203, 0, 113, 7],
                5555,
            ))));
        req
    };

    let resp = app.clone().oneshot(remote("/mcp", &scoped)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        structured_content("whoami", &body["result"])["session"]["id"],
        id
    );

    for (what, uri, bearer) in [
        ("plain credential on /mcp", "/mcp", &plain),
        ("plugin credential on /mcp", "/mcp", &derived),
        (
            "scoped credential on the REST API",
            "/api/sessions",
            &scoped,
        ),
    ] {
        let resp = app.clone().oneshot(remote(uri, bearer)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{what}");
    }

    let mut other = session_in("other", "work", None);
    other.trash();
    let (state, secret) = mcp_session_secret_state_configured(vec![other.clone()], None, |state| {
        state.login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    });
    let app = test_support::build_router_for_test(state);
    let bearer = secret.scoped_mcp_credential_for(&other.id);
    let mut req = remote("/mcp", &bearer);
    req.headers_mut()
        .insert("x-aoe-session", other.id.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a trashed session's credential is suspended"
    );
}

/// A caller holding only its scoped credential reaches its own session and the ones it
/// started, and nothing else.
#[tokio::test]
#[serial_test::serial]
async fn scoped_credential_is_confined_to_its_own_session_tree() {
    let _guard = crate::session::test_support::isolate_app_dir();
    std::fs::write(
        crate::session::get_app_dir()
            .unwrap()
            .join("workspace-ordering.json"),
        br#"{"order":["manual-last"],"repositories":["/seeded-repo"]}"#,
    )
    .unwrap();
    crate::session::Storage::new_unwatched("default")
        .unwrap()
        .update(|_instances, groups| {
            groups.push(aoe_daemon_client::Group::new(
                "seeded-group",
                "seeded-group",
            ));
            Ok(())
        })
        .unwrap();
    let caller = session_in("caller", "work", None);
    let mut child = session_in("child", "work", Some(&caller.id));
    child.idempotency_key = Some("own-key".into());
    child.suggestion = Some(aoe_daemon_client::SuggestionOrigin {
        provider_id: "gh".into(),
        id: "42".into(),
        profile: None,
        source_url: Some("https://example.test/42".into()),
    });
    let mut other = session_in("other", "work", None);
    other.idempotency_key = Some("foreign-key".into());
    let mut trashed = session_in("trashed", "work", None);
    trashed.trash();
    let (caller_id, child_id, other_id) = (caller.id.clone(), child.id.clone(), other.id.clone());
    let (state, secret) =
        mcp_session_secret_state(vec![caller, child, other, trashed], Some(TOKEN));
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state);
    let bearer = secret.scoped_mcp_credential_for(&caller_id);
    let headers = [("x-aoe-session", caller_id.as_str())];

    let call = |name: &'static str, arguments: Value| {
        let (app, bearer) = (app.clone(), bearer.clone());
        async move {
            let (status, message) = rpc_with_headers(
                &app,
                Some(&bearer),
                &headers,
                tools_call(1, name, arguments),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}");
            message.unwrap()["result"].clone()
        }
    };
    let code = |result: &Value| error_code(result).map(str::to_string);

    let (_, listed) = rpc_with_headers(
        &app,
        Some(&bearer),
        &headers,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    let names: Vec<String> = listed.unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"whoami".to_string()), "{names:?}");
    assert!(names.contains(&"create_session".to_string()), "{names:?}");
    assert!(!names.contains(&"suggest_session".to_string()), "{names:?}");

    let listed = call("list_sessions", json!({})).await;
    let ids: Vec<String> = listed["structuredContent"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    let mut ids = ids;
    ids.sort();
    let mut reached = vec![caller_id.clone(), child_id.clone()];
    reached.sort();
    assert_eq!(ids, reached, "lists what the caller reaches");
    let child_row = listed["structuredContent"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == child_id)
        .unwrap();
    assert!(
        child_row["suggestion"].is_null(),
        "a foreign suggestion source stays hidden: {child_row}"
    );
    let envelope = &listed["structuredContent"];
    assert_eq!(envelope["workspace_ordering"], json!([]), "{envelope}");
    assert_eq!(envelope["repository_order"], json!([]), "{envelope}");
    assert_eq!(envelope["group_order"], json!({}), "{envelope}");
    assert_eq!(envelope["trashed_count"], json!(0), "{envelope}");

    let (_, unconfined) = rpc(&app, Some(TOKEN), tools_call(9, "list_sessions", json!({}))).await;
    let unconfined = unconfined.unwrap();
    let unconfined = &unconfined["result"]["structuredContent"];
    assert_eq!(unconfined["trashed_count"], json!(1), "{unconfined}");
    assert!(
        unconfined["workspace_ordering"]
            .as_array()
            .is_some_and(|order| !order.is_empty()),
        "{unconfined}"
    );
    assert_eq!(
        unconfined["repository_order"],
        json!(["/seeded-repo"]),
        "{unconfined}"
    );
    assert!(
        unconfined["group_order"]
            .as_object()
            .is_some_and(|profiles| profiles
                .values()
                .any(|groups| groups == &json!(["seeded-group"]))),
        "{unconfined}"
    );

    let refused = call("list_sessions", json!({"children_of": other_id})).await;
    assert_eq!(code(&refused).as_deref(), Some("out_of_scope"), "{refused}");

    for tool in ["read_output", "wait_for", "list_approvals"] {
        let refused = call(tool, json!({"session_id": other_id})).await;
        assert_eq!(code(&refused).as_deref(), Some("out_of_scope"), "{tool}");
    }
    let approvals = call("list_approvals", json!({"session_id": child_id})).await;
    assert_ne!(approvals["isError"], json!(true), "{approvals}");
    assert_eq!(
        approvals["structuredContent"]["approvals"],
        json!([]),
        "{approvals}"
    );
    let waited = call("wait_for", json!({"session_id": child_id, "timeout_s": 1})).await;
    assert_ne!(waited["isError"], json!(true), "{waited}");
    assert!(
        waited["structuredContent"]["status"].is_string(),
        "{waited}"
    );
    let output = call("read_output", json!({"session_id": child_id})).await;
    assert_eq!(
        code(&output).as_deref(),
        Some("not_running"),
        "the child's stopped pane is reached, not refused by scope: {output}"
    );
    let refused = call("send", json!({"session_id": other_id, "message": "hi"})).await;
    assert_eq!(code(&refused).as_deref(), Some("out_of_scope"));
    let refused = call(
        "approve",
        json!({"session_id": other_id, "nonce": "n", "decision": "allow"}),
    )
    .await;
    assert_eq!(code(&refused).as_deref(), Some("out_of_scope"));

    let refused = call("suggest_session", json!({"title": "t", "prompt": "p"})).await;
    assert_eq!(code(&refused).as_deref(), Some("out_of_scope"), "{refused}");

    let refused = call(
        "create_session",
        json!({"path": "/repo", "tool": "claude", "parent_session_id": other_id}),
    )
    .await;
    assert_eq!(code(&refused).as_deref(), Some("out_of_scope"), "{refused}");

    let replay = call(
        "create_session",
        json!({"path": "/repo", "tool": "claude", "idempotency_key": "foreign-key"}),
    )
    .await;
    assert_eq!(code(&replay).as_deref(), Some("out_of_scope"), "{replay}");
    let own_replay = call(
        "create_session",
        json!({"path": "/repo", "tool": "claude", "idempotency_key": "own-key"}),
    )
    .await;
    assert_ne!(own_replay["isError"], json!(true), "{own_replay}");
    assert_eq!(
        own_replay["structuredContent"]["session"]["id"],
        json!(child_id),
        "{own_replay}"
    );
    assert_eq!(
        own_replay["structuredContent"]["fresh"],
        json!(false),
        "{own_replay}"
    );
    assert!(
        own_replay["structuredContent"]["session"]["suggestion"].is_null(),
        "a replayed descendant hides its suggestion source: {own_replay}"
    );

    let adopted = call("create_session", json!({"path": "/repo", "tool": "claude"})).await;
    assert_ne!(
        code(&adopted).as_deref(),
        Some("out_of_scope"),
        "an omitted parent becomes the caller: {adopted}"
    );
}

/// The daemon-wide token and the plain session credential keep their full reach.
#[tokio::test]
async fn unscoped_callers_still_reach_every_session() {
    let caller = session_in("caller", "work", None);
    let other = session_in("other", "work", None);
    let foreign_child = session_in("foreign-child", "work", Some(&other.id));
    let (caller_id, other_id, foreign_child_id) = (
        caller.id.clone(),
        other.id.clone(),
        foreign_child.id.clone(),
    );
    let (app, secret) = app_with_mcp_session_secret(vec![caller, other, foreign_child]);
    let plain = secret.credential_for(&caller_id);

    for (token, headers) in [
        (TOKEN.to_string(), Vec::new()),
        (plain, vec![("x-aoe-session", caller_id.as_str())]),
    ] {
        let (_, message) = rpc_with_headers(
            &app,
            Some(&token),
            &headers,
            tools_call(1, "list_sessions", json!({"children_of": other_id})),
        )
        .await;
        let result = message.unwrap()["result"].clone();
        assert_ne!(result["isError"], json!(true), "{result}");
        let envelope = &result["structuredContent"];
        let ids: Vec<&str> = envelope["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [foreign_child_id.as_str()],
            "a caller that is not confined lists another tree's children: {result}"
        );
        assert!(
            envelope["workspace_ordering"]
                .as_array()
                .is_some_and(|order| !order.is_empty()),
            "the orderings stay for a caller that is not confined: {result}"
        );
    }
}

fn child_row(id: &str, parent: &str) -> Instance {
    let mut inst = structured_session(id);
    inst.parent_session_id = Some(parent.to_string());
    inst
}

/// Rows for the access tests: `mcp-a` is the caller, a child of `mcp-boss`.
fn access_fleet(level: aoe_daemon_client::McpAccess) -> Vec<Instance> {
    let mut caller = child_row("mcp-a", "mcp-boss");
    caller.mcp_access = level;
    let mut elsewhere = structured_session("mcp-elsewhere");
    elsewhere.source_profile = "other".into();
    let mut gone = child_row("mcp-gone", "mcp-boss");
    gone.trash();
    vec![
        structured_session("mcp-boss"),
        caller,
        child_row("mcp-sibling", "mcp-boss"),
        child_row("mcp-child", "mcp-a"),
        child_row("mcp-grandchild", "mcp-child"),
        structured_session("mcp-stranger"),
        elsewhere,
        gone,
    ]
}

async fn access_app(
    rows: Vec<Instance>,
) -> (
    axum::Router,
    std::sync::Arc<crate::server::AppState>,
    std::sync::Arc<crate::server::session_credential::McpSessionSecret>,
) {
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let (other, default): (Vec<_>, Vec<_>) = rows
        .iter()
        .cloned()
        .partition(|i| i.source_profile == "other");
    test_support::seed_instances_on_disk_for_test("default", default);
    test_support::seed_instances_on_disk_for_test("other", other);
    let (state, secret) = mcp_session_secret_state_configured(rows, Some(TOKEN), |_| {});
    test_support::refresh_canonical_metadata_for_test(&state).await;
    (
        test_support::build_router_for_test(state.clone()),
        state,
        secret,
    )
}

async fn scoped_call_as(
    app: &axum::Router,
    secret: &crate::server::session_credential::McpSessionSecret,
    caller: &str,
    name: &str,
    arguments: Value,
) -> Value {
    let bearer = secret.scoped_mcp_credential_for(caller);
    let (status, message) = rpc_with_headers(
        app,
        Some(&bearer),
        &[("x-aoe-session", caller)],
        tools_call(1, name, arguments),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}");
    message.unwrap()["result"].clone()
}

/// Each `mcp.access` level reaches what it names through `send`, `read_output`, the approval
/// tools and `list_sessions`, and the sandbox caps it at `tree`.
#[tokio::test]
#[serial_test::serial]
async fn scoped_access_levels_reach_what_they_name() {
    use aoe_daemon_client::McpAccess::{Full, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let targets = [
        "mcp-a",
        "mcp-child",
        "mcp-grandchild",
        "mcp-sibling",
        "mcp-boss",
        "mcp-stranger",
        "mcp-elsewhere",
        "mcp-gone",
        "mcp-missing",
    ];
    // (level, ids the caller reaches)
    let reached: [(_, &[&str]); 3] = [
        (
            Tree,
            &["mcp-a", "mcp-child", "mcp-grandchild", "mcp-sibling"],
        ),
        (
            Profile,
            &[
                "mcp-a",
                "mcp-child",
                "mcp-grandchild",
                "mcp-sibling",
                "mcp-boss",
                "mcp-stranger",
            ],
        ),
        (
            Full,
            &[
                "mcp-a",
                "mcp-child",
                "mcp-grandchild",
                "mcp-sibling",
                "mcp-boss",
                "mcp-stranger",
                "mcp-elsewhere",
                "mcp-gone",
            ],
        ),
    ];
    for (level, expected) in reached {
        let (app, state, secret) = access_app(access_fleet(level)).await;
        let _cmds = state
            .acp_supervisor
            .test_insert_worker_cmd_recording("mcp-sibling")
            .await;
        let who = scoped_call_as(&app, &secret, "mcp-a", "whoami", json!({})).await;
        assert_eq!(
            structured_content("whoami", &who)["mcp_access"],
            level.as_str()
        );
        for target in targets {
            for tool in ["read_output", "send"] {
                let arguments = if tool == "send" {
                    json!({"session_id": target, "message": "hi"})
                } else {
                    json!({"session_id": target})
                };
                let result = scoped_call_as(&app, &secret, "mcp-a", tool, arguments).await;
                let refused = error_code(&result) == Some("out_of_scope");
                assert_eq!(
                    !refused,
                    expected.contains(&target),
                    "{level:?} {tool} {target}: {result}"
                );
                if tool == "read_output" && expected.contains(&target) {
                    assert_ne!(
                        result["isError"],
                        json!(true),
                        "{level:?} reads {target}: {result}"
                    );
                }
            }
        }
        // Approvals go down the tree at `tree`, across the profile above it, never to self.
        for target in targets {
            let result = scoped_call_as(
                &app,
                &secret,
                "mcp-a",
                "list_approvals",
                json!({"session_id": target}),
            )
            .await;
            let allowed = match level {
                Tree => ["mcp-child", "mcp-grandchild"].contains(&target),
                _ => expected.contains(&target) && !["mcp-a", "mcp-boss"].contains(&target),
            };
            assert_eq!(
                error_code(&result) != Some("out_of_scope"),
                allowed,
                "{level:?} list_approvals {target}: {result}"
            );
        }
        let listed = scoped_call_as(&app, &secret, "mcp-a", "list_sessions", json!({})).await;
        let ids: Vec<&str> = listed["structuredContent"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        match level {
            Tree => {
                let mut ids = ids.clone();
                ids.sort_unstable();
                assert_eq!(
                    ids,
                    ["mcp-a", "mcp-child", "mcp-grandchild", "mcp-sibling"],
                    "{ids:?}"
                )
            }
            Profile => {
                assert!(
                    ids.contains(&"mcp-stranger") && !ids.contains(&"mcp-elsewhere"),
                    "{ids:?}"
                )
            }
            _ => assert!(ids.contains(&"mcp-elsewhere"), "{ids:?}"),
        }
    }

    let mut boxed = access_fleet(Full);
    boxed
        .iter_mut()
        .find(|i| i.id == "mcp-a")
        .unwrap()
        .sandbox_info = Some(
        serde_json::from_value(json!({"enabled": true, "image": "img", "container_name": "boxed"}))
            .unwrap(),
    );
    let (app, _state, secret) = access_app(boxed).await;
    for (target, reachable) in [
        ("mcp-child", true),
        ("mcp-sibling", false),
        ("mcp-boss", false),
    ] {
        let result = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "read_output",
            json!({"session_id": target}),
        )
        .await;
        assert_eq!(
            error_code(&result) != Some("out_of_scope"),
            reachable,
            "sandboxed {target}: {result}"
        );
    }
}

/// `list_sessions` returns only rows the caller's level reaches, whatever filters it asks for:
/// not a sibling's children at `tree`, and not trashed or other-profile rows at `profile`.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_returns_only_rows_the_caller_reaches() {
    use aoe_daemon_client::McpAccess::{Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let listed = |result: &Value| -> Vec<String> {
        let mut ids: Vec<String> = structured_content("list_sessions", result)["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    for (level, arguments, expected) in [
        (
            Tree,
            json!({"children_of": "mcp-sibling"}),
            Vec::<&str>::new(),
        ),
        (Tree, json!({"children_of": "mcp-a"}), vec!["mcp-child"]),
        (
            Tree,
            json!({"children_of": "mcp-boss"}),
            vec!["mcp-a", "mcp-sibling"],
        ),
        (
            Tree,
            json!({}),
            vec!["mcp-a", "mcp-child", "mcp-grandchild", "mcp-sibling"],
        ),
        (
            Profile,
            json!({"state": "all"}),
            vec![
                "mcp-a",
                "mcp-boss",
                "mcp-child",
                "mcp-grandchild",
                "mcp-sibling",
                "mcp-sibling-child",
                "mcp-stranger",
            ],
        ),
    ] {
        let mut rows = access_fleet(level);
        rows.push(child_row("mcp-sibling-child", "mcp-sibling"));
        let (app, _state, secret) = access_app(rows).await;
        let result =
            scoped_call_as(&app, &secret, "mcp-a", "list_sessions", arguments.clone()).await;
        assert_ne!(
            result["isError"],
            json!(true),
            "{level:?} {arguments}: {result}"
        );
        assert_eq!(listed(&result), expected, "{level:?} {arguments}");
    }
}

/// `set_mcp_access` reaches only sessions the caller's level reaches and sets no level wider
/// than the caller's own; `inherit` is for the plain credential alone.
#[tokio::test]
#[serial_test::serial]
async fn set_mcp_access_stays_inside_the_callers_reach_and_level() {
    use aoe_daemon_client::McpAccess::{Full, Inherit, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let stored = |state: &crate::server::AppState, id: &str| {
        let instances = state.instances.try_read().unwrap();
        instances.iter().find(|i| i.id == id).unwrap().mcp_access
    };
    // (caller level, target, requested level, allowed)
    let cases = [
        (Tree, "mcp-sibling", Tree, true),
        (Tree, "mcp-child", Tree, true),
        (Tree, "mcp-a", Tree, true),
        (Tree, "mcp-child", Profile, false),
        (Tree, "mcp-child", Inherit, false),
        (Tree, "mcp-stranger", Tree, false),
        (Tree, "mcp-boss", Tree, false),
        (Profile, "mcp-stranger", Profile, true),
        (Profile, "mcp-stranger", Full, false),
        (Profile, "mcp-elsewhere", Tree, false),
        (Full, "mcp-elsewhere", Full, true),
        (Full, "mcp-missing", Tree, false),
    ];
    for (level, target, requested, allowed) in cases {
        let (app, state, secret) = access_app(access_fleet(level)).await;
        let result = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "set_mcp_access",
            json!({"session_id": target, "mcp_access": requested.as_str()}),
        )
        .await;
        let case = format!("{level:?} sets {target} to {requested:?}: {result}");
        assert_eq!(
            error_code(&result) != Some("out_of_scope"),
            allowed,
            "{case}"
        );
        if allowed {
            assert_ne!(result["isError"], json!(true), "{case}");
            assert_eq!(stored(&state, target), requested, "{case}");
        }
    }

    let (app, state, _secret) = access_app(access_fleet(Tree)).await;
    call(
        &app,
        "set_mcp_access",
        json!({"session_id": "mcp-child", "mcp_access": "full"}),
    )
    .await;
    assert_eq!(stored(&state, "mcp-child"), Full);
    call(
        &app,
        "set_mcp_access",
        json!({"session_id": "mcp-child", "mcp_access": "inherit"}),
    )
    .await;
    assert_eq!(stored(&state, "mcp-child"), Inherit);
}

/// A session under a sandboxed parent must be sandboxed too, or the host child would give the
/// sandboxed session a way to run code outside it.
#[tokio::test]
#[serial_test::serial]
async fn a_host_session_cannot_be_created_under_a_sandboxed_parent() {
    use aoe_daemon_client::McpAccess::Profile;
    let _guard = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    let project = tempfile::tempdir().unwrap();
    let mut rows = access_fleet(Profile);
    rows.iter_mut()
        .find(|i| i.id == "mcp-child")
        .unwrap()
        .sandbox_info = Some(
        serde_json::from_value(json!({"enabled": true, "image": "img", "container_name": "boxed"}))
            .unwrap(),
    );
    let (app, state, secret) = access_app(rows).await;
    let before = state.instances.read().await.len();
    for parent in ["mcp-child", "mcp-stranger"] {
        let result = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "create_session",
            json!({
                "path": project.path(), "tool": "claude", "view": "structured", "title": "host",
                "profile": "default", "parent_session_id": parent,
            }),
        )
        .await;
        assert_eq!(
            error_code(&result) == Some("parent_sandboxed"),
            parent == "mcp-child",
            "{parent}: {result}"
        );
    }
    let after = state.instances.read().await.len();
    assert_eq!(after, before + 1, "only the host parent took a child");
}

/// An omitted `sandbox` follows the project, then the configured default; a given one wins. A
/// sandboxed choice reaches the container runtime; the sandboxed parent refuses a host one.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn create_session_without_a_sandbox_choice_follows_the_project_then_the_default() {
    let home = crate::session::test_support::isolate_app_dir();
    let (_runtime, calls) = crate::session::test_support::probing_container_runtime(home.path());
    let runtime_calls = || std::fs::read_to_string(&calls).map_or(0, |log| log.lines().count());
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    let repo = tempfile::tempdir().unwrap();
    let scope = crate::session::ProjectScope::Global;
    let project = crate::session::Project::new("repo", repo.path().to_string_lossy(), scope);
    crate::session::projects::add("default", scope, project, false).unwrap();
    let mut parent = structured_session("mcp-boxed");
    parent.sandbox_info = Some(
        serde_json::from_value(json!({"enabled": true, "image": "img", "container_name": "boxed"}))
            .unwrap(),
    );
    let (app, _state) = seeded_app(vec![parent], false).await;

    // (project setting, configured default, requested, sandboxed)
    for (project, default, requested, sandboxed) in [
        (Some(true), false, None, true),
        (Some(false), true, None, false),
        (None, true, None, true),
        (Some(true), true, Some(false), false),
    ] {
        crate::session::update_config(|c| c.sandbox.enabled_by_default = default).unwrap();
        crate::session::projects::update_overrides("default", scope, "repo", |overrides| {
            overrides.sandbox_enabled = project
        })
        .unwrap();
        let mut arguments = json!({
            "path": repo.path(), "tool": "claude", "view": "structured",
            "profile": "default", "parent_session_id": "mcp-boxed",
        });
        if let Some(requested) = requested {
            arguments["sandbox"] = json!(requested);
        }
        let before = runtime_calls();
        let result = call_result(&app, "create_session", arguments).await;
        let refused = error_code(&result) == Some("parent_sandboxed");
        assert_eq!(
            (refused, runtime_calls() > before),
            (!sandboxed, sandboxed),
            "project {project:?}, default {default}, requested {requested:?}: {result}"
        );
    }
}

/// The admission check a queued create asks reads the committed level and the caller's row: a
/// caller covers its own level and below, never above it, and nothing once it is trashed.
#[tokio::test]
#[serial_test::serial]
async fn may_create_at_follows_the_callers_committed_level_and_row() {
    use aoe_daemon_client::McpAccess::{Full, Inherit, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let (_app, state, _secret) = access_app(access_fleet(Tree)).await;
    let server = super::McpServer::new(state.clone());
    let admits = |caller: &'static str, level, parent: Option<&'static str>| {
        let server = &server;
        async move { server.may_create_at(caller, level, parent).await }
    };
    let own = Some("mcp-a");
    assert!(admits("mcp-a", Tree, own).await);
    assert!(admits("mcp-a", Tree, Some("mcp-child")).await);
    for parent in [Some("mcp-stranger"), Some("mcp-sibling"), None] {
        assert!(!admits("mcp-a", Tree, parent).await, "{parent:?}");
    }
    assert!(!admits("mcp-a", Profile, own).await);
    assert!(!admits("mcp-a", Full, own).await);

    {
        let mut rows = state.instances.write().await;
        rows.iter_mut()
            .find(|i| i.id == "mcp-a")
            .unwrap()
            .mcp_access = Full;
    }
    assert!(admits("mcp-a", Full, Some("mcp-stranger")).await);
    assert!(admits("mcp-a", Inherit, own).await);

    {
        let mut rows = state.instances.write().await;
        rows.iter_mut().find(|i| i.id == "mcp-a").unwrap().trash();
    }
    assert!(!admits("mcp-a", Tree, own).await);
    assert!(!admits("mcp-missing", Tree, own).await);
}

/// A scoped caller whose level cannot be resolved (an unreadable project registry) gets no tools
/// beyond `whoami`, whatever level it holds, instead of a broader or default one.
#[tokio::test]
#[serial_test::serial]
async fn an_unresolvable_level_leaves_a_scoped_caller_nothing_but_whoami() {
    use aoe_daemon_client::McpAccess::Full;
    let _guard = crate::session::test_support::isolate_app_dir();
    let (app, _state, secret) = access_app(access_fleet(Full)).await;
    let read = || {
        scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "read_output",
            json!({"session_id": "mcp-stranger"}),
        )
    };
    assert_ne!(error_code(&read().await), Some("out_of_scope"));

    std::fs::write(
        crate::session::get_app_dir().unwrap().join("projects.json"),
        "{ not json",
    )
    .unwrap();
    assert_eq!(error_code(&read().await), Some("out_of_scope"));
    let listed = scoped_call_as(&app, &secret, "mcp-a", "list_sessions", json!({})).await;
    assert_eq!(error_code(&listed), Some("out_of_scope"), "{listed}");
    let who = scoped_call_as(&app, &secret, "mcp-a", "whoami", json!({})).await;
    assert_ne!(who["isError"], json!(true), "{who}");
}

/// A login session reaches `/mcp` as a plain caller, so setting a level there needs the same
/// recent passphrase as the HTTP routes: both `set_mcp_access` and a `create_session` that
/// carries a level.
#[tokio::test]
#[serial_test::serial]
async fn a_login_session_needs_elevation_to_set_a_level_over_mcp() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let rows = vec![structured_session("mcp-target")];
    test_support::seed_instances_on_disk_for_test("default", rows.clone());
    let login = std::sync::Arc::new(crate::server::login::LoginManager::new(Some("passphrase")));
    let binding = [0xAB; 32];
    let browser = login
        .create_session(&binding, "203.0.113.7", "test-agent")
        .await;
    let (state, _secret) = mcp_session_secret_state_configured(rows, Some(TOKEN), |state| {
        state.login_manager = login.clone();
    });
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = test_support::build_router_for_test(state.clone());

    let browser_call =
        |name: &'static str, arguments: Value| {
            let app = app.clone();
            let browser = browser.clone();
            async move {
                let mut call = tools_call(1, name, arguments);
                call["params"]["_meta"] = protocol_meta();
                let mut req = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("cookie", format!("aoe_session={browser}"))
                    .header("x-aoe-device-binding", URL_SAFE_NO_PAD.encode(binding))
                    .header("MCP-Protocol-Version", "2026-07-28")
                    .header("Mcp-Method", "tools/call")
                    .header("Mcp-Name", name)
                    .body(axum::body::Body::from(call.to_string()))
                    .unwrap();
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    std::net::SocketAddr::from(([203, 0, 113, 7], 5555)),
                ));
                let resp = app.oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{name}");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let message: Value = serde_json::from_slice(&bytes).unwrap();
                message["result"].clone()
            }
        };
    let stored = || {
        let instances = state.instances.try_read().unwrap();
        instances
            .iter()
            .find(|i| i.id == "mcp-target")
            .unwrap()
            .mcp_access
    };

    let set = json!({"session_id": "mcp-target", "mcp_access": "full"});
    let refused = browser_call("set_mcp_access", set.clone()).await;
    assert_eq!(
        error_code(&refused),
        Some("elevation_required"),
        "{refused}"
    );
    let create = json!({"path": "/tmp", "tool": "claude", "mcp_access": "full"});
    let refused = browser_call("create_session", create).await;
    assert_eq!(
        error_code(&refused),
        Some("elevation_required"),
        "{refused}"
    );
    assert_eq!(stored(), aoe_daemon_client::McpAccess::Inherit);

    assert!(login.elevate_session(&browser).await);
    let allowed = browser_call("set_mcp_access", set).await;
    assert_ne!(allowed["isError"], json!(true), "{allowed}");
    assert_eq!(stored(), aoe_daemon_client::McpAccess::Full);
}

/// A session never answers its own approvals, with a scoped credential at any level or with the
/// plain session credential.
#[tokio::test]
#[serial_test::serial]
async fn a_session_never_lists_or_answers_its_own_approvals() {
    use aoe_daemon_client::McpAccess::{Full, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    for level in [Tree, Profile, Full] {
        let (app, _state, secret) = access_app(access_fleet(level)).await;
        for (tool, arguments) in [
            ("list_approvals", json!({"session_id": "mcp-a"})),
            (
                "approve",
                json!({"session_id": "mcp-a", "nonce": "n", "decision": "allow"}),
            ),
        ] {
            let result = scoped_call_as(&app, &secret, "mcp-a", tool, arguments.clone()).await;
            assert_eq!(
                error_code(&result),
                Some("out_of_scope"),
                "{level:?} {tool}"
            );
            let plain = rpc_as(&app, &secret, "mcp-a", tools_call(1, tool, arguments)).await;
            assert_eq!(
                error_code(&plain),
                Some("out_of_scope"),
                "plain {level:?} {tool}"
            );
        }
        let ancestor = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "list_approvals",
            json!({"session_id": "mcp-boss"}),
        )
        .await;
        assert_eq!(
            error_code(&ancestor),
            Some("out_of_scope"),
            "{level:?} an ancestor's approvals"
        );
    }
}

/// `create_session` parents on the caller, takes a parent inside the level's reach, defaults the
/// new session's level to the caller's own, and never lets it exceed that.
#[tokio::test]
#[serial_test::serial]
async fn create_session_keeps_the_new_level_at_or_below_the_callers() {
    use aoe_daemon_client::McpAccess::{Full, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    let project = tempfile::tempdir().unwrap();
    let create = |extra: Value| {
        let mut arguments = json!({
            "path": project.path(), "tool": "claude", "view": "structured", "title": "new", "profile": "default",
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        arguments
    };
    // (caller level, extra arguments, refused, expected stored level, expected parent)
    let cases = [
        (Tree, json!({}), false, Tree, "mcp-a"),
        (Tree, json!({"mcp_access": "tree"}), false, Tree, "mcp-a"),
        (Tree, json!({"mcp_access": "profile"}), true, Tree, ""),
        (Tree, json!({"mcp_access": "full"}), true, Tree, ""),
        (Tree, json!({"mcp_access": "inherit"}), true, Tree, ""),
        (
            Tree,
            json!({"parent_session_id": "mcp-grandchild"}),
            false,
            Tree,
            "mcp-grandchild",
        ),
        (
            Tree,
            json!({"parent_session_id": "mcp-sibling"}),
            true,
            Tree,
            "",
        ),
        (Profile, json!({}), false, Profile, "mcp-a"),
        (Profile, json!({"mcp_access": "tree"}), false, Tree, "mcp-a"),
        (Profile, json!({"mcp_access": "full"}), true, Tree, ""),
        (
            Profile,
            json!({"parent_session_id": "mcp-stranger"}),
            false,
            Profile,
            "mcp-stranger",
        ),
        (Full, json!({}), false, Full, "mcp-a"),
        (
            Full,
            json!({"mcp_access": "profile"}),
            false,
            Profile,
            "mcp-a",
        ),
        (Full, json!({"mcp_access": "full"}), false, Full, "mcp-a"),
    ];
    for (level, extra, refused, stored, parent) in cases {
        let (app, state, secret) = access_app(access_fleet(level)).await;
        let result = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "create_session",
            create(extra.clone()),
        )
        .await;
        if refused {
            assert_eq!(
                error_code(&result),
                Some("out_of_scope"),
                "{level:?} {extra}: {result}"
            );
            continue;
        }
        assert_ne!(
            result["isError"],
            json!(true),
            "{level:?} {extra}: {result}"
        );
        let id = result["structuredContent"]["session"]["id"]
            .as_str()
            .unwrap();
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.mcp_access, stored, "{level:?} {extra}");
        assert_eq!(
            row.parent_session_id.as_deref(),
            Some(parent),
            "{level:?} {extra}"
        );
    }
}

/// The level resolves session, then project, then profile, then global, per request.
#[tokio::test]
#[serial_test::serial]
async fn the_level_resolves_through_project_profile_and_global_settings() {
    use aoe_daemon_client::McpAccess::{Full, Inherit, Profile, Tree};
    let _guard = crate::session::test_support::isolate_app_dir();
    let repo = tempfile::tempdir().unwrap();
    let mut rows = access_fleet(Inherit);
    rows.iter_mut()
        .find(|i| i.id == "mcp-a")
        .unwrap()
        .project_path = repo.path().to_string_lossy().into_owned();
    let (app, state, secret) = access_app(rows).await;
    let reaches_stranger = || async {
        let result = scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "read_output",
            json!({"session_id": "mcp-stranger"}),
        )
        .await;
        error_code(&result) != Some("out_of_scope")
    };
    assert!(!reaches_stranger().await, "the global default is tree");

    crate::session::config::update_config(|config| config.mcp.access = Profile).unwrap();
    assert!(reaches_stranger().await, "global profile");

    crate::session::config::update_config(|config| config.mcp.access = Tree).unwrap();
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "repo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            mcp_access: Full,
            ..Default::default()
        }),
        false,
    )
    .unwrap();
    assert!(
        reaches_stranger().await,
        "the project overrides global tree"
    );

    {
        let mut rows = state.instances.write().await;
        rows.iter_mut()
            .find(|i| i.id == "mcp-a")
            .unwrap()
            .mcp_access = Tree;
    }
    assert!(
        !reaches_stranger().await,
        "the session overrides its project"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_session_asks_for_a_link_or_a_wider_level_and_only_the_user_can_grant_it() {
    use aoe_daemon_client::{AccessRequestKind, McpAccess, ResolveAccessRequestBody};
    let _guard = crate::session::test_support::isolate_app_dir();
    let (app, state, secret) = access_app(access_fleet(McpAccess::Tree)).await;
    let call = |tool: &'static str, args: Value| {
        let (app, secret) = (app.clone(), secret.clone());
        async move { scoped_call_as(&app, &secret, "mcp-a", tool, args).await }
    };
    struct Asked(tokio::task::JoinHandle<Value>);
    impl Asked {
        async fn settled(self) -> Value {
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), self.0)
                .await
                .expect("the waiting call returns once answered")
                .unwrap();
            assert_eq!(error_code(&result), None, "{result}");
            result["structuredContent"].clone()
        }
    }
    let ask = |tool: &'static str, args: Value| {
        let (app, secret, state) = (app.clone(), secret.clone(), state.clone());
        async move {
            let before = state.access_requests.get("mcp-a").map_or(0, |r| r.id);
            let handle =
                tokio::spawn(
                    async move { scoped_call_as(&app, &secret, "mcp-a", tool, args).await },
                );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !handle.is_finished()
                && state.access_requests.get("mcp-a").map_or(0, |r| r.id) == before
            {
                assert!(std::time::Instant::now() < deadline, "{tool} never asked");
                tokio::task::yield_now().await;
            }
            Asked(handle)
        }
    };
    let answer = |accept: bool, level: Option<McpAccess>| {
        let state = state.clone();
        async move {
            let request_id = state.access_requests.get("mcp-a").map_or(0, |r| r.id);
            crate::server::api::sessions::answer_access_request(
                &state,
                "mcp-a",
                ResolveAccessRequestBody {
                    request_id,
                    accept,
                    level,
                },
            )
            .await
        }
    };
    let links = |id: &'static str| {
        let state = state.clone();
        async move {
            state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == id)
                .unwrap()
                .mcp_links
                .clone()
        }
    };
    let stranger = json!({"session_id": "mcp-stranger", "message": "hi"});

    let refused = call("send", stranger.clone()).await;
    assert_eq!(error_code(&refused), Some("out_of_scope"), "{refused}");

    for (peer, code) in [
        ("mcp-elsewhere", "not_found"),
        ("mcp-gone", "not_found"),
        ("mcp-a", "invalid_request"),
    ] {
        let result = call("request_link", json!({"session_id": peer, "reason": "r"})).await;
        assert_eq!(error_code(&result), Some(code), "{peer}: {result}");
    }
    let blank = call(
        "request_link",
        json!({"session_id": "mcp-stranger", "reason": " "}),
    )
    .await;
    assert_eq!(error_code(&blank), Some("validation_failed"), "{blank}");
    assert!(state.access_requests.get("mcp-a").is_none());

    let asked = ask(
        "request_link",
        json!({"session_id": "mcp-stranger", "reason": "shared deploy"}),
    )
    .await;
    assert!(!asked.0.is_finished(), "the call waits for the user");
    let still = call("send", stranger.clone()).await;
    assert_eq!(
        error_code(&still),
        Some("out_of_scope"),
        "asking grants nothing: {still}"
    );

    assert!(answer(false, None).await.is_ok());
    assert_eq!(asked.settled().await["status"], "denied");
    assert!(state.access_requests.get("mcp-a").is_none());
    assert!(links("mcp-a").await.is_empty());
    assert!(answer(true, None).await.is_err(), "nothing is pending");

    let replaced = ask(
        "request_link",
        json!({"session_id": "mcp-stranger", "reason": "shared deploy"}),
    )
    .await;
    let shown = state.access_requests.get("mcp-a").unwrap();
    let swapper = ask(
        "request_access",
        json!({"mcp_access": "full", "reason": "swapped after the user looked"}),
    )
    .await;
    assert_eq!(replaced.settled().await["status"], "cancelled");
    let stale = crate::server::api::sessions::answer_access_request(
        &state,
        "mcp-a",
        ResolveAccessRequestBody {
            request_id: shown.id,
            accept: true,
            level: None,
        },
    )
    .await;
    assert!(stale.is_err(), "an answer to a replaced request is refused");
    assert!(links("mcp-a").await.is_empty());
    assert_ne!(state.access_requests.get("mcp-a").unwrap().id, shown.id);
    let linking = ask(
        "request_link",
        json!({"session_id": "mcp-stranger", "reason": "shared deploy"}),
    )
    .await;
    assert_eq!(swapper.settled().await["status"], "cancelled");
    assert!(answer(true, None).await.is_ok());
    assert_eq!(linking.settled().await["status"], "accepted");
    assert_eq!(links("mcp-a").await, ["mcp-stranger"]);
    assert_eq!(links("mcp-stranger").await, ["mcp-a"]);
    let reached = call("send", stranger.clone()).await;
    assert_ne!(error_code(&reached), Some("out_of_scope"), "{reached}");
    let outsider = call(
        "send",
        json!({"session_id": "mcp-elsewhere", "message": "hi"}),
    )
    .await;
    assert_eq!(error_code(&outsider), Some("out_of_scope"), "{outsider}");
    let back = scoped_call_as(
        &app,
        &secret,
        "mcp-stranger",
        "send",
        json!({"session_id": "mcp-a", "message": "hi"}),
    )
    .await;
    assert_ne!(error_code(&back), Some("out_of_scope"), "{back}");
    let relevel = call(
        "set_mcp_access",
        json!({"session_id": "mcp-stranger", "mcp_access": "tree"}),
    )
    .await;
    assert_eq!(
        error_code(&relevel),
        Some("out_of_scope"),
        "a link carries messages, not the other's level: {relevel}"
    );
    let pending = ask(
        "find_session",
        json!({"keywords": ["secret"], "reason": "r"}),
    )
    .await;
    let listed = scoped_call_as(&app, &secret, "mcp-stranger", "list_sessions", json!({})).await;
    let row = |id: &str| {
        listed["structuredContent"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} listed: {listed}"))
    };
    assert_eq!(row("mcp-stranger")["mcp_links"], json!(["mcp-a"]));
    let peer = row("mcp-a");
    assert!(
        peer["access_request"].is_null() && peer["mcp_links"].is_null(),
        "a peer's pending request and links stay hidden: {peer}"
    );
    assert!(answer(false, None).await.is_ok());
    assert_eq!(pending.settled().await["status"], "denied");

    let removed = crate::server::api::sessions::remove_session_link(
        axum::extract::State(state.clone()),
        axum::extract::Path(("mcp-stranger".to_string(), "mcp-a".to_string())),
    )
    .await;
    assert_eq!(
        axum::response::IntoResponse::into_response(removed).status(),
        axum::http::StatusCode::OK
    );
    assert!(links("mcp-a").await.is_empty());
    assert!(links("mcp-stranger").await.is_empty());
    let cut = call("send", stranger).await;
    assert_eq!(error_code(&cut), Some("out_of_scope"), "{cut}");

    let parent_of = |id: &'static str| {
        let state = state.clone();
        async move {
            state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == id)
                .unwrap()
                .parent_session_id
                .clone()
        }
    };
    let adopt_ask = json!({"session_id": "mcp-stranger", "reason": "started by hand"});
    let blank = call(
        "request_adopt",
        json!({"session_id": "mcp-stranger", "reason": " "}),
    )
    .await;
    assert_eq!(error_code(&blank), Some("validation_failed"), "{blank}");
    let missing = call(
        "request_adopt",
        json!({"session_id": "mcp-gone", "reason": "r"}),
    )
    .await;
    assert_eq!(error_code(&missing), Some("not_found"), "{missing}");
    let asked = ask("request_adopt", adopt_ask.clone()).await;
    assert_eq!(
        parent_of("mcp-stranger").await,
        None,
        "asking adopts nothing"
    );
    assert!(matches!(
        state.access_requests.get("mcp-a").unwrap().request,
        AccessRequestKind::Adopt { ref child } if child == "mcp-stranger"
    ));
    assert!(answer(false, None).await.is_ok());
    assert_eq!(asked.settled().await["status"], "denied");
    assert_eq!(parent_of("mcp-stranger").await, None);
    let adopting = ask("request_adopt", adopt_ask).await;
    assert!(answer(true, None).await.is_ok());
    assert_eq!(adopting.settled().await["status"], "accepted");
    assert_eq!(parent_of("mcp-stranger").await.as_deref(), Some("mcp-a"));
    let already = call(
        "request_adopt",
        json!({"session_id": "mcp-stranger", "reason": "again"}),
    )
    .await;
    assert_eq!(
        already["structuredContent"]["status"], "accepted",
        "an adoption that already holds needs no prompt: {already}"
    );

    let no_keywords = call("find_session", json!({"keywords": [" "], "reason": "r"})).await;
    assert_eq!(
        error_code(&no_keywords),
        Some("validation_failed"),
        "{no_keywords}"
    );
    let search = json!({"keywords": ["owner", "STRANGER"], "reason": "look for it"});
    let refused = ask("find_session", search.clone()).await;
    assert!(answer(false, None).await.is_ok());
    let refused = refused.settled().await;
    assert_eq!(refused["status"], "denied");
    assert!(
        refused.get("sessions").is_none(),
        "a refusal reveals nothing"
    );
    let searching = ask("find_session", search).await;
    assert!(answer(true, None).await.is_ok());
    let found = searching.settled().await;
    let ids: Vec<&str> = found["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["mcp-stranger"], "{found}");

    let covered = call(
        "request_access",
        json!({"mcp_access": "tree", "reason": "r"}),
    )
    .await;
    assert_eq!(error_code(&covered), Some("already_covered"), "{covered}");
    let inherit = call(
        "request_access",
        json!({"mcp_access": "inherit", "reason": "r"}),
    )
    .await;
    assert_ne!(error_code(&inherit), None, "{inherit}");

    let widening = ask(
        "request_access",
        json!({"mcp_access": "profile", "reason": "list the fleet"}),
    )
    .await;
    assert_eq!(
        state.access_requests.get("mcp-a").unwrap().request,
        AccessRequestKind::Escalate {
            level: McpAccess::Profile
        }
    );
    assert!(
        answer(true, Some(McpAccess::Full)).await.is_err(),
        "no more than was asked"
    );
    assert!(answer(true, Some(McpAccess::Inherit)).await.is_err());
    assert!(answer(true, Some(McpAccess::Tree)).await.is_ok());
    let granted = widening.settled().await;
    assert_eq!(
        (granted["status"].as_str(), granted["mcp_access"].as_str()),
        (Some("accepted"), Some("tree")),
        "the answer carries the lowered level"
    );
    let own = |state: &std::sync::Arc<crate::server::AppState>| {
        let state = state.clone();
        async move {
            state
                .instances
                .read()
                .await
                .iter()
                .find(|i| i.id == "mcp-a")
                .unwrap()
                .mcp_access
        }
    };
    assert_eq!(own(&state).await, McpAccess::Tree);
    let before = call("read_output", json!({"session_id": "mcp-boss"})).await;
    assert_eq!(error_code(&before), Some("out_of_scope"), "{before}");

    let again = ask(
        "request_access",
        json!({"mcp_access": "profile", "reason": "list the fleet"}),
    )
    .await;
    assert!(answer(true, None).await.is_ok());
    assert_eq!(again.settled().await["mcp_access"], "profile");
    assert_eq!(own(&state).await, McpAccess::Profile);
    let now_reached = call("read_output", json!({"session_id": "mcp-boss"})).await;
    assert_ne!(
        error_code(&now_reached),
        Some("out_of_scope"),
        "{now_reached}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_grant_that_committed_but_did_not_publish_settles_its_request_as_accepted() {
    use aoe_daemon_client::{McpAccess, ResolveAccessRequestBody};
    let _guard = crate::session::test_support::isolate_app_dir();
    let (app, state, secret) = access_app(access_fleet(McpAccess::Tree)).await;
    let asked = tokio::spawn(async move {
        scoped_call_as(
            &app,
            &secret,
            "mcp-a",
            "request_access",
            json!({"mcp_access": "profile", "reason": "list the fleet"}),
        )
        .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let request_id = loop {
        if let Some(request) = state.access_requests.get("mcp-a") {
            break request.id;
        }
        assert!(std::time::Instant::now() < deadline, "never asked");
        tokio::task::yield_now().await;
    };
    state
        .canonical_metadata
        .write()
        .await
        .profiles
        .retain(|profile| profile.name != "default");

    let refused = crate::server::api::sessions::answer_access_request(
        &state,
        "mcp-a",
        ResolveAccessRequestBody {
            request_id,
            accept: true,
            level: None,
        },
    )
    .await
    .expect_err("publication is unconfirmed");
    assert_eq!(
        refused.headers()["AoE-Error-Code"],
        crate::daemon::ApiErrorCode::OutcomeUnconfirmed.as_str()
    );
    assert!(state.access_requests.get("mcp-a").is_none());
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), asked)
        .await
        .expect("the waiting call returns")
        .unwrap();
    assert_eq!(
        result["structuredContent"]["status"], "accepted",
        "{result}"
    );
    assert_eq!(
        result["structuredContent"]["mcp_access"], "profile",
        "{result}"
    );
}
