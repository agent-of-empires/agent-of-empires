//! HTTP contract of the `/api/suggestions` handlers through the real router:
//! status, error code, query decoding and response shape. Store logic is
//! covered in `plugin::suggestions`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::plugin::host::PluginHost;
use crate::plugin::suggestions::test_support::{register_provider, PROVIDER};
use crate::session::projects::{self, Project, ProjectScope};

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

fn fixture() -> Fixture {
    fixture_with(Vec::new(), false)
}

fn fixture_with(prior: Vec<crate::session::Instance>, cityhall: bool) -> Fixture {
    fixture_with_flags(prior, cityhall, false)
}

fn fixture_with_flags(
    prior: Vec<crate::session::Instance>,
    cityhall: bool,
    read_only: bool,
) -> Fixture {
    fixture_with_profile(prior, cityhall, read_only, "default")
}

fn fixture_with_profile(
    prior: Vec<crate::session::Instance>,
    cityhall: bool,
    read_only: bool,
    host_profile: &str,
) -> Fixture {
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
        host_profile,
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
                state.read_only = read_only;
            }
        },
    );
    host.set_suggestions_rpc(Arc::new(crate::server::api::SuggestionRpc::new(
        Arc::downgrade(&state),
    )));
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
        let response = self.response(method, uri, body).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let code = body["error"].as_str().unwrap_or_default().to_string();
        (status, code, body)
    }

    async fn response(&self, method: Method, uri: &str, body: Value) -> axum::response::Response {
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
        self.app.clone().oneshot(request).await.unwrap()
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
        crate::plugin::suggestions::settle_link(conn, profile, PROVIDER, session_id).unwrap();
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

fn preset_body(criterion: &str, agent: &str, prompt: Value) -> Value {
    json!({ "provider_id": PROVIDER, "criterion": criterion, "preset": {
        "agent": agent, "view": "terminal", "worktree": false, "sandbox": true,
        "yolo": true, "prompt": prompt } })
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

fn set_suggestion_test_profile(profile: &str) {
    crate::session::update_config(|config| config.default_profile = profile.into()).unwrap();
}

/// Occupy the only blocking thread until the router has started the request.
async fn switch_profile_during_request(
    f: &Fixture,
    method: Method,
    uri: &str,
    body: Value,
) -> axum::response::Response {
    set_suggestion_test_profile("default");
    assert_eq!(f.host.suggestions_profile(), "default");
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let blocker = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        let _ = blocked.recv();
    });
    ready.await.unwrap();
    let mut stale = Box::pin(f.response(method, uri, body));
    assert!(futures_util::poll!(stale.as_mut()).is_pending());
    set_suggestion_test_profile("other");
    release.send(()).unwrap();
    blocker.await.unwrap();
    stale.await
}

async fn assert_profile_conflict(path: &str, refused: axum::response::Response) {
    use crate::daemon::{ApiErrorCode, ERROR_CODE_HEADER};
    let code = ApiErrorCode::ProfileMismatch;
    assert_eq!(refused.status(), StatusCode::CONFLICT, "{path}");
    assert_eq!(
        refused.headers()[ERROR_CODE_HEADER],
        code.as_str(),
        "{path}"
    );
    let (_, body) = super::suggestions::response_json(refused).await.unwrap();
    assert_eq!(body["error"], code.as_str());
}

#[test]
#[serial_test::serial]
fn settings_actions_check_the_profile_used_by_blocking_work() {
    const OTHER_PROVIDER_ERROR: &str = "Repair required for the other profile";

    fn provider(body: &Value) -> &Value {
        body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == PROVIDER)
            .unwrap()
    }

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let f = fixture_with_profile(Vec::new(), false, false, "");
            let snapshot = || async {
                let (status, _, body) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["profile"], "other");
                body
            };
            set_suggestion_test_profile("default");
            let (status, _, default) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{default}");
            assert_eq!(default["profile"], "default");
            assert!(provider(&default).get("error").is_none());

            set_suggestion_test_profile("other");
            f.host.with_suggestions_db(|conn, profile| {
                conn.execute(
                    "INSERT INTO suggestion_providers (profile, provider_id, error, updated_at) VALUES (?1, ?2, ?3, 1)",
                    [profile, PROVIDER, OTHER_PROVIDER_ERROR],
                ).unwrap();
                conn.execute(
                    "INSERT INTO suggestion_fixes (profile, provider_id, label, method) VALUES (?1, ?2, 'Repair other', 'suggestions.fix.other')",
                    [profile, PROVIDER],
                ).unwrap();
            });
            let before = snapshot().await;
            let mut order = before["prefs"]["provider_order"]
                .as_array()
                .unwrap()
                .clone();
            let mut patch = json!({
                "expected_profile": "default",
                "homepage": false,
                "sidebar": true,
                "refresh_minutes": 30,
                "show_source_ref": false,
                "provider_move": { "id": order[0], "neighbor": order[1], "after": true },
                "provider_enabled": { (PROVIDER): true },
            });

            let mut source = json!({
                "expected_profile": "default", "provider_id": PROVIDER,
                "criterion": "assigned", "enabled": false,
            });
            let mut repair = json!({ "expected_profile": "default", "provider_id": PROVIDER });
            for (method, path, body) in [
                (Method::PATCH, "/api/suggestions/prefs", patch.clone()),
                (Method::GET, "/api/suggestions?expected_profile=default", Value::Null),
                (Method::PATCH, "/api/suggestions/sources", source.clone()),
                (Method::POST, "/api/suggestions/fix", repair.clone()),
            ] {
                assert_profile_conflict(path, switch_profile_during_request(&f, method, path, body).await).await;
            }
            // A stale request gets a typed conflict even if its target no longer
            // exists. With the current profile, the same target fails validation.
            for (method, path, mut body, expected_status, expected_code) in [
                (
                    Method::PATCH,
                    "/api/suggestions/sources",
                    json!({
                        "expected_profile": "default", "provider_id": "missing-provider",
                        "criterion": "assigned", "enabled": false,
                    }),
                    StatusCode::NOT_FOUND,
                    "unknown_provider",
                ),
                (
                    Method::PATCH,
                    "/api/suggestions/sources",
                    json!({
                        "expected_profile": "default", "provider_id": PROVIDER,
                        "criterion": "missing-criterion", "enabled": false,
                    }),
                    StatusCode::BAD_REQUEST,
                    "validation_failed",
                ),
                (
                    Method::POST,
                    "/api/suggestions/fix",
                    json!({ "expected_profile": "default", "provider_id": "missing-provider" }),
                    StatusCode::NOT_FOUND,
                    "unknown_provider",
                ),
            ] {
                let refused =
                    switch_profile_during_request(&f, method.clone(), path, body.clone()).await;
                assert_profile_conflict(path, refused).await;

                body["expected_profile"] = json!("other");
                let (status, code, body) = f.call(method, path, body).await;
                assert_eq!(
                    (status, code.as_str()),
                    (expected_status, expected_code),
                    "{path}: {body}"
                );
            }
            // Legacy reads still work and report the Profile that provided the data.
            let (status, raced) = super::suggestions::response_json(
                switch_profile_during_request(&f, Method::GET, "/api/suggestions", Value::Null).await,
            ).await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(raced["profile"], "other");
            assert_eq!(provider(&raced)["error"], OTHER_PROVIDER_ERROR);
            assert_eq!(raced["providers"], before["providers"]);
            let after = snapshot().await;
            assert_eq!(after["prefs"], before["prefs"]);
            assert_eq!(after["providers"], before["providers"]);

            for (method, path, body) in [
                (Method::GET, "/api/suggestions?expected_profile=other", Value::Null),
                (Method::PATCH, "/api/suggestions/sources", {
                    source["expected_profile"] = json!("other"); source
                }),
                (Method::POST, "/api/suggestions/fix", {
                    repair["expected_profile"] = json!("other"); repair
                }),
            ] {
                let (status, _, body) = f.call(method, path, body).await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
            }
            patch["expected_profile"] = json!("other");
            let (status, _, body) = f.call(Method::PATCH, "/api/suggestions/prefs", patch).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["ok"], true);
            let after = snapshot().await;
            order.swap(0, 1);
            assert_eq!(
                after["prefs"],
                json!({
                    "homepage": false, "sidebar": true, "refresh_minutes": 30,
                    "show_source_ref": false, "provider_order": order,
                })
            );
            assert_eq!(provider(&after)["enabled"], true);
            assert_eq!(provider(&after)["sources"][0]["enabled"], false);
        });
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

/// Two non-worktree items of one batch for one Project run one after the other.
#[tokio::test]
#[serial_test::serial]
async fn a_batch_item_waits_for_the_project_another_item_holds() {
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    f.call(
        Method::PUT,
        "/api/suggestions/mappings",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await;
    let batch = super::suggestions::BatchStart {
        requested: std::time::Instant::now(),
        locks: Default::default(),
    };
    let held = super::suggestions::project_dir_guard(&batch.locks, &repo).await;
    let body = serde_json::from_value(json!({ "provider_id": PROVIDER, "id": "a" })).unwrap();
    let (state, second) = (f.state.clone(), batch.clone());
    let start = tokio::spawn(async move {
        super::suggestions::start_suggestion_with(
            &state,
            Ok(axum::Json(body)),
            None,
            Some(second),
            None,
        )
        .await
    });
    // The map and the guard hold the lock; a third owner is the waiting item.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while Arc::strong_count(batch.locks.lock().unwrap().values().next().unwrap()) < 3 {
        assert!(
            !start.is_finished(),
            "the item ran while the Project was held"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the item never waited"
        );
        tokio::task::yield_now().await;
    }
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(10), start)
        .await
        .expect("the item runs once the Project is free")
        .unwrap();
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
    assert_eq!(body["auto_start"], json!({ "cap": 3, "in_flight": 3 }));

    // No project is linked to the repo: it stays a suggestion and says why.
    f.seed_item("a", Some("acme/web"), "42");
    super::suggestions::sweep_auto_start(&f.state).await;
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    assert_eq!(
        snapshot["providers"][0]["sources"][0]["auto_start"],
        json!({ "cap": 3, "in_flight": 3 })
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
async fn auto_start_does_not_skip_a_preset_with_a_custom_prompt() {
    // A preset saved before the prompt-grant enforcement (inserted straight
    // into the store) keeps its automation: the sweep attempts the item rather
    // than skipping it for its prompt.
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
        preset.agent = "no-such-agent".into();
        preset.prompt = Some("Do {repo}".into());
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
    assert!(
        note.starts_with("Auto start failed: "),
        "attempted, not skipped for its prompt: {note}"
    );
    assert!(!note.contains("prompt"), "{note}");
    let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(attempted, 1);
}

#[tokio::test]
#[serial_test::serial]
async fn auto_start_does_not_skip_an_intentionally_empty_prompt() {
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
        preset.agent = "no-such-agent".into();
        preset.prompt = Some(String::new());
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
    let attempted: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_started", [], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(attempted, 1);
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
    f.seed_item("being-created", Some("acme/web"), "43");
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
                    attempt: None,
                    occurrence: None,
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
        store::settle_link(conn, profile, PROVIDER, "s-admitted").unwrap();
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

/// A degraded reload reads part of the Session inventory at most. A sweep must
/// not take a Session it could not read for a gone one, nor start what the store
/// would refuse, which would spend the item's once-only attempt.
#[tokio::test]
#[serial_test::serial]
async fn auto_start_keeps_attribution_while_the_session_inventory_is_degraded() {
    use crate::plugin::suggestions as store;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    f.seed_item("started-before-the-reload", Some("acme/web"), "43");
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
                    attempt: None,
                    occurrence: None,
                }),
            },
            &|_| false,
        )
        .unwrap();
        store::settle_link(conn, profile, PROVIDER, "s-unreadable").unwrap();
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
            attempt: None,
            occurrence: None,
        }),
        None,
        None,
    )
    .await;
    let (status, answer) = super::suggestions::response_json(response).await.unwrap();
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
            attempt: None,
            occurrence: None,
        }),
        None,
        None,
    )
    .await;

    let (status, answer) = super::suggestions::response_json(response).await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "eligibility_changed");
    assert_eq!(
        answer["message"],
        "its preset runs the agent in YOLO mode, which needs your approval"
    );
    assert!(f.state.instances.read().await.is_empty(), "nothing started");
}

fn worker_ctx(caps: &[&str]) -> crate::plugin::host_api::PluginRpcContext {
    crate::plugin::host_api::PluginRpcContext {
        plugin_id: "suggested-sessions".into(),
        granted_capabilities: caps.iter().map(|cap| cap.to_string()).collect(),
        ui_contributions: Default::default(),
        deep_link_pages: Default::default(),
        ui_generation: 0,
        suggestions_spec: None,
    }
}

async fn call_rpc(
    state: &Arc<crate::server::state::AppState>,
    ctx: &crate::plugin::host_api::PluginRpcContext,
    method: &str,
    params: Value,
) -> Result<Value, crate::plugin::host_api::DispatchError> {
    super::suggestions::dispatch_from_worker(state, ctx, method, &params).await
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_provider_move_requires_api_76_without_changing_legacy_prefs() {
    use crate::plugin::suggestions_rpc::{CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE};

    let f = fixture();
    let mut ctx = worker_ctx(&[CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE]);
    ctx.plugin_id = PROVIDER.into();
    let path = crate::plugin::plugins_dir()
        .unwrap()
        .join(PROVIDER)
        .join("aoe-plugin.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let snapshot = call_rpc(&f.state, &ctx, "suggestions.get", json!({}))
        .await
        .unwrap();
    let mut order = snapshot["prefs"]["provider_order"]
        .as_array()
        .unwrap()
        .clone();
    order.reverse();
    let mut moved = order.clone();
    moved.swap(0, 1);

    for api_version in [75, 76] {
        let manifest =
            manifest.replace("api_version = 23", &format!("api_version = {api_version}"));
        std::fs::write(&path, &manifest).unwrap();
        crate::session::update_config(|config| {
            config
                .plugins
                .get_mut(PROVIDER)
                .unwrap()
                .grant
                .as_mut()
                .unwrap()
                .manifest_hash = aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes());
        })
        .unwrap();
        crate::plugin::reload_registry();
        let legacy = json!({
            "expected_profile": "default",
            "homepage": false,
            "sidebar": true,
            "refresh_minutes": 30,
            "show_source_ref": false,
            "provider_order": order,
            "provider_enabled": { (PROVIDER): true },
        });
        call_rpc(&f.state, &ctx, "suggestions.prefs.set", legacy)
            .await
            .unwrap();
        let before = call_rpc(&f.state, &ctx, "suggestions.get", json!({}))
            .await
            .unwrap();
        assert_eq!(before["prefs"]["homepage"], false);
        assert_eq!(before["prefs"]["sidebar"], true);
        assert_eq!(before["prefs"]["refresh_minutes"], 30);
        assert_eq!(before["prefs"]["show_source_ref"], false);
        assert_eq!(before["prefs"]["provider_order"], json!(order));
        assert_eq!(
            before["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|provider| provider["id"] == PROVIDER)
                .unwrap()["enabled"],
            true
        );
        let patch = json!({
            "homepage": true,
            "provider_move": { "id": order[0], "neighbor": order[1], "after": true },
        });
        let result = call_rpc(&f.state, &ctx, "suggestions.prefs.set", patch.clone()).await;
        let after = call_rpc(&f.state, &ctx, "suggestions.get", json!({}))
            .await
            .unwrap();
        if api_version == 75 {
            let error = result.unwrap_err();
            assert_eq!(error.code, crate::plugin::protocol::codes::INVALID_PARAMS);
            assert_eq!(error.message, "provider_move requires api_version >= 76");
            assert_eq!(after["prefs"], before["prefs"]);
            assert_eq!(after["providers"], before["providers"]);

            let (status, _, body) = f.call(Method::PATCH, "/api/suggestions/prefs", patch).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let after_http = call_rpc(&f.state, &ctx, "suggestions.get", json!({}))
                .await
                .unwrap();
            assert_eq!(after_http["prefs"]["provider_order"], json!(moved));
        } else {
            assert_eq!(result.unwrap()["ok"], true);
            assert_eq!(after["prefs"]["homepage"], true);
            assert_eq!(after["prefs"]["provider_order"], json!(moved));
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_round_trips_suggestion_data_and_actions() {
    use crate::plugin::suggestions_rpc::{CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE};
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let read = worker_ctx(&[CAP_SUGGESTIONS_READ]);
    let write = worker_ctx(&[CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE]);

    let err = call_rpc(&f.state, &worker_ctx(&[]), "suggestions.get", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::FORBIDDEN);
    let err = call_rpc(
        &f.state,
        &read,
        "suggestions.dismiss",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::FORBIDDEN);

    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["items"][0]["id"], "a");
    assert!(snapshot["links"].is_array());
    assert!(snapshot["mappings"].is_array());
    assert_eq!(snapshot["items"][0]["resolved_project"], Value::Null);

    let repo = f.repo.to_string_lossy().to_string();
    call_rpc(
        &f.state,
        &write,
        "suggestions.mapping.set",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await
    .unwrap();
    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["items"][0]["resolved_project"]["name"], "repo");
    assert_eq!(snapshot["mappings"][0]["mapping_key"], "acme/web");
    let prefill = call_rpc(
        &f.state,
        &read,
        "suggestions.prepare",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap();
    assert_eq!(prefill["title"], "Fix #42");
    assert_eq!(prefill["project"]["name"], "repo");
    let deleted = call_rpc(
        &f.state,
        &write,
        "suggestions.mapping.delete",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web" }),
    )
    .await
    .unwrap();
    assert_eq!(deleted["deleted"], true);

    let trigger = snapshot["items"][0]["trigger"]
        .as_str()
        .unwrap()
        .to_string();
    let dismissed = call_rpc(
        &f.state,
        &write,
        "suggestions.dismiss",
        json!({ "provider_id": PROVIDER, "id": "a", "scope": "trigger", "trigger": trigger }),
    )
    .await
    .unwrap();
    assert_eq!(dismissed["ok"], true);
    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["items"][0]["dismissed"], true);
    let stale = call_rpc(
        &f.state,
        &write,
        "suggestions.dismiss",
        json!({ "provider_id": PROVIDER, "id": "a", "scope": "trigger", "trigger": "old" }),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.data.unwrap()["kind"], "stale_suggestion");
    call_rpc(
        &f.state,
        &write,
        "suggestions.restore",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap();

    call_rpc(
        &f.state,
        &write,
        "suggestions.source.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": false }),
    )
    .await
    .unwrap();
    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert!(snapshot["items"].as_array().unwrap().is_empty());
    call_rpc(
        &f.state,
        &write,
        "suggestions.source.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "enabled": true }),
    )
    .await
    .unwrap();

    call_rpc(
        &f.state,
        &write,
        "suggestions.prefs.set",
        json!({ "homepage": false }),
    )
    .await
    .unwrap();
    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["prefs"]["homepage"], false);

    let preset = json!({ "agent": "claude", "view": "terminal", "worktree": false,
        "sandbox": false, "yolo": false, "prompt": null });
    call_rpc(
        &f.state,
        &write,
        "suggestions.preset.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "preset": preset }),
    )
    .await
    .unwrap();
    let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["providers"][0]["sources"][0]["customized"], true);
    let reset = call_rpc(
        &f.state,
        &write,
        "suggestions.preset.reset",
        json!({ "provider_id": PROVIDER, "criterion": "assigned" }),
    )
    .await
    .unwrap();
    assert_eq!(reset, json!({}));

    let projects = call_rpc(&f.state, &read, "suggestions.projects", json!({}))
        .await
        .unwrap();
    assert_eq!(projects["projects"][0]["name"], "repo");
    assert!(projects["projects"][0].get("origin").is_some());

    for method in ["suggestions.refresh", "suggestions.checks.run"] {
        let out = call_rpc(&f.state, &write, method, json!({})).await.unwrap();
        assert_eq!(out["ok"], true, "{method}");
    }
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.fix",
        json!({ "provider_id": PROVIDER }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.data.unwrap()["kind"], "validation_failed");
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_start_refuses_without_project_or_outside_normal_mode() {
    use crate::plugin::suggestions_rpc::CAP_SUGGESTIONS_WRITE;
    let write = worker_ctx(&[CAP_SUGGESTIONS_WRITE]);

    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.data.unwrap()["kind"], "no_project");

    for (cityhall, read_only, kind) in [(true, false, "cityhall_mode"), (false, true, "read_only")]
    {
        let f = fixture_with_flags(Vec::new(), cityhall, read_only);
        f.seed_item("a", Some("acme/web"), "42");
        let err = call_rpc(
            &f.state,
            &write,
            "suggestions.start",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            crate::plugin::protocol::codes::FORBIDDEN,
            "{kind}"
        );
        assert_eq!(err.data.unwrap()["kind"], kind);
        let err = call_rpc(&f.state, &write, "suggestions.refresh", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err.data.unwrap()["kind"], kind, "refresh in {kind}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_start_refuses_hooks_approval_and_needs_unattended_grant_for_yolo() {
    use crate::plugin::session_rpc::CAP_SESSION_PROMPT;
    use crate::plugin::suggestions_rpc::CAP_SUGGESTIONS_WRITE;
    use crate::server::plugin_session_api::CAP_SESSION_UNATTENDED;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    let write = worker_ctx(&[CAP_SUGGESTIONS_WRITE]);
    call_rpc(
        &f.state,
        &write,
        "suggestions.mapping.set",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await
    .unwrap();
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    let write = worker_ctx(&[CAP_SUGGESTIONS_WRITE, CAP_SESSION_PROMPT]);
    let preset = |yolo: bool| {
        json!({ "agent": "claude", "view": "terminal", "worktree": false,
            "sandbox": false, "yolo": yolo, "prompt": null })
    };
    call_rpc(
        &f.state,
        &write,
        "suggestions.preset.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "preset": preset(false) }),
    )
    .await
    .unwrap();

    // A worker cannot approve the hooks review it receives.
    let fingerprint = call_rpc(
        &f.state,
        &write,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err()
    .data
    .unwrap()["review_fingerprint"]
        .clone();
    for params in [
        json!({ "provider_id": PROVIDER, "id": "a", "approve_hooks": true, "review_fingerprint": fingerprint }),
        json!({ "provider_id": PROVIDER, "id": "a", "review_fingerprint": fingerprint }),
    ] {
        let err = call_rpc(&f.state, &write, "suggestions.start", params)
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::plugin::protocol::codes::FORBIDDEN);
        assert_eq!(err.data.unwrap()["kind"], "hooks_user_approval");
    }

    // A YOLO preset starts an unattended Session, which needs session.unattended.
    call_rpc(
        &f.state,
        &write,
        "suggestions.preset.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "preset": preset(true) }),
    )
    .await
    .unwrap();
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::POLICY_DENIED);
    let data = err.data.unwrap();
    assert_eq!(data["kind"], "unattended_grant_required");
    assert_eq!(data["required_capability"], CAP_SESSION_UNATTENDED);
    let granted = worker_ctx(&[
        CAP_SUGGESTIONS_WRITE,
        CAP_SESSION_PROMPT,
        CAP_SESSION_UNATTENDED,
    ]);
    let err = call_rpc(
        &f.state,
        &granted,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.data.unwrap()["kind"], "hooks_need_trust");
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_preset_set_requires_prompt_grant_for_a_prompt() {
    use crate::plugin::session_rpc::CAP_SESSION_PROMPT;
    use crate::plugin::suggestions_rpc::CAP_SUGGESTIONS_WRITE;
    let f = fixture();
    let write = worker_ctx(&[CAP_SUGGESTIONS_WRITE]);
    let preset = json!({ "agent": "claude", "view": "terminal", "worktree": false,
        "sandbox": false, "yolo": false, "prompt": "Do it" });
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.preset.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "preset": preset }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::POLICY_DENIED);
    let data = err.data.unwrap();
    assert_eq!(data["kind"], "prompt_grant_required");
    assert_eq!(data["required_capability"], CAP_SESSION_PROMPT);
    let granted = worker_ctx(&[CAP_SUGGESTIONS_WRITE, CAP_SESSION_PROMPT]);
    call_rpc(
        &f.state,
        &granted,
        "suggestions.preset.set",
        json!({ "provider_id": PROVIDER, "criterion": "assigned", "preset": preset }),
    )
    .await
    .unwrap();
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_start_requires_prompt_grant_for_initial_prompt() {
    use crate::plugin::suggestions_rpc::CAP_SUGGESTIONS_WRITE;
    let f = fixture();
    f.seed_item("a", Some("acme/web"), "42");
    let repo = f.repo.to_string_lossy().into_owned();
    let write = worker_ctx(&[CAP_SUGGESTIONS_WRITE]);
    call_rpc(
        &f.state,
        &write,
        "suggestions.mapping.set",
        json!({ "provider_id": PROVIDER, "mapping_key": "acme/web", "projects": [repo] }),
    )
    .await
    .unwrap();
    std::fs::create_dir_all(f.repo.join(".agent-of-empires")).unwrap();
    std::fs::write(
        f.repo.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"npm ci\"]\n",
    )
    .unwrap();
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::POLICY_DENIED);
    let data = err.data.unwrap();
    assert_eq!(data["kind"], "prompt_grant_required");
    let granted = worker_ctx(&[
        CAP_SUGGESTIONS_WRITE,
        crate::plugin::session_rpc::CAP_SESSION_PROMPT,
    ]);
    let err = call_rpc(
        &f.state,
        &granted,
        "suggestions.start",
        json!({ "provider_id": PROVIDER, "id": "a" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.data.unwrap()["kind"], "hooks_need_trust");
}

#[tokio::test]
#[serial_test::serial]
async fn worker_rpc_rejects_unknown_params_and_profile_mismatch() {
    use crate::plugin::suggestions_rpc::{CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE};
    let f = fixture();
    let read = worker_ctx(&[CAP_SUGGESTIONS_READ]);
    let write = worker_ctx(&[CAP_SUGGESTIONS_READ, CAP_SUGGESTIONS_WRITE]);
    // A misspelled selector must fail, not refresh every provider.
    let err = call_rpc(
        &f.state,
        &write,
        "suggestions.refresh",
        json!({ "providerId": PROVIDER }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, crate::plugin::protocol::codes::INVALID_PARAMS);
    for (method, ctx, params) in [
        (
            "suggestions.get",
            &read,
            json!({ "expected_profile": "other" }),
        ),
        (
            "suggestions.projects",
            &read,
            json!({ "expected_profile": "other" }),
        ),
        (
            "suggestions.refresh",
            &write,
            json!({ "expected_profile": "other" }),
        ),
        (
            "suggestions.checks.run",
            &write,
            json!({ "expected_profile": "other" }),
        ),
        (
            "suggestions.fix",
            &write,
            json!({ "provider_id": PROVIDER, "expected_profile": "other" }),
        ),
    ] {
        let err = call_rpc(&f.state, ctx, method, params).await.unwrap_err();
        assert_eq!(
            err.code,
            crate::plugin::protocol::codes::CONFLICT,
            "{method}"
        );
        assert_eq!(err.data.unwrap()["kind"], "profile_mismatch", "{method}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn worker_get_hides_terminal_session_links_in_cityhall() {
    use crate::plugin::suggestions_rpc::CAP_SUGGESTIONS_READ;
    let mut terminal = crate::session::Instance::new("terminal", "/tmp/x");
    terminal.source_profile = "default".into();
    for (cityhall, expected) in [(false, 1usize), (true, 0usize)] {
        let f = fixture_with(vec![terminal.clone()], cityhall);
        f.seed_item("a", Some("acme/web"), "42");
        link_session_on(&f.host, "a", &terminal.id);
        let read = worker_ctx(&[CAP_SUGGESTIONS_READ]);
        let snapshot = call_rpc(&f.state, &read, "suggestions.get", json!({}))
            .await
            .unwrap();
        assert_eq!(
            snapshot["links"].as_array().unwrap().len(),
            expected,
            "cityhall={cityhall}: {snapshot}"
        );
    }
}

/// The sweep selected one occurrence; a publish that replaces the item at the
/// same id before the start must leave nothing started.
#[tokio::test]
#[serial_test::serial]
async fn an_auto_start_refuses_a_replaced_occurrence() {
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
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let occurrence = items_by_id(&snapshot)["a"]["trigger"]
        .as_str()
        .unwrap()
        .to_string();
    // A publish replaces the occurrence at the same id.
    f.seed_item("a", Some("acme/web"), "99");
    let body = serde_json::from_value(json!({ "provider_id": PROVIDER, "id": "a" })).unwrap();
    let response = super::suggestions::start_suggestion_with(
        &f.state,
        Ok(axum::Json(body)),
        Some(crate::plugin::suggestions::AutoOrigin {
            criterion: "assigned".into(),
            project_path: project,
            attempt: None,
            occurrence: Some(occurrence),
        }),
        None,
        None,
    )
    .await;
    let (status, answer) = super::suggestions::response_json(response).await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "stale_suggestion");
    assert!(f.state.instances.read().await.is_empty(), "nothing started");
}

/// A dismissal that arrives after the sweep read the item must still refuse the
/// link claim, and the refused start must create neither a link nor a Session.
#[tokio::test]
#[serial_test::serial]
async fn an_auto_start_refuses_a_dismissed_suggestion() {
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
    let (_, _, snapshot) = f.call(Method::GET, "/api/suggestions", Value::Null).await;
    let occurrence = items_by_id(&snapshot)["a"]["trigger"]
        .as_str()
        .unwrap()
        .to_string();
    f.host.with_suggestions_db(|conn, profile| {
        let mut preset = crate::plugin::suggestions::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(profile),
        );
        preset.agent = "claude".into();
        preset.view = crate::plugin::suggestions::PresetView::Terminal;
        crate::plugin::suggestions::set_preset(conn, profile, PROVIDER, "assigned", &preset)
            .unwrap();
    });
    let (status, _, _) = f
        .call(
            Method::POST,
            "/api/suggestions/dismiss",
            json!({ "provider_id": PROVIDER, "id": "a" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let body = serde_json::from_value(json!({ "provider_id": PROVIDER, "id": "a" })).unwrap();
    let response = super::suggestions::start_suggestion_with(
        &f.state,
        Ok(axum::Json(body)),
        Some(crate::plugin::suggestions::AutoOrigin {
            criterion: "assigned".into(),
            project_path: project,
            attempt: None,
            occurrence: Some(occurrence),
        }),
        None,
        None,
    )
    .await;
    let (status, answer) = super::suggestions::response_json(response).await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "stale_suggestion", "{answer}");
    assert!(
        f.state.instances.read().await.is_empty(),
        "no Session was created"
    );
    let linked: i64 = f.host.with_suggestions_db(|conn, _| {
        conn.query_row("SELECT COUNT(*) FROM suggestion_links", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(linked, 0, "no link was created");
}
