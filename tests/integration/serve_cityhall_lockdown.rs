//! CityHall boundaries through the real router and an isolated AppState.
//! Blocked routes return the canonical CityHall body before handler effects.
//! Positive controls verify that allowlisted requests reach their handlers.

use agent_of_empires::server::test_support::{
    build_router_for_test, build_test_app_state_cityhall,
};
use agent_of_empires::session::{Instance, View};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use std::net::SocketAddr;
use tower::ServiceExt;

/// A structured session (the only kind CityHall creates), for seeding state.
fn structured_session(id: &str) -> Instance {
    let mut inst = Instance::new(id, "/tmp/aoe-cityhall-test");
    inst.id = id.to_string();
    inst.runtime = View::Structured;
    inst
}

/// A plain/terminal session (default view), standing in for one created by the
/// TUI or another client on the same daemon.
fn plain_session(id: &str) -> Instance {
    let mut inst = Instance::new(id, "/tmp/aoe-cityhall-test");
    inst.id = id.to_string();
    inst
}

fn loopback() -> SocketAddr {
    "127.0.0.1:5555".parse().unwrap()
}

fn request(method: Method, uri: &str, body: Body) -> Request<Body> {
    // An IP-literal Host clears the DNS-rebinding gate without an allowlist
    // entry (it cannot be rebound), so the request reaches the handler.
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback()));
    req
}

/// Send one request through the full router against a CityHall `AppState` and
/// assert it is refused with the canonical CityHall 403 (status + body), so a
/// coincidental 403 from the host gate or auth cannot mask a missing guard.
async fn assert_cityhall_blocked(method: Method, uri: &str, body: Body) {
    let state = build_test_app_state_cityhall(Vec::new());
    let app = build_router_for_test(state);
    let resp = app.oneshot(request(method, uri, body)).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "{uri} must be forbidden in CityHall mode"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("cityhall_mode"),
        "{uri} returned 403 but not the CityHall body (got: {text})"
    );
}

/// Every sensitive route the locked-down client hides in the UI must be closed
/// server-side. One test over a table: each row is a `(method, uri, body)` the
/// CityHall boundary must refuse with the canonical 403 body. Rows needing
/// distinct seeded state (the workspace-delete owner-vs-sibling discrimination,
/// the positive allow-list check) stay as their own tests below.
#[tokio::test]
#[serial_test::parallel]
async fn sensitive_routes_are_blocked() {
    let cases: &[(Method, &str, &str)] = &[
        // Git path probes: probe the filesystem.
        (Method::GET, "/api/git/branches?path=/tmp", ""),
        (Method::GET, "/api/git/worktrees?path=/tmp", ""),
        (Method::GET, "/api/git/is-repo?path=/tmp", ""),
        // Terminal pane content, and the Files pane reads (#3088): enumerating
        // the workspace tree and reading file contents are the same
        // code-inspection surface as the gated diff reads.
        (Method::GET, "/api/sessions/does-not-exist/output", ""),
        (Method::GET, "/api/sessions/x/file?path=Cargo.toml", ""),
        (Method::GET, "/api/sessions/x/file/raw?path=Cargo.toml", ""),
        (Method::GET, "/api/sessions/x/acp/files", ""),
        // Host + per-agent health. The per-agent rows are the plain/terminal
        // sessions this mode must not enumerate (the sampler selects the
        // non-structured instances), so the readout is closed outright rather
        // than filtered down to nothing.
        (Method::GET, "/api/system/health", ""),
        // ACP worker and agent lifecycle plus config: admin surfaces with no
        // composer equivalent.
        (Method::POST, "/api/sessions/x/acp/spawn", "{}"),
        (Method::POST, "/api/sessions/x/acp/restart", "{}"),
        (Method::DELETE, "/api/sessions/x/acp", ""),
        (
            Method::POST,
            "/api/sessions/x/acp/mode",
            r#"{"mode_id":"plan"}"#,
        ),
        // Project, MCP, and plugin admin. A plugin install runs arbitrary code
        // from a client-supplied source, so it must never be reachable.
        (Method::POST, "/api/projects", r#"{"path":"/tmp"}"#),
        (
            Method::POST,
            "/api/mcp/servers/x/keep",
            r#"{"agent":"claude"}"#,
        ),
        (
            Method::POST,
            "/api/mcp/servers/x/drop",
            r#"{"agent":"claude"}"#,
        ),
        (
            Method::POST,
            "/api/mcp/servers",
            r#"{"name":"x","transport":"stdio","command":"c"}"#,
        ),
        (
            Method::PUT,
            "/api/mcp/servers/x",
            r#"{"transport":"stdio","command":"c"}"#,
        ),
        (Method::DELETE, "/api/mcp/servers/x", ""),
        (
            Method::PUT,
            "/api/mcp/toggles/global",
            r#"{"key":"x","enabled":false}"#,
        ),
        (Method::POST, "/api/skills", r#"{"directory":"review"}"#),
        (
            Method::PUT,
            "/api/skills/review",
            r#"{"content":"---\nname: review\ndescription: d\n---\n"}"#,
        ),
        (Method::DELETE, "/api/skills/review", ""),
        (Method::POST, "/api/skills/claude-user/review/adopt", "{}"),
        (Method::POST, "/api/skills/sync", "{}"),
        (
            Method::POST,
            "/api/plugins/install",
            r#"{"source":"gh:owner/repo","expected_fingerprint":"x"}"#,
        ),
        (
            Method::POST,
            "/api/plugins/x/enabled",
            r#"{"enabled":true}"#,
        ),
        (Method::POST, "/api/suggestions/refresh", "{}"),
        (Method::POST, "/api/suggestions/checks/run", "{}"),
        (
            Method::POST,
            "/api/suggestions/fix",
            r#"{"provider_id":"x"}"#,
        ),
        (
            Method::POST,
            "/api/suggestions/dismiss",
            r#"{"provider_id":"x","id":"y"}"#,
        ),
        (
            Method::POST,
            "/api/suggestions/undismiss",
            r#"{"provider_id":"x","id":"y"}"#,
        ),
        (
            Method::PATCH,
            "/api/suggestions/sources",
            r#"{"provider_id":"x","criterion":"c","enabled":true}"#,
        ),
        (
            Method::PATCH,
            "/api/suggestions/prefs",
            r#"{"sidebar":true}"#,
        ),
        (
            Method::PUT,
            "/api/suggestions/presets",
            r#"{"provider_id":"x","criterion":"c","preset":{"agent":"claude","view":"structured","worktree":false,"sandbox":false,"yolo":false,"prompt":null}}"#,
        ),
        (
            Method::DELETE,
            "/api/suggestions/presets?provider_id=x&criterion=c",
            "",
        ),
        (
            Method::POST,
            "/api/suggestions/start",
            r#"{"provider_id":"x","id":"y"}"#,
        ),
        (
            Method::POST,
            "/api/suggestions/start-batch",
            r#"{"items":[{"provider_id":"x","id":"y"}]}"#,
        ),
        (
            Method::PUT,
            "/api/suggestions/mappings",
            r#"{"provider_id":"x","mapping_key":"k","projects":["/tmp/p"]}"#,
        ),
        (
            Method::DELETE,
            "/api/suggestions/mappings?provider_id=x&mapping_key=k",
            "",
        ),
        // Session lifecycle on a foreign or unknown target. With no structured
        // session seeded, an enumerated / crafted id resolves to a
        // non-structured-or-unknown target, so a pre-existing plain/terminal
        // session cannot be respawned (re-running its stored command_override)
        // or destroyed.
        (Method::POST, "/api/sessions/foreign/ensure", ""),
        (Method::POST, "/api/sessions/foreign/start", ""),
        (Method::POST, "/api/sessions/foreign/stop", ""),
        (Method::DELETE, "/api/sessions/foreign", "{}"),
        // Content search and the sandbox glob preview: reads that expose
        // conversation content and resolve caller-supplied host paths.
        (Method::GET, "/api/sessions/search?q=x", ""),
        (
            Method::GET,
            "/api/sandbox/volume-ignores-preview?path=/tmp",
            "",
        ),
        // G3: workspace-ordering is a PUT carrying only a read_only guard and no
        // per-handler CityHall check. The default-deny middleware must still
        // refuse it, proving the boundary is method- and prefix-uniform.
        (Method::PUT, "/api/workspace-ordering", "{}"),
        // The profile-settings PATCH stays open for the curated trash toggles,
        // but an uncurated leaf must be refused before it reaches the
        // merge/write.
        (
            Method::PATCH,
            "/api/profiles/default/settings",
            r#"{"session":{"yolo_mode":true}}"#,
        ),
        // Session-owned ACP surfaces a locked-down client must not reach for a
        // target it does not own: the transcript replay, the context primer,
        // and a persisted prompt attachment all read conversation content, and
        // the queue and the whole turn-control set write into it.
        (Method::GET, "/api/sessions/x/acp/replay", ""),
        (
            Method::GET,
            "/api/sessions/x/acp/context-primer?before_seq=0",
            "",
        ),
        (Method::GET, "/api/sessions/x/acp/attachments/att-1", ""),
        (Method::GET, "/api/sessions/x/artifacts/shot.png", ""),
        (Method::GET, "/api/sessions/x/queue", ""),
        (Method::POST, "/api/sessions/x/queue", r#"{"text":"hi"}"#),
        (
            Method::PATCH,
            "/api/sessions/x/queue",
            r#"{"remove_ids":["a"]}"#,
        ),
        (
            Method::PATCH,
            "/api/sessions/x/queue/p1",
            r#"{"text":"hi"}"#,
        ),
        (Method::DELETE, "/api/sessions/x/queue/p1", ""),
        (
            Method::POST,
            "/api/sessions/x/acp/prompt",
            r#"{"text":"hi"}"#,
        ),
        (
            Method::POST,
            "/api/sessions/x/acp/prompt/diff-comments",
            r#"{"assembled_markdown":"hi","comments":[]}"#,
        ),
        (Method::POST, "/api/sessions/x/acp/cancel", ""),
        (Method::POST, "/api/sessions/x/acp/force_end_turn", ""),
        (
            Method::POST,
            "/api/sessions/x/acp/approvals/n1",
            r#"{"decision":"allow_once"}"#,
        ),
        (
            Method::POST,
            "/api/sessions/x/acp/elicitations/n1",
            r#"{"answers":{}}"#,
        ),
        // Host-side admin reads: skills and MCP definitions are read out of the
        // agents' own config files under $HOME, and the plugin surface is the
        // installed third-party code (its manifests, icons, workers' UI state,
        // and job logs); the same host state the denied plugin mutations act on.
        (Method::GET, "/api/skills", ""),
        (Method::GET, "/api/skills/claude-user/review", ""),
        (Method::GET, "/api/mcp/servers?agent=claude", ""),
        (Method::GET, "/api/mcp/toggles", ""),
        (Method::GET, "/api/acp/launches", ""),
        (Method::GET, "/api/plugins", ""),
        (Method::GET, "/plugin-icons/x", ""),
        (Method::GET, "/api/plugins/commands", ""),
        (Method::GET, "/api/plugins/ui-state", ""),
        (Method::GET, "/api/plugins/updates", ""),
        (Method::GET, "/api/plugins/updates/cached", ""),
        (
            Method::POST,
            "/api/plugins/updates/dismiss",
            r#"{"updates":[]}"#,
        ),
        (Method::GET, "/api/plugins/discover", ""),
        (Method::GET, "/api/plugins/details?source=gh%3Ao%2Fr", ""),
        (Method::GET, "/api/plugins/jobs/job-1", ""),
        (Method::GET, "/api/plugins/x/update/preview", ""),
        // Import discovery exposes native session titles and paths for every agent.
        (Method::GET, "/api/importable-sessions?agent=claude", ""),
        (Method::GET, "/api/importable-sessions?agent=codex", ""),
    ];
    for (method, uri, body) in cases {
        assert_cityhall_blocked(method.clone(), uri, Body::from(*body)).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn acp_metadata_is_limited_to_structured_targets_in_cityhall() {
    use agent_of_empires::server::test_support::{build_test_app_state, RuntimeEnvGuard};

    let mut env = RuntimeEnvGuard::read_lock();
    let home = tempfile::tempdir().unwrap();
    env.bind(home.path());
    for cityhall in [true, false] {
        let session = |id, view| {
            let mut row = Instance::new(id, home.path().to_str().unwrap());
            row.id = id.to_string();
            row.runtime = view;
            row
        };
        let rows = vec![
            session("own", View::Structured),
            session("foreign", View::Terminal),
        ];
        let app = if cityhall {
            build_router_for_test(build_test_app_state_cityhall(rows))
        } else {
            build_router_for_test(build_test_app_state(rows))
        };
        for route in ["acp/install-info", "acp-default-model"] {
            for id in ["own", "foreign", "missing"] {
                let expected = match (cityhall, id) {
                    (true, "foreign" | "missing") => StatusCode::FORBIDDEN,
                    (false, "missing") => StatusCode::NOT_FOUND,
                    _ => StatusCode::OK,
                };
                let uri = format!("/api/sessions/{id}/{route}");
                let response = app
                    .clone()
                    .oneshot(request(Method::GET, &uri, Body::empty()))
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected, "cityhall={cityhall} {uri}");
                if expected == StatusCode::FORBIDDEN {
                    assert_eq!(response.headers()["aoe-error-code"], "cityhall_mode");
                    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"],
                        "cityhall_mode"
                    );
                }
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn summary_counts_only_live_structured_sessions_in_cityhall() {
    use agent_of_empires::server::test_support::{
        build_test_app_state_with_policy_configured, RuntimeEnvGuard,
    };
    use agent_of_empires::time::Timestamp;

    let mut env = RuntimeEnvGuard::read_lock();
    let home = tempfile::tempdir().unwrap();
    env.bind(home.path());
    let accessed = Timestamp::parse_rfc3339("2026-12-30T10:00:00Z").unwrap();
    let mut own = structured_session("own");
    own.last_accessed_at = Some(accessed);
    let mut archived = structured_session("archived");
    archived.archived_at = Some(accessed);
    let mut trashed = structured_session("trashed");
    trashed.trashed_at = Some(accessed);
    let state = build_test_app_state_with_policy_configured(
        vec![own, plain_session("foreign"), archived, trashed],
        Vec::new(),
        Vec::new(),
        Some("summary-token".into()),
        |state| state.cityhall_mode = true,
    );
    let app = build_router_for_test(state);
    let uri = "/api/sessions/summary";
    let denied = app
        .clone()
        .oneshot(request(Method::GET, uri, Body::empty()))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let mut req = request(Method::GET, uri, Body::empty());
    req.headers_mut()
        .insert("authorization", "Bearer summary-token".parse().unwrap());
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        summary["statuses"]
            .as_object()
            .unwrap()
            .values()
            .map(|n| n.as_u64().unwrap())
            .sum::<u64>(),
        1
    );
    assert_eq!(summary["pending_approvals"], 0);
    assert_eq!(summary["last_activity"], accessed.to_rfc3339());
    assert!(summary["last_error"].is_null());
    assert_eq!(summary["incomplete"], false);
}

#[tokio::test]
async fn creation_cancellation_is_limited_to_structured_targets() {
    let state =
        build_test_app_state_cityhall(vec![structured_session("own"), plain_session("foreign")]);
    let app = build_router_for_test(state);
    for (id, status, code) in [
        ("own", StatusCode::CONFLICT, "creation_not_pending"),
        ("foreign", StatusCode::FORBIDDEN, "cityhall_mode"),
        ("missing", StatusCode::FORBIDDEN, "cityhall_mode"),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                Method::POST,
                &format!("/api/sessions/{id}/creation/cancel"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{id}");
        assert_eq!(response.headers()["aoe-error-code"], code, "{id}");
    }
}

// F1: delete_workspace tears down EVERY id, so a workspace whose owner is a
// legit structured session but whose sibling is a foreign plain session must be
// refused. Seeding a real structured owner + plain sibling locks the
// owner-vs-sibling discrimination: an owner-only gate would let this through
// (the owner is structured), so this test fails on a revert to `first()`.
#[tokio::test]
#[serial_test::parallel]
async fn delete_workspace_with_structured_owner_and_foreign_sibling_is_blocked() {
    let state =
        build_test_app_state_cityhall(vec![structured_session("own"), plain_session("foreign")]);
    let app = build_router_for_test(state);
    let resp = app
        .oneshot(request(
            Method::DELETE,
            "/api/workspaces",
            Body::from(r#"{"session_ids":["own","foreign"]}"#),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&bytes).contains("cityhall_mode"),
        "a foreign plain sibling must trip the CityHall gate"
    );
}

// paste_image stays allowlisted for the CityHall composer, but only against a
// structured target: a plain/terminal session's worktree is foreign state a
// locked-down client must not write into.
#[tokio::test]
#[serial_test::parallel]
async fn paste_image_against_plain_session_is_blocked() {
    let state = build_test_app_state_cityhall(vec![plain_session("foreign")]);
    let app = build_router_for_test(state);
    let resp = app
        .oneshot(request(
            Method::POST,
            "/api/sessions/foreign/paste-image",
            Body::from(r#"{"mime_type":"image/png","data":"aGk="}"#),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("cityhall_mode"));
}

/// A real WebSocket handshake, so the `WebSocketUpgrade` extractor accepts the
/// request and the route's own CityHall guard is what refuses it. A plain GET
/// would be rejected by the extractor before any handler code ran, proving
/// nothing about the boundary.
///
/// The upgrade state is what hyper attaches when it serves a real connection;
/// `oneshot` bypasses that, so it is attached here. Without it the extractor
/// answers `426 Upgrade Required` ("no upgrade state was present") and no
/// handler code runs at all, which would make the two tests below decide
/// something other than the boundary they claim to test. The installed task is
/// never driven: these tests assert the handshake response, not the stream.
fn ws_upgrade_request(uri: &str) -> Request<Body> {
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("host", "127.0.0.1")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Body::empty())
        .unwrap();
    let on_upgrade = hyper::upgrade::on(&mut req);
    req.extensions_mut().insert(on_upgrade);
    req.extensions_mut().insert(ConnectInfo(loopback()));
    req
}

// The structured view's WebSocket streams the whole transcript and every live
// ACP frame, so it carries the same content the gated REST reads refuse. The
// upgrade must be refused for a target this mode does not own.
#[tokio::test]
#[serial_test::parallel]
async fn acp_ws_is_blocked_for_a_foreign_session() {
    let state = build_test_app_state_cityhall(vec![plain_session("foreign")]);
    let app = build_router_for_test(state);
    let resp = app
        .oneshot(ws_upgrade_request("/sessions/foreign/acp/ws"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&bytes).contains("cityhall_mode"),
        "the WS upgrade must be refused with the canonical CityHall body"
    );
}

// The live terminal and runtime streams carry pane output and runtime state, so
// the upgrade must be refused in CityHall mode before any handler code runs.
#[tokio::test]
#[serial_test::parallel]
async fn live_and_runtime_ws_are_blocked() {
    for uri in [
        "/sessions/x/live-ws",
        "/sessions/x/terminal/live-ws",
        "/sessions/x/container-terminal/live-ws",
        "/api/runtime/read/ws",
    ] {
        let state = build_test_app_state_cityhall(vec![plain_session("x")]);
        let app = build_router_for_test(state);
        let resp = app.oneshot(ws_upgrade_request(uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&bytes).contains("cityhall_mode"),
            "{uri} must be refused with the canonical CityHall body"
        );
    }
}
