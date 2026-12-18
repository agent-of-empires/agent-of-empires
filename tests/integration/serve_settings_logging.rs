use agent_of_empires::server::test_support::{build_router_for_test, build_test_app_state};
use agent_of_empires::session::{self, Config};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::net::SocketAddr;
use tower::ServiceExt;

async fn patch(app: &axum::Router, uri: &str, body: Value, expected: StatusCode) -> Value {
    let mut request = Request::builder()
        .method("PATCH")
        .uri(uri)
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        expected,
        "{uri}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
#[serial_test::serial]
async fn profile_settings_reject_global_only_fields_without_writing() {
    let _home = crate::common::setup_temp_home();
    session::update_config(|config| *config = Config::default()).unwrap();
    session::save_profile_config("main", &session::ProfileConfig::default()).unwrap();
    let app = build_router_for_test(build_test_app_state(Vec::new()));
    let global_path = session::get_app_dir().unwrap().join("config.toml");
    let profile_path = session::get_profile_dir("main")
        .unwrap()
        .join("config.toml");
    let global_before = std::fs::read(&global_path).unwrap();
    let profile_before = std::fs::read(&profile_path).unwrap();
    let uri = "/api/profiles/main/settings";
    for (section, field, value) in [
        ("theme", "name", json!("dracula")),
        ("theme", "color_mode", json!("palette")),
        ("session", "confirm_before_quit", json!(false)),
        ("session", "sidebar_position", json!("right")),
        ("session", "session_id_poller_max_threads", json!(12)),
        ("web", "notify_on_idle", json!(true)),
        ("logging", "targets", json!({})),
        ("acp", "allow_agent_install", json!(true)),
        ("tmux", "socket_name", json!("custom")),
        ("telemetry", "enabled", json!(true)),
        ("session", "sidebar_position", Value::Null),
    ] {
        let response = patch(
            &app,
            uri,
            json!({"description": "must not save", section: {field: value}}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(response["error"], "validation_failed");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("{section}.{field}")),
            "{response}"
        );
        assert!(message.contains("PATCH /api/settings"), "{response}");
        assert_eq!(std::fs::read(&global_path).unwrap(), global_before);
        assert_eq!(std::fs::read(&profile_path).unwrap(), profile_before);
    }
    let saved = patch(&app, uri, json!({"description": "work", "theme": {"idle_decay_minutes": 5}, "session": {"default_tool": "codex"}}), StatusCode::OK).await;
    assert_eq!(saved["description"], "work");
    assert_eq!(saved["theme"]["idle_decay_minutes"], 5);
    assert_eq!(saved["session"]["default_tool"], "codex");
    assert_eq!(std::fs::read(&global_path).unwrap(), global_before);
    let saved = patch(
        &app,
        uri,
        json!({"theme": {"idle_decay_minutes": null}}),
        StatusCode::OK,
    )
    .await;
    assert!(saved.get("theme").is_none());
}
