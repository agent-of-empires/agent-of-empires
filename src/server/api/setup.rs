//! First-run state, shared by the dashboard and the TUI welcome. `state.toml` records the
//! first session's folder and whether first run was finished or deferred; finishing or
//! deferring on either surface ends first run on both.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};

use super::{api_error, AppState};
use crate::session::config::AppStateConfig;

#[derive(Debug, Serialize, Deserialize)]
pub struct SetupStatus {
    pub finished: bool,
    pub deferred: bool,
    /// Where the first session starts, from the TUI welcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    /// The served Profile has an Agent to start a session with.
    pub agent_installed: bool,
}

fn agent_installed(profile: &str) -> bool {
    agent_installed_with(profile, crate::acp::quickstart::bundled_ready_cached)
}

/// The bundled agent counts when the New Session form offers it.
fn agent_installed_with(profile: &str, bundled_ready: impl FnOnce() -> bool) -> bool {
    let config = crate::session::config::profile_config::resolve_config_or_warn(profile);
    !detect_agents(&config).available_list().is_empty()
        || crate::acp::quickstart::bundled_offered(
            &config,
            &crate::acp::agent_policy::AgentPolicy::load(),
            bundled_ready,
        )
}

/// The new-session form lists the served Profile's Agents, so detect the same set.
fn detect_agents(config: &crate::session::config::Config) -> crate::tmux::AvailableTools {
    crate::tmux::AvailableTools::detect_with_custom_agents(&config.session)
}

fn internal_error(e: impl std::fmt::Display) -> axum::response::Response {
    tracing::error!("setup task failed: {e}");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "Couldn't read setup state.",
    )
}

pub async fn get_setup(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let profile = state.served_profile().clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<SetupStatus> {
        let app = AppStateConfig::load()?;
        Ok(SetupStatus {
            finished: app.setup_finished,
            deferred: app.setup_deferred,
            project_path: app.setup_project_path.clone(),
            agent_installed: agent_installed(&profile),
        })
    })
    .await;
    match result {
        Ok(Ok(status)) => (StatusCode::OK, Json(status)).into_response(),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
pub struct SetupPatch {
    finished: Option<bool>,
    deferred: Option<bool>,
    /// An empty string clears it.
    project_path: Option<String>,
    /// The TUI welcome was answered without finishing first run, as when it hands off to
    /// the dashboard.
    welcome_seen: Option<bool>,
}

/// The dashboard's `aoe hooks approve`. It lets aoe write into agents' own
/// settings files, so the route asks for an elevated session.
pub async fn approve_agent_hooks(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let result = tokio::task::spawn_blocking(|| {
        crate::session::config::update_app_state(|app| app.has_acknowledged_agent_hooks = true)
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}

pub async fn patch_setup(
    State(state): State<Arc<AppState>>,
    body: Result<Json<SetupPatch>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    if let Some(resp) = super::cityhall_block(&state) {
        return resp;
    }
    let Json(patch) = match body {
        Ok(b) => b,
        Err(e) => {
            return api_error(StatusCode::BAD_REQUEST, "validation_failed", e.body_text());
        }
    };
    let profile = state.served_profile().clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<(), String>> {
        if patch.finished == Some(true) && !agent_installed(&profile) {
            return Ok(Err(
                "Install an agent before finishing first run.".to_string()
            ));
        }
        crate::session::update_app_state(|app| {
            // Finishing is one-way.
            app.setup_finished |= patch.finished.unwrap_or(false);
            if let Some(deferred) = patch.deferred {
                app.setup_deferred = deferred;
            }
            if let Some(path) = patch.project_path {
                app.setup_project_path = (!path.is_empty()).then_some(path);
            }
            if app.setup_finished || app.setup_deferred || patch.welcome_seen == Some(true) {
                app.has_seen_welcome = true;
                // Otherwise the TUI's first launch opens the changelog of every release.
                if app.last_seen_version.is_none() {
                    app.last_seen_version = Some(env!("CARGO_PKG_VERSION").to_string());
                }
            }
        })?;
        Ok(Ok(()))
    })
    .await;
    match result {
        Ok(Ok(Ok(()))) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(Err(message))) => api_error(StatusCode::BAD_REQUEST, "no_agent_installed", message),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn patch_persists_and_finish_is_one_way() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let send = |body: serde_json::Value| {
            let state = state.clone();
            async move {
                patch_setup(
                    State(state),
                    Ok(Json(serde_json::from_value(body).unwrap())),
                )
                .await
                .into_response()
                .status()
            }
        };
        assert_eq!(
            send(serde_json::json!({ "deferred": true })).await,
            StatusCode::NO_CONTENT
        );
        let app = AppStateConfig::load().unwrap();
        assert!(app.setup_deferred && !app.setup_finished);
        assert!(
            app.has_seen_welcome,
            "leaving web first run ends the TUI welcome too"
        );
        assert_eq!(
            app.last_seen_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );

        crate::session::update_app_state(|app| app.setup_finished = true).unwrap();
        assert_eq!(
            send(serde_json::json!({ "finished": false })).await,
            StatusCode::NO_CONTENT
        );
        assert!(AppStateConfig::load().unwrap().setup_finished);

        // The first session's folder is kept verbatim, across unrelated patches, until an empty
        // string clears it.
        for (body, path) in [
            (
                serde_json::json!({ "project_path": "/tmp/demo " }),
                Some("/tmp/demo "),
            ),
            (serde_json::json!({ "deferred": true }), Some("/tmp/demo ")),
            (serde_json::json!({ "project_path": "" }), None),
        ] {
            assert_eq!(send(body.clone()).await, StatusCode::NO_CONTENT);
            let path_now = AppStateConfig::load().unwrap().setup_project_path;
            assert_eq!(path_now.as_deref(), path, "{body}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn handing_off_to_the_web_ends_only_the_tui_welcome() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let status = patch_setup(
            State(state),
            Ok(Json(
                serde_json::from_value(serde_json::json!({ "welcome_seen": true })).unwrap(),
            )),
        )
        .await
        .into_response()
        .status();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let app = AppStateConfig::load().unwrap();
        assert!(app.has_seen_welcome);
        assert!(!app.setup_finished && !app.setup_deferred);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_dashboard_approves_agent_hooks_for_the_installation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let status = approve_agent_hooks(State(state))
            .await
            .into_response()
            .status();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(AppStateConfig::load().unwrap().has_acknowledged_agent_hooks);
    }

    /// A Session start would install the bundled agent; these cases need it absent.
    fn manual_adapter_installs() {
        crate::session::config::update_config(|config| {
            config.acp.auto_install_adapters = false;
        })
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn finishing_needs_an_agent_on_the_served_profile() {
        let _home = crate::session::test_support::isolate_app_dir();
        manual_adapter_installs();
        let memo = crate::tmux::AgentAvailabilityGuard::capture();
        for agent in crate::agents::listed_agents() {
            memo.seed(agent.name, false);
        }
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let profile = state.served_profile().clone();
        let finish = || {
            let state = state.clone();
            async move {
                patch_setup(
                    State(state),
                    Ok(Json(
                        serde_json::from_value(serde_json::json!({ "finished": true })).unwrap(),
                    )),
                )
                .await
                .into_response()
            }
        };

        let refused = finish().await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "no_agent_installed");
        let app = AppStateConfig::load().unwrap();
        assert!(!app.setup_finished && !app.has_seen_welcome);

        crate::session::config::profile_config::update_profile_config(&profile, |config| {
            config.overrides.insert(
                "session".into(),
                serde_json::json!({ "custom_agents": { "mine": "sh" } }),
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(finish().await.status(), StatusCode::NO_CONTENT);
        let app = AppStateConfig::load().unwrap();
        assert!(app.setup_finished && app.has_seen_welcome);
    }

    #[test]
    #[serial_test::serial]
    fn agents_come_from_the_served_profile() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::profile_config::update_profile_config("work", |config| {
            config.overrides.insert(
                "session".into(),
                serde_json::json!({ "custom_agents": { "mine": "sh" } }),
            );
            Ok(())
        })
        .unwrap();
        let config = crate::session::config::profile_config::resolve_config_or_warn("work");
        assert!(detect_agents(&config)
            .available_list()
            .contains(&"mine".to_string()));
    }

    #[test]
    #[serial_test::serial]
    fn a_ready_bundle_counts_unless_the_profile_turns_structured_view_off() {
        let _home = crate::session::test_support::isolate_app_dir();
        manual_adapter_installs();
        let memo = crate::tmux::AgentAvailabilityGuard::capture();
        for agent in crate::agents::listed_agents() {
            memo.seed(agent.name, false);
        }
        assert!(!agent_installed_with("work", || false));
        assert!(agent_installed_with("work", || true));
        crate::session::config::profile_config::update_profile_config("work", |config| {
            config.overrides.insert(
                "acp".into(),
                serde_json::json!({ "structured_view": "off" }),
            );
            Ok(())
        })
        .unwrap();
        assert!(!agent_installed_with("work", || true));
    }
}
