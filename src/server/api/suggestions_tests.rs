//! HTTP contract of the `/api/suggestions` handlers through the real router:
//! status, error code, query decoding and response shape. Store logic is
//! covered in `plugin::suggestions`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::plugin::host::PluginHost;
use crate::session::projects::{self, Project, ProjectScope};

const PROVIDER: &str = "acme.gh";

const MANIFEST: &str = r#"
id = "acme.gh"
name = "GitHub"
version = "1.0.0"
api_version = 23
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
system = true
command = ["sleep", "600"]

[suggestions]

[[suggestions.sources]]
criterion = "assigned"
label = "Assigned"
variables = ["number"]
"#;

struct Fixture {
    app: axum::Router,
    state: Arc<crate::server::state::AppState>,
    host: Arc<PluginHost>,
    repo: PathBuf,
    // Field order is drop order: restore the env, then reload the registry
    // from it, then remove the directory.
    _env: crate::session::test_support::EnvGuard,
    _reload: crate::plugin::ReloadRegistryOnDrop,
    _temp: tempfile::TempDir,
}

/// Installs and grants the fixture provider in the isolated app dir.
pub(crate) fn register_provider() -> crate::plugin::ReloadRegistryOnDrop {
    let dir = crate::plugin::plugins_dir().unwrap().join(PROVIDER);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aoe-plugin.toml"), MANIFEST).unwrap();
    crate::session::update_config(|config| {
        config.plugins.insert(
            PROVIDER.to_string(),
            crate::session::PluginConfig {
                grant: Some(crate::session::CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(MANIFEST.as_bytes()),
                    capabilities: vec!["runtime.worker".to_string()],
                    env_policy: None,
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..crate::session::PluginConfig::default()
            },
        );
    })
    .unwrap();
    let reload = crate::plugin::ReloadRegistryOnDrop;
    crate::plugin::reload_registry();
    reload
}

fn fixture() -> Fixture {
    fixture_with(Vec::new(), false)
}

fn fixture_with(prior: Vec<crate::session::Instance>, cityhall: bool) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let env = crate::session::test_support::EnvGuard::set(&[
        ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
        ("HOME", temp.path().to_path_buf()),
        ("USERPROFILE", temp.path().to_path_buf()),
    ]);
    let reload = register_provider();

    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    projects::add(
        "default",
        ProjectScope::Global,
        Project::new("repo", repo.to_string_lossy(), ProjectScope::Global),
        false,
    )
    .unwrap();

    let host = PluginHost::new(
        &temp.path().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    let state = crate::server::test_support::build_test_app_state_with_policy_configured(
        prior,
        vec!["localhost".into()],
        Vec::new(),
        None,
        {
            let host = host.clone();
            move |state| {
                state.plugin_host = Some(host);
                state.cityhall_mode = cityhall;
            }
        },
    );
    Fixture {
        app: crate::server::test_support::build_router_for_test(state.clone()),
        state,
        host,
        repo,
        _env: env,
        _reload: reload,
        _temp: temp,
    }
}

impl Fixture {
    fn seed_item(&self, id: &str, mapping_key: Option<&str>, number: &str) {
        seed_item_on(&self.host, id, mapping_key, number);
    }

    async fn call(&self, method: Method, uri: &str, body: Value) -> (StatusCode, String, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            crate::server::peer::ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
        ));
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let code = body["error"].as_str().unwrap_or_default().to_string();
        (status, code, body)
    }
}

/// Records `session_id` as the settled primary Session of item `id`.
pub(crate) fn link_session_on(host: &PluginHost, id: &str, session_id: &str) {
    host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::claim_link(
            conn,
            profile,
            PROVIDER,
            id,
            crate::plugin::suggestions::Start {
                session_id,
                via: crate::plugin::suggestions::StartedVia::Wizard,
                auto_start: None,
            },
            &|_| false,
        )
        .unwrap();
        crate::plugin::suggestions::settle_link(conn, profile, PROVIDER, id, session_id).unwrap();
    });
}

/// Publish `id` the way a worker would, with no hint and no mapping key.
pub(crate) fn seed_item_on(host: &PluginHost, id: &str, mapping_key: Option<&str>, number: &str) {
    let mut item = json!({
        "id": id,
        "title": "Fix it",
        "reason": "assigned to you",
        "source_url": "https://example.com/1",
        "source_ref": "acme/web#42",
        "preview": "body",
        "criterion": "assigned",
        "variables": { "number": number },
        "draft": { "title": "Fix #42", "prompt": "Fix #{number}" },
    });
    if let Some(key) = mapping_key {
        item["mapping_key"] = json!(key);
    }
    let hash = crate::plugin::suggestions::spec_hash(
        &crate::plugin::registry()
            .get(PROVIDER)
            .and_then(|p| p.manifest.suggestions.clone())
            .expect("fixture plugin declares suggestions"),
    );
    host.with_suggestions_db(|conn, profile| {
        conn.execute(
            "INSERT OR IGNORE INTO suggestion_provider_prefs (profile, provider_id, enabled)
             VALUES (?1, ?2, 1)",
            [profile, PROVIDER],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO suggestion_providers (profile, provider_id, updated_at)
             VALUES (?1, ?2, 0)",
            [profile, PROVIDER],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO suggestion_items (profile, provider_id, item_id, item_json, spec_hash)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            [profile, PROVIDER, id, &item.to_string(), &hash],
        )
        .unwrap();
    });
}

#[tokio::test]
#[serial_test::serial]
async fn snapshot_and_refresh() {
    let f = fixture();
    f.seed_item("a", None, "42");

    let (status, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["providers"][0]["id"], PROVIDER);
    assert_eq!(body["providers"][0]["sources"][0]["criterion"], "assigned");
    assert_eq!(body["items"][0]["id"], "a");
    assert_eq!(body["items"][0]["dismissed"], false);
    assert_eq!(body["prefs"]["refresh_minutes"], 15);
    assert!(
        body["setup_offered"].is_boolean(),
        "the TUI takes the featured index from the daemon"
    );
    assert!(
        body["profile"].is_string(),
        "clients check it against their own"
    );

    for uri in ["/api/suggestions/refresh", "/api/suggestions/checks/run"] {
        let (status, _, body) = f.call(Method::POST, uri, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body, json!({ "ok": true, "notified": 0 }), "{uri}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn an_agent_can_push_a_suggestion_without_a_plugin() {
    let f = fixture();
    let (status, _, body) = f
        .call(
            Method::POST,
            "/api/suggestions/push",
            json!({ "title": "Fix flaky test", "prompt": "Fix it", "reason": "Fails on CI" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();

    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let item = snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .expect("pushed item is listed");
    assert_eq!(item["provider_id"], "builtin.agent");
    assert_eq!(item["draft"]["prompt"], "Fix it");

    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/push",
            json!({ "title": " ", "prompt": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code, "validation_failed");
}

/// `started_session` follows the link table joined to live Sessions, not a scan
/// of Sessions that carry an origin; CityHall keeps terminal Sessions hidden.
#[tokio::test]
#[serial_test::serial]
async fn started_session_comes_from_the_link_joined_to_live_sessions() {
    let origin = || {
        Some(crate::session::SuggestionOrigin {
            provider_id: PROVIDER.into(),
            id: "a".into(),
            profile: None,
            source_url: None,
        })
    };
    let mut linked = crate::session::Instance::new("terminal", "/tmp/x");
    linked.source_profile = "default".into();
    linked.suggestion = origin();
    let mut trashed = linked.clone();
    trashed.id = "trashed".into();
    trashed.trash();
    let started = |body: &Value| body["items"][0].get("started_session").cloned();
    for (cityhall, shown) in [(false, true), (true, false)] {
        let f = fixture_with(vec![linked.clone()], cityhall);
        f.seed_item("a", None, "42");
        let (_, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
        assert_eq!(
            started(&body),
            None,
            "an origin without a link is not started"
        );
        link_session_on(&f.host, "a", &linked.id);
        let (status, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(started(&body).is_some(), shown, "cityhall={cityhall}");
    }
    // A link whose Session is gone or trashed shows nothing.
    let f = fixture_with(vec![trashed], false);
    f.seed_item("a", None, "42");
    link_session_on(&f.host, "a", "trashed");
    let (_, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(started(&body), None);
    link_session_on(&f.host, "a", "gone");
    let (_, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(started(&body), None);
}

#[tokio::test]
#[serial_test::serial]
async fn an_unreadable_project_registry_is_reported_not_hidden() {
    let f = fixture();
    f.seed_item("a", None, "42");
    std::fs::write(
        crate::session::get_app_dir().unwrap().join("projects.json"),
        "not json",
    )
    .unwrap();
    let (status, code, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(code, "internal");
}

#[tokio::test]
#[serial_test::serial]
async fn prepare_reports_an_unreadable_project_registry() {
    let f = fixture();
    f.seed_item("a", None, "42");
    std::fs::write(
        crate::session::get_app_dir().unwrap().join("projects.json"),
        "not json",
    )
    .unwrap();
    let (status, code, body) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(code, "internal");
}

#[tokio::test]
#[serial_test::serial]
async fn dismiss_and_undismiss() {
    let f = fixture();
    f.seed_item("a", None, "42");
    let item = |provider: &str, id: &str| json!({ "provider_id": provider, "id": id });

    let (status, _, body) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            item(PROVIDER, "a"),
        )
        .await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "ok": true })));
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["items"][0]["dismissed"], true);
    assert_eq!(snapshot["items"][0]["dismissal"], "item", "the default");

    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/undismiss",
            item(PROVIDER, "a"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["items"][0]["dismissed"], false);

    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            json!({ "provider_id": PROVIDER, "id": "a", "scope": "trigger" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["items"][0]["dismissal"], "trigger");
    assert_eq!(snapshot["items"][0]["dismissed"], true);

    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/undismiss",
            item(PROVIDER, "a"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let occurrence = snapshot["items"][0]["trigger"]
        .as_str()
        .unwrap()
        .to_string();
    // A client that rendered an older occurrence must not hide the newer one.
    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            json!({ "provider_id": PROVIDER, "id": "a", "scope": "trigger", "trigger": "the replaced one" }),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::CONFLICT, "stale_suggestion")
    );
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["items"][0]["dismissed"], false);
    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            json!({ "provider_id": PROVIDER, "id": "a", "scope": "trigger", "trigger": occurrence }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            json!({ "provider_id": PROVIDER, "id": "a", "scope": "bogus" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "unknown scope");

    for uri in ["/api/suggestions/dismiss", "/api/suggestions/undismiss"] {
        let (status, code, _) = f.call(Method::POST, uri, item(PROVIDER, "gone")).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::CONFLICT, "stale_suggestion"),
            "{uri}"
        );
        let (status, code, _) = f.call(Method::POST, uri, item("nobody", "a")).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::NOT_FOUND, "unknown_provider"),
            "{uri}"
        );
        let (status, _, _) = f.call(Method::POST, uri, json!({ "id": "a" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn sources_and_prefs() {
    let f = fixture();
    let source = |provider: &str, criterion: &str| json!({ "provider_id": provider, "criterion": criterion, "enabled": false });

    let (status, _, body) = f
        .call(
            Method::PATCH,
            "/api/suggestions/sources",
            source(PROVIDER, "assigned"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, source(PROVIDER, "assigned"));
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["providers"][0]["sources"][0]["enabled"], false);

    for (body, status, code) in [
        (
            source(PROVIDER, "undeclared"),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
        (
            source("nobody", "assigned"),
            StatusCode::NOT_FOUND,
            "unknown_provider",
        ),
    ] {
        let (got, got_code, _) = f
            .call(Method::PATCH, "/api/suggestions/sources", body)
            .await;
        assert_eq!((got, got_code.as_str()), (status, code));
    }

    let (status, _, body) = f
        .call(
            Method::PATCH,
            "/api/suggestions/prefs",
            json!({ "sidebar": true, "refresh_minutes": 30 }),
        )
        .await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "ok": true })));
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["prefs"]["sidebar"], true);
    assert_eq!(snapshot["prefs"]["refresh_minutes"], 30);

    let (status, code, _) = f
        .call(
            Method::PATCH,
            "/api/suggestions/prefs",
            json!({ "refresh_minutes": 7 }),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "validation_failed")
    );
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["prefs"]["refresh_minutes"], 30);
}

fn preset_body(criterion: &str, agent: &str, prompt: Value) -> Value {
    json!({ "provider_id": PROVIDER, "criterion": criterion, "preset": {
        "agent": agent, "view": "terminal", "worktree": false, "sandbox": true,
        "yolo": true, "prompt": prompt } })
}

/// The snapshot carries each kind's preset and what Start uses for each item.
#[tokio::test]
#[serial_test::serial]
async fn the_snapshot_shows_each_kinds_preset_and_what_start_uses() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let snapshot = || async {
        let (status, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        body
    };
    let body = snapshot().await;
    let source = &body["providers"][0]["sources"][0];
    assert_eq!(source["criterion"], "assigned");
    assert_eq!(source["customized"], false);
    let default_agent = source["preset"]["agent"].clone();
    assert_eq!(body["items"][0]["start"]["agent"], default_agent);
    assert!(
        body["items"][0]["start"].get("project").is_none(),
        "unlinked"
    );
    assert!(!body["items"][0]["start"]["yolo"].is_null());
    assert_eq!(
        body["items"][0]["start"]["prompt"], "Fix #{number}",
        "the published prompt"
    );

    f.call(
        Method::PUT,
        "/api/suggestions/presets",
        preset_body("assigned", "codex", Value::Null),
    )
    .await;
    // Linked, the item names the Project Start would use.
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let body = snapshot().await;
    let source = &body["providers"][0]["sources"][0];
    assert_eq!(source["customized"], true);
    assert_eq!(source["preset"]["agent"], "codex");
    let start = &body["items"][0]["start"];
    assert_eq!(start["agent"], "codex");
    assert_eq!(
        start["project"]["path"],
        body["items"][0]["resolved_project"]["path"]
    );
    for field in ["view", "worktree", "sandbox"] {
        assert!(!start[field].is_null(), "{field}");
    }
    assert_eq!(start["yolo"], true, "the preset auto-approves");

    f.call(
        Method::PUT,
        "/api/suggestions/presets",
        preset_body("assigned", "codex", json!("Look at #{number}")),
    )
    .await;
    assert_eq!(
        snapshot().await["items"][0]["start"]["prompt"],
        "Look at #42",
        "the preset template, expanded"
    );
}

/// The snapshot's start.prompt is what prepare reports and start sends: blank
/// stays empty, and an expansion over the limit is absent where both refuse.
#[tokio::test]
#[serial_test::serial]
async fn the_snapshot_prompt_agrees_with_prepare_for_blank_and_oversize() {
    let f = fixture();
    f.seed_item("a", None, "42");
    f.seed_item("big", None, &"x".repeat(1000));
    let big_template = "{number}".repeat(100);
    for template in ["   ", big_template.as_str()] {
        f.call(
            Method::PUT,
            "/api/suggestions/presets",
            preset_body("assigned", "codex", json!(template)),
        )
        .await;
        let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
        for id in ["a", "big"] {
            let shown = snapshot["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == id)
                .unwrap()["start"]
                .get("prompt")
                .cloned();
            let (status, _, prepared) = f
                .call(
                    Method::POST,
                    "/api/suggestions/prepare",
                    json!({ "provider_id": PROVIDER, "id": id }),
                )
                .await;
            match shown {
                Some(prompt) => {
                    assert_eq!(status, StatusCode::OK, "{template:?} {id}");
                    assert_eq!(prompt, prepared["initial_prompt"], "{template:?} {id}");
                }
                None => {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{template:?} {id}");
                    assert_eq!(id, "big");
                }
            }
        }
        if template == "   " {
            assert_eq!(snapshot["items"][0]["start"]["prompt"], "");
        }
    }
}

/// A request that names another profile than the one this Daemon serves is
/// refused before it changes anything; the served profile or no field is
/// handled as before.
#[tokio::test]
#[serial_test::serial]
async fn a_suggestion_request_for_another_profile_is_refused_untouched() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let item = |extra: Value| {
        let mut body = json!({ "provider_id": PROVIDER, "id": "a" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let other = json!({ "expected_profile": "other" });
    let repo = f.repo.to_string_lossy().into_owned();
    let key = "provider_id=acme.gh";
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/suggestions/dismiss".to_string(),
            item(other.clone()),
        ),
        (
            Method::POST,
            "/api/suggestions/undismiss".to_string(),
            item(other.clone()),
        ),
        (
            Method::POST,
            "/api/suggestions/prepare".to_string(),
            item(other.clone()),
        ),
        (
            Method::POST,
            "/api/suggestions/start".to_string(),
            item(other.clone()),
        ),
        (
            Method::POST,
            "/api/suggestions/start-batch".to_string(),
            json!({ "items": [{ "provider_id": PROVIDER, "id": "a" }], "expected_profile": "other" }),
        ),
        (
            Method::POST,
            "/api/suggestions/refresh".to_string(),
            other.clone(),
        ),
        (
            Method::POST,
            "/api/suggestions/checks/run".to_string(),
            other.clone(),
        ),
        (
            Method::POST,
            "/api/suggestions/fix".to_string(),
            json!({ "provider_id": PROVIDER, "expected_profile": "other" }),
        ),
        (
            Method::PATCH,
            "/api/suggestions/sources".to_string(),
            json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": false, "expected_profile": "other" }),
        ),
        (
            Method::PATCH,
            "/api/suggestions/prefs".to_string(),
            json!({ "refresh_minutes": 30, "expected_profile": "other" }),
        ),
        (Method::PUT, "/api/suggestions/presets".to_string(), {
            let mut body = preset_body("assigned", "codex", Value::Null);
            body["expected_profile"] = json!("other");
            body
        }),
        (
            Method::DELETE,
            format!("/api/suggestions/presets?{key}&criterion=assigned&expected_profile=other"),
            Value::Null,
        ),
        (
            Method::PUT,
            "/api/suggestions/mappings".to_string(),
            json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo], "expected_profile": "other" }),
        ),
        (
            Method::DELETE,
            format!("/api/suggestions/mappings?{key}&mapping_key=acme/web&expected_profile=other"),
            Value::Null,
        ),
    ] {
        let (status, code, answer) = f.call(method, &uri, body).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::CONFLICT, "profile_mismatch"),
            "{uri}"
        );
        assert!(
            answer
                .to_string()
                .contains(r#"serves profile default, not"#),
            "{answer}"
        );
    }
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["items"][0]["dismissed"], false, "{snapshot}");
    assert_eq!(snapshot["prefs"]["refresh_minutes"], 15);
    assert_eq!(snapshot["providers"][0]["sources"][0]["enabled"], true);
    assert_eq!(snapshot["providers"][0]["sources"][0]["customized"], false);
    assert!(snapshot["items"][0]["start"].get("project").is_none());

    // The served profile, or none, is accepted.
    for body in [
        item(json!({ "expected_profile": "default" })),
        item(json!({})),
    ] {
        let (status, _, _) = f.call(Method::POST, "/api/suggestions/dismiss", body).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = f
            .call(Method::POST, "/api/suggestions/undismiss", item(json!({})))
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/refresh",
            json!({ "expected_profile": "default" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// Refresh and Check are sent with a JSON content type and no body: that is no
/// guard. A body that is not a guard is a 400.
#[tokio::test]
#[serial_test::serial]
async fn an_empty_json_body_is_accepted_as_no_guard() {
    let f = fixture();
    let send = |uri: &'static str, body: &'static str| {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            crate::server::peer::ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
        ));
        let app = f.app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    for uri in ["/api/suggestions/refresh", "/api/suggestions/checks/run"] {
        for body in ["", "  ", "null", "{}"] {
            assert_eq!(send(uri, body).await, StatusCode::OK, "{uri} {body:?}");
        }
        for body in ["[1]", r#"{"expected_profil":"x"}"#] {
            assert_eq!(
                send(uri, body).await,
                StatusCode::BAD_REQUEST,
                "{uri} {body}"
            );
        }
    }
}

/// An installed provider with no stored switch is listed as off and shows
/// nothing; the API turns it on.
#[tokio::test]
#[serial_test::serial]
async fn a_provider_is_listed_off_until_the_api_switches_it_on() {
    let f = fixture();
    f.seed_item("a", None, "42");
    f.host.with_suggestions_db(|conn, _| {
        conn.execute("DELETE FROM suggestion_provider_prefs", [])
            .unwrap();
    });
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["providers"][0]["id"], PROVIDER);
    assert_eq!(snapshot["providers"][0]["enabled"], false);
    assert_eq!(snapshot["items"], json!([]));

    let (status, _, _) = f
        .call(
            Method::PATCH,
            "/api/suggestions/prefs",
            json!({ "provider_enabled": { PROVIDER: true } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(snapshot["providers"][0]["enabled"], true);
    assert_eq!(snapshot["items"][0]["id"], "a");
}

#[tokio::test]
#[serial_test::serial]
async fn presets_default_round_trip_reset_and_validate() {
    let f = fixture();
    let entry = |body: &Value| {
        body["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["criterion"] == "assigned")
            .unwrap()
            .clone()
    };

    let (status, _, body) = f
        .call(Method::GET, "/api/suggestions/presets", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let assigned = entry(&body);
    assert_eq!(assigned["customized"], false);
    assert_eq!(assigned["preset"], assigned["defaults"]);
    assert_eq!(assigned["defaults"]["prompt"], Value::Null);

    let (status, _, put) = f
        .call(
            Method::PUT,
            "/api/suggestions/presets",
            preset_body("assigned", "codex", json!("Look at {number}")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{put}");
    assert_eq!(put["customized"], true);
    assert_eq!(put["preset"]["agent"], "codex");
    let (_, _, body) = f
        .call(Method::GET, "/api/suggestions/presets", Value::Null)
        .await;
    let assigned = entry(&body);
    assert_eq!(assigned["preset"]["prompt"], "Look at {number}");
    assert_ne!(assigned["preset"], assigned["defaults"]);

    for (body, code) in [
        (
            preset_body("undeclared", "codex", json!("x")),
            "validation_failed",
        ),
        (
            preset_body("assigned", "no-such-agent", json!("x")),
            "validation_failed",
        ),
        (
            preset_body("assigned", "codex", json!("x".repeat(65 * 1024))),
            "validation_failed",
        ),
    ] {
        let (status, got, _) = f.call(Method::PUT, "/api/suggestions/presets", body).await;
        assert_eq!((status, got.as_str()), (StatusCode::BAD_REQUEST, code));
    }

    let query = format!("/api/suggestions/presets?provider_id={PROVIDER}&criterion=assigned");
    let (status, _, _) = f.call(Method::DELETE, &query, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = f
        .call(
            Method::DELETE,
            &format!("/api/suggestions/presets?provider_id={PROVIDER}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, _, body) = f
        .call(Method::GET, "/api/suggestions/presets", Value::Null)
        .await;
    assert_eq!(entry(&body)["customized"], false);
}

#[tokio::test]
#[serial_test::serial]
async fn prepare_resolves_the_preset_prompt_and_stale_items() {
    let f = fixture();
    f.seed_item("a", None, "42");
    let item = |provider: &str, id: &str| json!({ "provider_id": provider, "id": id });

    let (status, _, body) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            item(PROVIDER, "a"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], "Fix #42");
    // Only a preset prompt expands variables; the draft prompt is used as published.
    assert_eq!(body["initial_prompt"], "Fix #{number}");
    assert_eq!(body["source_ref"], "acme/web#42");
    assert_eq!(body["project"], Value::Null);

    f.call(
        Method::PUT,
        "/api/suggestions/presets",
        preset_body("assigned", "claude", json!("Review {number}")),
    )
    .await;
    let (_, _, body) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            item(PROVIDER, "a"),
        )
        .await;
    assert_eq!(body["initial_prompt"], "Review 42");

    // Each value is under the publish bound, but the expansion exceeds the prompt limit.
    f.seed_item("big", None, &"n".repeat(2000));
    f.call(
        Method::PUT,
        "/api/suggestions/presets",
        preset_body("assigned", "claude", json!("{number}".repeat(100))),
    )
    .await;
    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            item(PROVIDER, "big"),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "validation_failed")
    );

    // An item its source closed is refused the same way as one no longer published.
    f.seed_item("closed", None, "7");
    f.host.with_suggestions_db(|conn, _| {
        conn.execute(
            "UPDATE suggestion_items SET item_json = json_set(item_json, '$.stale', json('true'))
             WHERE item_id = 'closed'",
            [],
        )
        .unwrap();
    });
    for (uri, body, status, code) in [
        (
            "prepare",
            item(PROVIDER, "gone"),
            StatusCode::CONFLICT,
            "stale_suggestion",
        ),
        (
            "prepare",
            item(PROVIDER, "closed"),
            StatusCode::CONFLICT,
            "stale_suggestion",
        ),
        (
            "start",
            item(PROVIDER, "closed"),
            StatusCode::CONFLICT,
            "stale_suggestion",
        ),
        (
            "prepare",
            item("nobody", "a"),
            StatusCode::NOT_FOUND,
            "unknown_provider",
        ),
    ] {
        let uri = format!("/api/suggestions/{uri}");
        let (got, got_code, _) = f.call(Method::POST, &uri, body).await;
        assert_eq!((got, got_code.as_str()), (status, code), "{uri}");
    }
}

/// Start in a Project moves it to the front of the repo's mapping and keeps
/// the other Projects the user had mapped.
#[tokio::test]
#[serial_test::serial]
async fn start_in_a_project_keeps_the_other_mapped_projects() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let other = f.repo.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    projects::add(
        "default",
        ProjectScope::Global,
        Project::new("other", other.to_string_lossy(), ProjectScope::Global),
        false,
    )
    .unwrap();
    let canonical = |path: &str| {
        std::fs::canonicalize(path)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    let (repo, other) = (
        f.repo.to_string_lossy().into_owned(),
        other.to_string_lossy().into_owned(),
    );
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [other, repo] }),
    )
    .await;
    // The hooks gate ends the start after the link is saved.
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/start",
            json!({ "provider_id": PROVIDER, "id": "a", "project": { "path": repo } }),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::CONFLICT, "hooks_need_trust")
    );
    let (_, _, mappings) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    assert_eq!(
        mappings["mappings"][0]["projects"],
        json!([canonical(&repo), canonical(&other)]),
        "{mappings}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn start_refuses_an_unlinked_repo_and_shows_hooks_before_approval() {
    let f = fixture();
    let start = |extra: Value| {
        let mut body = json!({ "provider_id": PROVIDER, "id": "a" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    f.seed_item("a", Some("acme/web"), "42");

    let (status, code, body) = f
        .call(Method::POST, "/api/suggestions/start", start(json!({})))
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "no_project")
    );
    assert_eq!(body["hint"], "link_project");

    // Start in...: a path that is not a registered Project saves nothing.
    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/start",
            start(json!({ "project": { "path": "/not/registered" } })),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "validation_failed")
    );
    let (_, _, mappings) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    assert_eq!(mappings["mappings"], json!([]), "{mappings}");

    // The repo's hooks must be reviewed first; nothing is created.
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    let repo = f.repo.to_string_lossy().into_owned();
    let (status, code, body) = f
        .call(
            Method::POST,
            "/api/suggestions/start",
            start(json!({ "project": { "path": repo } })),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::CONFLICT, "hooks_need_trust"),
        "{body}"
    );
    assert_eq!(body["commands"]["on_create"], json!(["npm ci"]));
    assert!(body["review_fingerprint"]["project_path"].is_string());
    // The link was saved, so approving needs no project again.
    let (_, _, mappings) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    assert_eq!(
        mappings["mappings"][0]["mapping_key"], "acme/web",
        "{mappings}"
    );

    let (status, code, _) = f
        .call(
            Method::POST,
            "/api/suggestions/start",
            start(json!({ "approve_hooks": true })),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "validation_failed")
    );
}

#[tokio::test]
#[serial_test::serial]
async fn start_batch_answers_each_item_and_one_refusal_never_stops_the_rest() {
    let f = fixture();
    f.seed_item("hooks", Some("acme/web"), "1");
    f.seed_item("unlinked", Some("acme/other"), "2");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    let item = |id: &str| json!({ "provider_id": PROVIDER, "id": id });
    let (status, _, body) = f
        .call(
            Method::POST,
            "/api/suggestions/start-batch",
            json!({ "items": [item("hooks"), item("unlinked"), item("gone")] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results: Vec<(String, u64, Value)> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_string(),
                r["status"].as_u64().unwrap(),
                r["body"]["error"].clone(),
            )
        })
        .collect();
    assert_eq!(
        results,
        [
            ("hooks".to_string(), 409, json!("hooks_need_trust")),
            ("unlinked".to_string(), 400, json!("no_project")),
            ("gone".to_string(), 409, json!("stale_suggestion")),
        ]
    );

    for items in [json!([]), json!(vec![item("x"); 26])] {
        let (status, code, _) = f
            .call(
                Method::POST,
                "/api/suggestions/start-batch",
                json!({ "items": items }),
            )
            .await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_REQUEST, "validation_failed")
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn mappings_validate_list_and_delete_by_query() {
    let f = fixture();
    let repo = f.repo.to_string_lossy().into_owned();
    let put = |provider: &str, key: &str, projects: Value| json!({ "provider_id": provider, "mapping_key": key, "projects": projects });

    for (body, status, code) in [
        (
            put("nobody", "acme/web", json!([repo])),
            StatusCode::NOT_FOUND,
            "unknown_provider",
        ),
        (
            put(PROVIDER, "acme/web", json!([])),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
        (
            put(PROVIDER, "acme/web", json!(["/not/registered"])),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
        (
            put(PROVIDER, "", json!([repo])),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
        (
            put(PROVIDER, "acme/web", json!(vec![repo.clone(); 17])),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
        (
            put(PROVIDER, "acme/web", json!([repo, repo])),
            StatusCode::BAD_REQUEST,
            "validation_failed",
        ),
    ] {
        let (got, got_code, _) = f
            .call(Method::PUT, "/api/suggestions/mappings", body.clone())
            .await;
        assert_eq!((got, got_code.as_str()), (status, code), "{body}");
    }
    let (_, _, listed) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    assert_eq!(listed, json!({ "mappings": [] }));

    let (status, _, stored) = f
        .call(
            Method::PUT,
            "/api/suggestions/mappings",
            put(PROVIDER, "acme/web", json!([repo])),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored["mapping_key"], "acme/web");
    assert_eq!(stored["projects"].as_array().unwrap().len(), 1);

    // A row of a provider that is no longer active stays listed and removable.
    f.host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::put_mapping(
            conn,
            profile,
            "gone.plugin",
            "acme/old",
            &["/old".to_string()],
        )
        .unwrap();
    });
    let (_, _, listed) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    let rows: Vec<(&str, &str)> = listed["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["provider_id"].as_str().unwrap(),
                m["mapping_key"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(rows, [(PROVIDER, "acme/web"), ("gone.plugin", "acme/old")]);

    // A mapping makes prepare resolve the project.
    f.seed_item("a", Some("acme/web"), "42");
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    assert_eq!(prepared["project"]["name"], "repo");

    let delete = "/api/suggestions/mappings?provider_id=gone.plugin&mapping_key=acme%2Fold";
    for deleted in [true, false] {
        let (status, _, body) = f.call(Method::DELETE, delete, Value::Null).await;
        assert_eq!(
            (status, body),
            (StatusCode::OK, json!({ "ok": true, "deleted": deleted }))
        );
    }
    let (status, _, _) = f
        .call(
            Method::DELETE,
            "/api/suggestions/mappings?provider_id=x",
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, _, listed) = f
        .call(Method::GET, "/api/suggestions/mappings", Value::Null)
        .await;
    assert_eq!(listed["mappings"].as_array().unwrap().len(), 1);
}

#[tokio::test]
#[serial_test::serial]
async fn projects_list_each_registered_project_with_its_origin_slug() {
    let f = fixture();
    let cloned = f.repo.parent().unwrap().join("cloned");
    git2::Repository::init(&cloned)
        .unwrap()
        .remote("origin", "git@github.com:Acme/Web.git")
        .unwrap();
    projects::add(
        "default",
        ProjectScope::Global,
        Project::new("web-app", cloned.to_string_lossy(), ProjectScope::Global),
        false,
    )
    .unwrap();

    let (status, _, body) = f
        .call(Method::GET, "/api/suggestions/projects", Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<(&str, Value)> = body["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["origin"].clone()))
        .collect();
    assert_eq!(
        rows,
        [("repo", Value::Null), ("web-app", json!("Acme/Web"))]
    );
}

fn items_by_id(snapshot: &Value) -> std::collections::HashMap<String, Value> {
    snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["id"].as_str().unwrap().to_string(), item.clone()))
        .collect()
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_is_validated_and_leaves_what_needs_the_user_with_a_note() {
    let f = fixture();
    let put = |body: Value| f.call(Method::PUT, "/api/suggestions/auto-start", body);
    let on = json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": true });
    for (what, mut body) in [
        ("cap 0", on.clone()),
        ("cap 11", on.clone()),
        ("in_flight 0", on.clone()),
        ("in_flight 11", on.clone()),
        ("unknown kind", on.clone()),
    ] {
        match what {
            "cap 0" => body["cap"] = json!(0),
            "cap 11" => body["cap"] = json!(11),
            "in_flight 0" => body["in_flight"] = json!(0),
            "in_flight 11" => body["in_flight"] = json!(11),
            _ => body["criterion"] = json!("nope"),
        }
        let (status, code, _) = put(body).await;
        assert_eq!(
            (status, code.as_str()),
            (StatusCode::BAD_REQUEST, "validation_failed"),
            "{what}"
        );
    }
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(
        snapshot["providers"][0]["sources"][0]["auto_start"],
        Value::Null
    );

    let (status, _, body) = put(on).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["auto_start"],
        json!({ "cap": 3, "in_flight": 3, "retained": false })
    );

    // No project is linked to the repo: it stays a suggestion and says why.
    f.seed_item("a", Some("acme/web"), "42");
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(
        snapshot["providers"][0]["sources"][0]["auto_start"],
        json!({ "cap": 3, "in_flight": 3, "retained": false })
    );
    let note = items_by_id(&snapshot)["a"]["auto_note"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        note.starts_with("Not auto started: ") && note.contains("no Project is linked"),
        "{note}"
    );

    // Linked, but the repo's hooks need a review.
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let note = items_by_id(&snapshot)["a"]["auto_note"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(note.contains("hooks"), "{note}");
    let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(
        attempted, 0,
        "an item that needs the user is never attempted"
    );

    // Turned off, the note goes away.
    put(json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": false })).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert!(items_by_id(&snapshot)["a"].get("auto_note").is_none());
}

/// Turning the switch on wakes the sweep for that kind, so it starts what it can
/// now rather than waiting for the next provider publish. A cap change on a kind
/// already on is not a new refresh and must not wake it again.
#[tokio::test]
#[serial_test::serial]
async fn turning_auto_start_on_wakes_the_sweep() {
    let f = fixture();
    let mut wakes = f.host.auto_start_wakes();
    let put = |cap: Option<u32>| {
        f.call(
            Method::PUT,
            "/api/suggestions/auto-start",
            json!({
                "provider_id": PROVIDER,
                "criterion": "assigned",
                "enabled": true,
                "cap": cap,
            }),
        )
    };

    let (status, _, _) = put(None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        wakes
            .try_recv()
            .expect("turning the switch on wakes the sweep"),
        (PROVIDER.to_string(), "assigned".to_string())
    );

    // The wake is sent before the response, so an empty queue here is settled.
    let (status, _, _) = put(Some(5)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        wakes.try_recv().is_err(),
        "a cap change is not a new refresh and must not wake the sweep"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_is_refused_for_the_agent_provider() {
    let f = fixture();
    let agent = crate::plugin::suggestions::AGENT_PROVIDER_ID;
    let (status, code, _) = f
        .call(
            Method::PUT,
            "/api/suggestions/auto-start",
            json!({ "provider_id": agent, "criterion": "agent", "enabled": true }),
        )
        .await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::BAD_REQUEST, "validation_failed")
    );
    // A stored switch is ignored by the sweep: the item gets no note at all.
    f.host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::set_auto_start(
            conn,
            profile,
            agent,
            "agent",
            Some(crate::plugin::suggestions::AutoStart {
                cap: 3,
                in_flight: 3,
                retained: false,
            }),
        )
        .unwrap();
    });
    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/push",
            json!({ "title": "Look", "prompt": "do it" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let items = snapshot["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].get("auto_note").is_none(), "{items:?}");
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_waits_for_the_provider_switch_and_stays_out_of_cityhall() {
    for (cityhall, switch_off) in [(false, true), (true, false)] {
        let f = fixture_with(Vec::new(), cityhall);
        f.seed_item("a", Some("acme/web"), "42");
        let repo = f.repo.to_string_lossy().into_owned();
        f.call(
            Method::PUT,
            "/api/suggestions/mappings",
            json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
        )
        .await;
        f.host.with_suggestions_db(|conn, profile| {
            crate::plugin::suggestions::set_auto_start(
                conn,
                profile,
                PROVIDER,
                "assigned",
                Some(crate::plugin::suggestions::AutoStart {
                    cap: 3,
                    in_flight: 3,
                    retained: false,
                }),
            )
            .unwrap();
            if switch_off {
                conn.execute("UPDATE suggestion_provider_prefs SET enabled = 0", [])
                    .unwrap();
            }
        });
        super::suggestions::sweep_auto_start(&f.state).await;
        let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
            conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
                r.get(0)
            })
            .unwrap()
        });
        assert_eq!(attempted, 0, "cityhall={cityhall} switch_off={switch_off}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_never_starts_a_yolo_preset() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = crate::plugin::suggestions::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.yolo = true;
        crate::plugin::suggestions::set_preset(conn, profile, PROVIDER, "assigned", &preset)
            .unwrap();
    });
    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": true }),
    )
    .await;
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let note = items_by_id(&snapshot)["a"]["auto_note"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(note.contains("YOLO"), "{note}");
    let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(attempted, 0);
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_attempts_each_item_once_and_stops_at_the_cap() {
    let f = fixture();
    for id in ["a", "b", "c"] {
        f.seed_item(id, Some("acme/web"), "42");
    }
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    // An agent that does not exist makes every create fail the same way.
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = crate::plugin::suggestions::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.agent = "no-such-agent".into();
        crate::plugin::suggestions::set_preset(conn, profile, PROVIDER, "assigned", &preset)
            .unwrap();
    });
    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": true, "cap": 2 }),
    )
    .await;
    let notes = |snapshot: &Value| -> Vec<String> {
        let mut notes: Vec<String> = items_by_id(snapshot)
            .values()
            .map(|item| item["auto_note"].as_str().unwrap_or_default().to_string())
            .collect();
        notes.sort();
        notes
    };

    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let notes_now = notes(&snapshot);
    let failed = notes_now
        .iter()
        .filter(|n| n.starts_with("Auto start failed: "))
        .count();
    let capped = notes_now
        .iter()
        .filter(|n| n.contains("limit of 2"))
        .count();
    assert_eq!((failed, capped), (2, 1), "{notes_now:?}");
    assert!(notes_now
        .iter()
        .all(|n| n.is_empty() || n.ends_with("Start it by hand.") || n.contains("limit")));

    // The next pass takes the one the cap held back, and never retries a failure.
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let notes_now = notes(&snapshot);
    let failed = notes_now
        .iter()
        .filter(|n| n.starts_with("Auto start failed: "))
        .count();
    assert_eq!(failed, 3, "{notes_now:?}");
    let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(attempted, 3);
}

/// A start that succeeds takes the Project's slot before the next refresh: the
/// candidate behind it is held in the same sweep and on the refresh after, and
/// archiving its Session frees the slot.
#[tokio::test]
#[serial_test::serial]
async fn auto_start_counts_the_session_it_starts_and_holds_the_next_candidate() {
    use crate::plugin::suggestions as store;
    use rusqlite::OptionalExtension;
    let ((_home, _adapter, _registry), state) =
        crate::server::api::sessions::tests::suggestion_state().await;
    let host = state.plugin_host.clone().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let repo_path = repo.path().to_string_lossy().into_owned();
    projects::add(
        "default",
        ProjectScope::Global,
        Project::new("repo", &repo_path, ProjectScope::Global),
        false,
    )
    .unwrap();
    for id in ["first", "second"] {
        seed_item_on(&host, id, Some("acme/web"), "42");
    }
    host.with_suggestions_db(|conn, profile| {
        store::put_mapping(
            conn,
            profile,
            PROVIDER,
            "acme/web",
            std::slice::from_ref(&repo_path),
        )
        .unwrap();
        let mut preset = store::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.worktree = false;
        store::set_preset(conn, profile, PROVIDER, "assigned", &preset).unwrap();
        store::set_auto_start(
            conn,
            profile,
            PROVIDER,
            "assigned",
            Some(store::AutoStart {
                cap: 5,
                in_flight: 1,
                retained: false,
            }),
        )
        .unwrap();
    });
    let note = |id: &str| -> Option<String> {
        host.with_suggestions_db(|conn, profile| {
            conn.query_row(
                "SELECT note FROM suggestion_auto_skips
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                rusqlite::params![profile, PROVIDER, id],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
        })
    };
    let recorded = |host: &PluginHost| -> Vec<String> {
        let mut sessions: Vec<String> = host
            .with_suggestions_db(|conn, profile| {
                store::auto_sessions(conn, profile, PROVIDER, "assigned")
            })
            .unwrap()
            .into_iter()
            .map(|start| start.session_id)
            .collect();
        sessions.sort();
        sessions
    };

    super::suggestions::sweep_auto_start(&state).await;
    let started = recorded(&host);
    assert_eq!(started.len(), 1, "one Session started, one attributed");
    let session_id = started[0].clone();
    assert!(
        state
            .instances
            .read()
            .await
            .iter()
            .any(|i| i.id == session_id),
        "the create persisted the Session it recorded"
    );
    let held = |note: Option<String>| {
        note.is_some_and(|note| note.contains("limit of 1 in flight in that Project"))
    };
    let held_count = || {
        ["first", "second"]
            .iter()
            .filter(|id| held(note(id)))
            .count()
    };
    assert_eq!(
        held_count(),
        1,
        "the candidate behind the one this sweep started is held by it"
    );

    // The next refresh counts that Session, and archiving it frees the slot. It
    // runs in a worktree, so only the repo it was started from can key it.
    let mut live = crate::session::Instance::new("live", "/tmp/aoe-worktree/first");
    live.id = session_id.clone();
    live.status = crate::session::Status::Running;
    live.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "b".into(),
        main_repo_path: std::fs::canonicalize(&repo_path)
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        managed_by_aoe: false,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    {
        let mut instances = state.instances.write().await;
        instances.retain(|i| i.id != session_id);
        instances.push(live);
    }
    super::suggestions::sweep_auto_start(&state).await;
    assert_eq!(
        held_count(),
        1,
        "a worktree Session still holds its Project"
    );
    assert_eq!(recorded(&host).len(), 1, "nothing else started");

    for instance in state.instances.write().await.iter_mut() {
        if instance.id == session_id {
            instance.archive();
        }
    }
    super::suggestions::sweep_auto_start(&state).await;
    assert_eq!(
        recorded(&host).len(),
        2,
        "the held candidate starts once the slot frees"
    );
    assert_eq!(held_count(), 0, "nothing is held with the Project idle");
}

/// A just-created Session reads `Idle` (or is absent from the inventory) until
/// its task reaches the worker. Its Project slot must be held from before the
/// create until its first turn begins, or the next refresh admits a second start
/// in the same Project. Once the turn has ended the slot frees, as it always did.
#[tokio::test]
#[serial_test::serial]
async fn an_auto_start_holds_its_project_until_its_first_turn_begins() {
    use crate::plugin::suggestions as store;
    use rusqlite::OptionalExtension;
    let f = fixture();
    for id in ["a", "b"] {
        f.seed_item(id, Some("acme/web"), "42");
    }
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    let project = prepared["project"]["path"].as_str().unwrap().to_string();
    // Claimed, not settled: the create this row belongs to is provisioning.
    let starting = f.host.with_suggestions_db(|conn, profile| {
        let mut preset = store::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        // An agent that does not exist makes a start fail, which keeps an
        // admitted candidate apart from a held one.
        preset.agent = "no-such-agent".into();
        store::set_preset(conn, profile, PROVIDER, "assigned", &preset).unwrap();
        store::set_auto_start(
            conn,
            profile,
            PROVIDER,
            "assigned",
            Some(store::AutoStart {
                cap: 5,
                in_flight: 1,
                retained: false,
            }),
        )
        .unwrap();
        let starting = store::mark_starting("s-admitted");
        store::claim_link(
            conn,
            profile,
            PROVIDER,
            "being-created",
            store::Start {
                session_id: "s-admitted",
                via: store::StartedVia::Start(None),
                auto_start: Some(&store::AutoOrigin {
                    criterion: "assigned".into(),
                    project_path: project.clone(),
                }),
            },
            &|_| false,
        )
        .unwrap();
        starting
    });
    let note = |id: &str| -> String {
        f.host.with_suggestions_db(|conn, profile| {
            conn.query_row(
                "SELECT note FROM suggestion_auto_skips
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                rusqlite::params![profile, PROVIDER, id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .unwrap()
            .unwrap_or_default()
        })
    };
    let attempted = || -> i64 {
        f.host.with_suggestions_db(|conn, _| {
            conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
                r.get(0)
            })
            .unwrap()
        })
    };
    let held = |pass: &str| {
        for id in ["a", "b"] {
            assert!(
                note(id).contains("limit of 1 in flight in that Project"),
                "{pass}: {}",
                note(id)
            );
        }
        assert_eq!(attempted(), 0, "{pass}: nothing was admitted");
    };
    /// Puts the admitted Session in the inventory in the state its create left
    /// it in: `queued` is its task, still waiting for the worker. The handoff
    /// marker is retained through the Running and Idle steps, as production does,
    /// and only the real status transitions clear it.
    async fn set(f: &Fixture, status: crate::session::Status, queued: bool) {
        let mut instances = f.state.instances.write().await;
        if !instances.iter().any(|i| i.id == "s-admitted") {
            let mut live = crate::session::Instance::new("admitted", "/tmp/aoe-worktree/admitted");
            live.id = "s-admitted".into();
            instances.push(live);
        }
        let live = instances
            .iter_mut()
            .find(|i| i.id == "s-admitted")
            .expect("the Session is in the inventory");
        let previous = live.status;
        live.status = status;
        if queued {
            live.first_turn_handoff = None;
            live.pending_initial_turn =
                Some(crate::session::PendingInitialTurn::for_test("Fix it"));
        } else {
            live.pending_initial_turn = None;
            live.note_terminal_first_turn_status(previous);
        }
    }

    // Before the create persists the Session, only the attribution can hold it.
    super::suggestions::sweep_auto_start(&f.state).await;
    held("with the create in flight");

    // Persisted and settled, but Idle until its task reaches the worker.
    drop(starting);
    f.host.with_suggestions_db(|conn, profile| {
        store::settle_link(conn, profile, PROVIDER, "being-created", "s-admitted").unwrap();
    });
    set(&f, crate::session::Status::Idle, true).await;
    super::suggestions::sweep_auto_start(&f.state).await;
    held("with its task still queued");

    // Handed off to the agent, which has not reported the turn yet: the drain
    // cleared the task, and the row still reads the Idle from before it.
    {
        let mut instances = f.state.instances.write().await;
        let live = instances
            .iter_mut()
            .find(|i| i.id == "s-admitted")
            .expect("the Session is in the inventory");
        live.pending_initial_turn = None;
        live.idle_entered_at = Some(crate::time::Timestamp::now());
        live.arm_first_turn_handoff("admitted-turn");
        live.mark_first_turn_delivered();
    }
    super::suggestions::sweep_auto_start(&f.state).await;
    held("with its task just handed off");

    // The turn began: the Session's own status holds the slot.
    set(&f, crate::session::Status::Running, false).await;
    super::suggestions::sweep_auto_start(&f.state).await;
    held("while it runs");

    // The turn ended: the slot frees and the candidate is admitted. `b` is
    // unpublished so that a create which fails at once cannot hide a second
    // admission behind it.
    f.host.with_suggestions_db(|conn, profile| {
        conn.execute(
            "DELETE FROM suggestion_items WHERE profile = ?1 AND provider_id = ?2 AND item_id = 'b'",
            rusqlite::params![profile, PROVIDER],
        )
        .unwrap();
    });
    set(&f, crate::session::Status::Idle, false).await;
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(attempted(), 1, "the freed slot admits the candidate");
    let failure = f.host.with_suggestions_db(|conn, profile| {
        conn.query_row(
            "SELECT failure FROM suggestion_auto_started
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = 'a'",
            rusqlite::params![profile, PROVIDER],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .unwrap()
        .flatten()
    });
    assert!(
        failure
            .as_deref()
            .is_some_and(|failure| failure.starts_with("Auto start failed: ")),
        "{failure:?}"
    );
}

/// The in-flight limit is per Project: one at its limit holds its own
/// candidates and leaves another Project's alone.
#[tokio::test]
#[serial_test::serial]
async fn the_in_flight_limit_holds_one_project_and_not_another() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    let other = tempfile::tempdir().unwrap();
    projects::add(
        "default",
        ProjectScope::Global,
        Project::new(
            "other",
            other.path().to_string_lossy(),
            ProjectScope::Global,
        ),
        false,
    )
    .unwrap();
    for (id, key) in [("a", "acme/web"), ("b", "acme/other")] {
        f.seed_item(id, Some(key), "42");
    }
    let repo = f.repo.to_string_lossy().into_owned();
    let idle = other.path().to_string_lossy().into_owned();
    for (key, path) in [("acme/web", repo.clone()), ("acme/other", idle)] {
        f.call(
            Method::PUT,
            "/api/suggestions/mappings",
            json!({ "provider_id": PROVIDER, "mapping_key": key, "projects": [path] }),
        )
        .await;
    }
    // The Project path admission uses, which is what a start records.
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    let project = prepared["project"]["path"].as_str().unwrap().to_string();
    // An agent that does not exist makes every create fail the same way, which
    // keeps an admitted candidate apart from a held one.
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = store::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.agent = "no-such-agent".into();
        store::set_preset(conn, profile, PROVIDER, "assigned", &preset).unwrap();
        // An earlier pass auto started this kind in the first Project. Its item is
        // no longer published, and the Session runs in a worktree there, so only
        // the repo it was started from can key it.
        store::claim_link(
            conn,
            profile,
            PROVIDER,
            "gone-from-the-publication",
            store::Start {
                session_id: "s-running",
                via: store::StartedVia::Start(None),
                auto_start: Some(&store::AutoOrigin {
                    criterion: "assigned".into(),
                    project_path: project.clone(),
                }),
            },
            &|_| false,
        )
        .unwrap();
        store::settle_link(
            conn,
            profile,
            PROVIDER,
            "gone-from-the-publication",
            "s-running",
        )
        .unwrap();
    });
    let mut live = crate::session::Instance::new("running", "/tmp/aoe-worktree/running");
    live.id = "s-running".into();
    live.status = crate::session::Status::Running;
    live.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "b".into(),
        main_repo_path: project.clone(),
        managed_by_aoe: false,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    f.state.instances.write().await.push(live);
    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({
            "provider_id": PROVIDER,
            "criterion": "assigned",
            "enabled": true,
            "cap": 5,
            "in_flight": 1,
        }),
    )
    .await;

    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let items = items_by_id(&snapshot);
    let note = |id: &str| {
        items[id]["auto_note"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    assert!(
        note("a").contains("limit of 1 in flight in that Project"),
        "{}",
        note("a")
    );
    assert!(
        note("b").starts_with("Auto start failed: "),
        "the Project with a free slot still starts: {}",
        note("b")
    );
    let attributed: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_sessions", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(attributed, 1, "only the seeded Session is attributed");
}

/// A degraded reload reads part of the Session inventory at most. A sweep must
/// not take a Session it could not read for a gone one, nor start what the store
/// would refuse, which would spend the item's once-only attempt.
#[tokio::test]
#[serial_test::serial]
async fn auto_start_keeps_attribution_while_the_session_inventory_is_degraded() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    // The Project path admission uses, which is what a start records.
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    let project = prepared["project"]["path"].as_str().unwrap().to_string();
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = store::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.agent = "no-such-agent".into();
        store::set_preset(conn, profile, PROVIDER, "assigned", &preset).unwrap();
        store::set_auto_start(
            conn,
            profile,
            PROVIDER,
            "assigned",
            Some(store::AutoStart {
                cap: 5,
                in_flight: 1,
                retained: false,
            }),
        )
        .unwrap();
        store::claim_link(
            conn,
            profile,
            PROVIDER,
            "started-before-the-reload",
            store::Start {
                session_id: "s-unreadable",
                via: store::StartedVia::Start(None),
                auto_start: Some(&store::AutoOrigin {
                    criterion: "assigned".into(),
                    project_path: project.clone(),
                }),
            },
            &|_| false,
        )
        .unwrap();
        store::settle_link(
            conn,
            profile,
            PROVIDER,
            "started-before-the-reload",
            "s-unreadable",
        )
        .unwrap();
    });
    let count = |table: &str| -> i64 {
        f.host.with_suggestions_db(|conn, _| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        })
    };

    // The reload could not read the Session, so the inventory lacks it.
    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["default".to_string()],
    };
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(
        count("suggestion_auto_sessions"),
        1,
        "a missing Session is not a gone one while the inventory is incomplete"
    );
    assert_eq!(
        count("suggestion_auto_started"),
        0,
        "nothing is attempted while a create would be refused"
    );

    // The store reads again and the Session is back; the row never stopped
    // holding the Project.
    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
    let mut live = crate::session::Instance::new("running", "/tmp/aoe-worktree/running");
    live.id = "s-unreadable".into();
    live.status = crate::session::Status::Running;
    f.state.instances.write().await.push(live);
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(count("suggestion_auto_sessions"), 1, "the row is kept");
    assert_eq!(
        count("suggestion_auto_started"),
        0,
        "the Project is still at its limit, so nothing starts"
    );
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let note = items_by_id(&snapshot)["a"]["auto_note"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        note.contains("limit of 1 in flight in that Project"),
        "{note}"
    );
}

/// The sweep admits an item for one Project and reads the item again to create
/// it. A relink between the two must create nothing, and answer on a code of its
/// own so the sweep frees the attempt it claimed rather than spending it.
#[tokio::test]
#[serial_test::serial]
async fn an_auto_start_refuses_a_suggestion_whose_project_moved() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let body = serde_json::from_value(json!({
        "provider_id": PROVIDER,
        "id": "a",
    }))
    .unwrap();
    let response = super::suggestions::start_suggestion_with(
        &f.state,
        Ok(axum::Json(body)),
        Some(crate::plugin::suggestions::AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/somewhere/else".into(),
        }),
    )
    .await;
    let (status, answer) = super::suggestions::response_json(response).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "project_changed");
    assert!(f.state.instances.read().await.is_empty(), "nothing started");
    let linked: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_links", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(linked, 0, "and nothing took the item's link");
}

/// The sweep admits an item from one read of it and creates it from a later
/// one. A preset that turned on YOLO in between must not start an agent the
/// sweep was never allowed to start, though the Project is the same.
#[tokio::test]
#[serial_test::serial]
async fn an_auto_start_refuses_an_item_that_now_needs_the_user() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    let project = prepared["project"]["path"].as_str().unwrap().to_string();
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = store::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.yolo = true;
        store::set_preset(conn, profile, PROVIDER, "assigned", &preset).unwrap();
    });
    let body = serde_json::from_value(json!({
        "provider_id": PROVIDER,
        "id": "a",
    }))
    .unwrap();

    let response = super::suggestions::start_suggestion_with(
        &f.state,
        Ok(axum::Json(body)),
        Some(crate::plugin::suggestions::AutoOrigin {
            criterion: "assigned".into(),
            project_path: project,
        }),
    )
    .await;

    let (status, answer) = super::suggestions::response_json(response).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "eligibility_changed");
    assert_eq!(
        answer["message"],
        "its preset runs the agent in YOLO mode, which needs your approval"
    );
    assert!(f.state.instances.read().await.is_empty(), "nothing started");
}

/// The notes a pass writes are the whole set only when it swept every kind. A
/// pass that stopped on a partial inventory must leave them as they were.
#[tokio::test]
#[serial_test::serial]
async fn a_degraded_sweep_keeps_the_notes_a_healthy_pass_wrote() {
    let f = fixture();
    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({
            "provider_id": PROVIDER,
            "criterion": "assigned",
            "enabled": true,
            "cap": 1,
            "in_flight": 1,
        }),
    )
    .await;
    f.host.with_suggestions_db(|conn, profile| {
        conn.execute(
            "INSERT OR IGNORE INTO suggestion_provider_prefs (profile, provider_id, enabled)
             VALUES (?1, ?2, 1)",
            [profile, PROVIDER],
        )
        .unwrap();
        crate::plugin::suggestions::set_auto_skips(
            conn,
            profile,
            PROVIDER,
            &[(
                "a".to_string(),
                "Not auto started: the limit of 1 per refresh was reached".to_string(),
            )],
            true,
        )
        .unwrap();
    });
    let notes = || -> i64 {
        f.host.with_suggestions_db(|conn, _| {
            conn.query_row("SELECT COUNT(*) FROM suggestion_auto_skips", [], |r| {
                r.get(0)
            })
            .unwrap()
        })
    };

    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["default".to_string()],
    };
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(notes(), 1, "a partial inventory does not clear the notes");

    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(notes(), 0, "a complete pass replaces them with its own");
}

/// An attempt that stays spent after the item started needing the user records
/// its reason with the ledger row. The sweep has no candidate for the item on
/// the next full pass, so its skip note is pruned: without the recorded reason
/// the item would stay a suggestion with no explanation.
#[tokio::test]
#[serial_test::serial]
async fn a_spent_attempt_keeps_its_reason_through_a_second_full_sweep() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let note =
        "Not auto started: its preset runs the agent in YOLO mode, which needs your approval";
    f.host.with_suggestions_db(|conn, profile| {
        store::claim_auto(conn, profile, PROVIDER, "a").unwrap();
        store::fail_auto(conn, profile, PROVIDER, "a", note).unwrap();
    });

    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({
            "provider_id": PROVIDER,
            "criterion": "assigned",
            "enabled": true,
            "cap": 3,
            "in_flight": 3,
        }),
    )
    .await;
    for pass in 1..=2 {
        super::suggestions::sweep_auto_start(&f.state).await;
        let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
        assert_eq!(
            items_by_id(&snapshot)["a"]["auto_note"],
            note,
            "pass {pass}"
        );
    }
}

/// The sweep prunes attribution against the Session inventory, and a reload
/// merges that inventory before it publishes the health that clears it. A
/// sweep must wait for the reload rather than take a Session that merge is
/// momentarily missing for a gone one.
#[tokio::test]
#[serial_test::serial]
async fn a_sweep_leaves_attribution_alone_while_a_reload_is_publishing() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let (_, _, prepared) = f
        .call(
            Method::POST,
            "/api/suggestions/prepare",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    let project = prepared["project"]["path"].as_str().unwrap().to_string();
    f.host.with_suggestions_db(|conn, profile| {
        store::claim_link(
            conn,
            profile,
            PROVIDER,
            "started-before-the-reload",
            store::Start {
                session_id: "s-reloading",
                via: store::StartedVia::Start(None),
                auto_start: Some(&store::AutoOrigin {
                    criterion: "assigned".into(),
                    project_path: project.clone(),
                }),
            },
            &|_| false,
        )
        .unwrap();
        store::settle_link(
            conn,
            profile,
            PROVIDER,
            "started-before-the-reload",
            "s-reloading",
        )
        .unwrap();
    });
    f.call(
        Method::PUT,
        "/api/suggestions/auto-start",
        json!({
            "provider_id": PROVIDER,
            "criterion": "assigned",
            "enabled": true,
            "cap": 5,
            "in_flight": 1,
        }),
    )
    .await;
    let count = |table: &str| -> i64 {
        f.host.with_suggestions_db(|conn, _| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        })
    };

    // A reload holds the inventory it is merging and the health it publishes
    // after it, so a sweep that reached the prune waits on both.
    let merge = f.state.instances.write().await;
    let publication = f.state.publication.clone();
    let state = f.state.clone();
    let sweep = tokio::spawn(async move { super::suggestions::sweep_auto_start(&state).await });
    // The sweep holds the publication guard once it is inside the prune, which
    // is what a sweep that read the inventory on its own would not do.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while publication.try_write().is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the sweep reached the prune without the publication guard"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(
        count("suggestion_auto_sessions"),
        1,
        "a Session a publishing reload does not show yet is not a gone one"
    );

    // The reload could not read it, so it publishes degraded health.
    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["default".to_string()],
    };
    drop(merge);
    sweep.await.unwrap();
    assert_eq!(count("suggestion_auto_sessions"), 1, "the row is kept");

    // The inventory reads again and the Session is really gone.
    *f.state.canonical_health.write().await = crate::daemon::RuntimeHealth::Healthy;
    super::suggestions::sweep_auto_start(&f.state).await;
    assert_eq!(
        count("suggestion_auto_sessions"),
        0,
        "a complete inventory that lacks the Session frees its slot"
    );
}
