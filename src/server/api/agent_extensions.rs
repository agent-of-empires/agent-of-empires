//! Companion extension offer and decision endpoints. Every Client asks the
//! Daemon here, so the offer, the install and the recorded answer live in one
//! place instead of in the TUI alone (ADR 0003, ADR 0004).

use std::path::Path;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::{api_error, api_error_with_code_header, AppState};
use crate::daemon::{
    AgentExtensionAction, AgentExtensionDecision, AgentExtensionOffer, AgentExtensionOfferQuery,
    AgentExtensionOfferResponse,
};
use crate::plugin::companion_extension;
use crate::server::auth::AuthenticatedBrowserSession;
use crate::server::principal::Principal;

fn offer_view(extension: &companion_extension::Extension, is_update: bool) -> AgentExtensionOffer {
    AgentExtensionOffer {
        plugin_id: extension.plugin_id.clone(),
        plugin_version: extension.plugin_version.clone(),
        tool: extension.tool.clone(),
        display_name: extension.display_name.clone(),
        targets: extension
            .files
            .iter()
            .map(|file| extension.host_path(&file.target).display().to_string())
            .collect(),
        is_update,
    }
}

fn profile_or_served(profile: &str, state: &AppState) -> String {
    if profile.is_empty() {
        state.served_profile().to_string()
    } else {
        profile.to_string()
    }
}

/// `GET /api/plugins/agent-extensions/offer`: the companion extension to offer a
/// tool, or no offer. Reads only.
pub async fn agent_extension_offer(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AgentExtensionOfferQuery>,
) -> Response {
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let profile = profile_or_served(&query.profile, &state);
    if let Some(resp) = super::unknown_profile_response(&profile) {
        return resp;
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let mut config =
            crate::session::host_hook_disclosure_config_with_repo(&profile, Path::new(&query.path));
        if !query.path.is_empty() {
            if let Ok(Some(project)) = crate::session::projects::find_by_canonical_path_strict(
                &profile,
                Path::new(&query.path),
            ) {
                if let Some(tool) = project.overrides.default_tool {
                    config.session.default_tool = Some(tool);
                }
            }
        }
        let tool = crate::server::api::sessions::resolve_offer_tool(
            &query.tool,
            query.inherited_tool.as_deref(),
            &config,
        );
        let sandboxed = match query.sandbox {
            Some(sandboxed) => sandboxed,
            None => {
                super::sessions::default_sandbox(&profile, Path::new(&query.path)).unwrap_or(false)
            }
        };
        let Some(extension) =
            companion_extension::pending_offer(&tool, &config, &profile, sandboxed)
        else {
            return Ok(None);
        };
        let is_update = matches!(
            companion_extension::decided(&extension)?,
            Some(companion_extension::State::UpdateAvailable)
        );
        Ok::<_, anyhow::Error>(Some(offer_view(&extension, is_update)))
    })
    .await;
    match result {
        Ok(Ok(offer)) => Json(AgentExtensionOfferResponse { offer }).into_response(),
        Ok(Err(error)) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "companion_extension_error",
            format!("{error:#}"),
        ),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        ),
    }
}

/// `POST /api/plugins/agent-extensions/decision`: install the offered companion
/// extension, or record that the user skipped it.
pub async fn decide_agent_extension(
    State(state): State<Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    Json(body): Json<AgentExtensionDecision>,
) -> Response {
    if let Err(resp) =
        super::plugins::mutation_gate(&state, session.as_deref(), loopback.as_deref()).await
    {
        return resp;
    }
    let profile = profile_or_served(&body.profile, &state);
    if let Some(resp) = super::unknown_profile_response(&profile) {
        return resp;
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        decide(&body, &profile)
    })
    .await;
    match result {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Ok(Err(DecisionError::Busy)) => api_error_with_code_header(
            crate::daemon::ApiErrorCode::AgentExtensionBusy,
            "another plugin operation is running; inspect its outcome before retrying",
        ),
        Ok(Err(DecisionError::Refused(message))) => {
            api_error_with_code_header(crate::daemon::ApiErrorCode::AgentExtensionRefused, message)
        }
        Ok(Err(DecisionError::Other(error))) => api_error(
            StatusCode::BAD_REQUEST,
            "companion_extension_error",
            format!("{error:#}"),
        ),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        ),
    }
}

enum DecisionError {
    Busy,
    Refused(String),
    Other(anyhow::Error),
}

fn decide(body: &AgentExtensionDecision, profile: &str) -> Result<(), DecisionError> {
    let config =
        crate::session::host_hook_disclosure_config_with_repo(profile, Path::new(&body.path));
    let Some(extension) = companion_extension::offer(&body.tool, &config, profile) else {
        return Err(DecisionError::Refused(format!(
            "no active plugin offers a companion extension for {}; nothing changed",
            body.tool
        )));
    };
    let offered: Vec<String> = extension
        .files
        .iter()
        .map(|file| extension.host_path(&file.target).display().to_string())
        .collect();
    if extension.plugin_id != body.plugin_id
        || extension.plugin_version != body.plugin_version
        || extension.tool != body.tool
        || body.targets != offered
    {
        return Err(DecisionError::Refused(format!(
            "the companion extension offered for {} changed since the prompt opened; open a new Session to review it",
            body.tool
        )));
    }
    let outcome = match body.action {
        AgentExtensionAction::Install => companion_extension::install(&extension),
        AgentExtensionAction::Skip => companion_extension::skip(&extension),
    };
    match outcome {
        Ok(()) => Ok(()),
        Err(error) => {
            if error
                .chain()
                .any(|cause| cause.is::<companion_extension::ConflictRefusal>())
            {
                Err(DecisionError::Refused(format!("{error:#}")))
            } else if error
                .to_string()
                .contains("another plugin operation is running")
            {
                Err(DecisionError::Busy)
            } else {
                Err(DecisionError::Other(error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::{build_router_for_test, build_test_app_state};
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const SOURCE: &str = "extension/status.js";
    const FIRST: &str = "extensions/aoe-status.js";
    const SECOND: &str = "config/aoe.json";
    // Not in the sandbox config mount table, so the sandbox rule is visible.
    // No builtin alias appears in the tool name, so creation resolves it as this plugin's tool.
    const TOOL: &str = "acme-tui";

    struct Fixture {
        temp: tempfile::TempDir,
        _app: crate::session::test_support::AppDirGuard,
        _registry: crate::plugin::TestRegistryGuard,
    }

    /// A project directory plus an enabled plugin whose manifest the registry
    /// reads, with the extension sources in place.
    fn fixture(version: &str) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let app = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::create_profile("default").unwrap();
        let plugin_dir = temp.path().join("plugins/acme.omp");
        std::fs::create_dir_all(plugin_dir.join("extension")).unwrap();
        std::fs::write(plugin_dir.join(SOURCE), "v1").unwrap();
        std::fs::write(plugin_dir.join("aoe-plugin.toml"), manifest(version)).unwrap();
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(&manifest(version)).unwrap();
        let registry =
            crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: Some(plugin_dir),
                manifest_hash: String::new(),
                granted: true,
            }]);
        Fixture {
            temp,
            _app: app,
            _registry: registry,
        }
    }

    fn manifest(version: &str) -> String {
        format!(
            "id = \"acme.omp\"\nname = \"Acme\"\nversion = \"{version}\"\napi_version = 46\n\n\
             [[agent_integrations]]\ntool = \"{TOOL}\"\ndisplay_name = \"Acme\"\ncommand = \"{TOOL}\"\n\n\
             [agent_integrations.extension]\nconfig_dir = \".acme/agent\"\n\
             [[agent_integrations.extension.files]]\nsource = \"{SOURCE}\"\ntarget = \"{FIRST}\"\n\
             [[agent_integrations.extension.files]]\nsource = \"{SOURCE}\"\ntarget = \"{SECOND}\"\n"
        )
    }

    impl Fixture {
        fn project(&self) -> std::path::PathBuf {
            let project = self.temp.path().join("project");
            std::fs::create_dir_all(&project).unwrap();
            project
        }

        fn query(&self, sandbox: bool) -> String {
            format!(
                "/api/plugins/agent-extensions/offer?tool={TOOL}&profile=default&path={}&sandbox={sandbox}",
                self.project().display()
            )
        }

        fn target(&self, relative: &str) -> std::path::PathBuf {
            self.temp.path().join(".acme/agent").join(relative)
        }

        fn targets(&self) -> Vec<String> {
            let root = self.temp.path().canonicalize().unwrap();
            vec![
                root.join(".acme/agent").join(FIRST).display().to_string(),
                root.join(".acme/agent").join(SECOND).display().to_string(),
            ]
        }
    }

    async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, String) {
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn offer_of(body: &str) -> Option<AgentExtensionOffer> {
        let value: serde_json::Value = serde_json::from_str(body).unwrap();
        serde_json::from_value(value["offer"].clone()).ok()
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .method(Method::GET)
            .header("host", "127.0.0.1")
            .body(Body::empty())
            .unwrap()
    }

    fn decision(
        fixture: &Fixture,
        plugin_id: &str,
        version: &str,
        action: &str,
        path: &str,
    ) -> Request<Body> {
        decision_with_targets(fixture, plugin_id, version, action, path, fixture.targets())
    }

    fn decision_with_targets(
        _fixture: &Fixture,
        plugin_id: &str,
        version: &str,
        action: &str,
        path: &str,
        targets: Vec<String>,
    ) -> Request<Body> {
        Request::builder()
            .uri("/api/plugins/agent-extensions/decision")
            .method(Method::POST)
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "plugin_id": plugin_id,
                    "plugin_version": version,
                    "tool": TOOL,
                    "profile": "default",
                    "path": path,
                    "targets": targets,
                    "action": action,
                })
                .to_string(),
            ))
            .unwrap()
    }

    fn state_for_decision() -> Arc<AppState> {
        build_test_app_state(Vec::new())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_offer_answers_for_a_tool_a_plugin_claims_and_writes_nothing() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());

        let (status, body) = send(&app, get(&fixture.query(false))).await;

        assert_eq!(status, StatusCode::OK);
        let offer = offer_of(&body).expect("an offer");
        assert_eq!(offer.plugin_id, "acme.omp");
        assert_eq!(offer.plugin_version, "1.0.0");
        assert_eq!(offer.display_name, "Acme");
        assert!(!offer.is_update);
        let root = fixture.temp.path().canonicalize().unwrap();
        assert_eq!(
            offer.targets,
            vec![
                root.join(".acme/agent").join(FIRST).display().to_string(),
                root.join(".acme/agent").join(SECOND).display().to_string(),
            ]
        );
        assert!(!fixture.target(FIRST).exists(), "the offer writes nothing");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_offer_is_empty_for_an_unclaimed_tool_or_a_hidden_sandbox_mount() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());

        let (_, body) = send(&app, get(&fixture.query(true))).await;
        assert!(
            offer_of(&body).is_none(),
            "an unmounted sandbox is not offered"
        );

        let path = fixture.project();
        let (_, body) = send(
            &app,
            get(&format!(
                "/api/plugins/agent-extensions/offer?tool=claude&profile=default&path={}",
                path.display()
            )),
        )
        .await;
        assert!(offer_of(&body).is_none(), "no plugin claims claude");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_install_decision_writes_the_files_and_the_next_offer_is_empty() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());
        let path = fixture.project();

        let (status, _) = send(&app, get(&fixture.query(false))).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = send(
            &app,
            decision(
                &fixture,
                "acme.omp",
                "1.0.0",
                "install",
                &path.display().to_string(),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            std::fs::read_to_string(fixture.target(FIRST)).unwrap(),
            "v1"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.target(SECOND)).unwrap(),
            "v1"
        );
        let (_, body) = send(&app, get(&fixture.query(false))).await;
        assert!(
            offer_of(&body).is_none(),
            "an answered offer is not asked again"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_skip_decision_records_the_answer_and_a_stale_offer_is_refused() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());
        let path = fixture.project();
        let path = path.display().to_string();

        let (status, body) = send(
            &app,
            decision(&fixture, "acme.omp", "9.9.9", "install", &path),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("changed since the prompt opened"), "{body}");
        assert!(!fixture.target(FIRST).exists());

        let (status, body) =
            send(&app, decision(&fixture, "acme.omp", "1.0.0", "skip", &path)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!fixture.target(FIRST).exists());
        let (_, body) = send(&app, get(&fixture.query(false))).await;
        assert!(
            offer_of(&body).is_none(),
            "a skipped offer is not asked again"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_decision_for_a_file_the_user_owns_is_refused_without_writing() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());
        let path = fixture.project();
        std::fs::create_dir_all(fixture.target(FIRST).parent().unwrap()).unwrap();
        std::fs::write(fixture.target(FIRST), "mine").unwrap();

        let (status, body) = send(
            &app,
            decision(
                &fixture,
                "acme.omp",
                "1.0.0",
                "install",
                &path.display().to_string(),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("left it untouched"), "{body}");
        assert_eq!(
            std::fs::read_to_string(fixture.target(FIRST)).unwrap(),
            "mine"
        );
        assert!(!fixture.target(SECOND).exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_decision_whose_targets_changed_is_refused_without_writing() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());
        let path = fixture.project().display().to_string();
        let mut changed = fixture.targets();
        changed[0] = fixture
            .temp
            .path()
            .join("elsewhere.js")
            .display()
            .to_string();

        let (status, body) = send(
            &app,
            decision_with_targets(&fixture, "acme.omp", "1.0.0", "install", &path, changed),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("changed since the prompt opened"), "{body}");
        assert!(!fixture.target(FIRST).exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_empty_tool_is_resolved_to_the_profile_default_for_the_offer() {
        let fixture = fixture("1.0.0");
        crate::session::config::profile_config::update_profile_config("default", |config| {
            config
                .overrides
                .insert("session".to_string(), json!({ "default_tool": TOOL }));
            Ok(())
        })
        .unwrap();
        let app = build_router_for_test(state_for_decision());

        let (status, body) = send(
            &app,
            get(&format!(
                "/api/plugins/agent-extensions/offer?tool=&profile=default&path={}&sandbox=false",
                fixture.project().display()
            )),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let offer = offer_of(&body).expect("an offer");
        assert_eq!(offer.tool, TOOL);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unknown_profile_is_refused_before_it_can_select_a_config() {
        let fixture = fixture("1.0.0");
        let app = build_router_for_test(state_for_decision());

        let (status, body) = send(
            &app,
            get(&format!(
                "/api/plugins/agent-extensions/offer?tool={TOOL}&profile=../../evil&path={}&sandbox=false",
                fixture.project().display()
            )),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("profile_not_found"), "{body}");
    }
}
