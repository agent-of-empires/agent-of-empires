//! First-run setup state, shared by the web wizard and the TUI welcome. Step progress is
//! derived from real configuration on every read; `state.toml` only records which steps
//! were skipped or confirmed, the first session's folder, and whether setup was finished or
//! deferred. Finishing or deferring on either surface ends first run on both.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};

use super::{api_error, AppState};
use crate::session::config::AppStateConfig;

/// The closed step catalog, in wizard order: `(key, required)`. Everything else is a
/// default the user changes in Settings when it matters.
const STEPS: [(&str, bool); 3] = [
    ("agents", true),
    ("project", false),
    ("first_session", false),
];

#[derive(Debug, Default)]
struct SetupInputs {
    agent_installed: bool,
    project_exists: bool,
    session_exists: bool,
}

fn step_configured(key: &str, inputs: &SetupInputs) -> bool {
    match key {
        "agents" => inputs.agent_installed,
        "project" => inputs.project_exists,
        _ => inputs.session_exists,
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetupStep {
    pub key: String,
    pub required: bool,
    /// Set up, from config or by keeping the defaults in the wizard.
    pub configured: bool,
    /// The user kept this optional step's defaults in the wizard.
    pub confirmed: bool,
    pub skipped: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetupStatus {
    pub finished: bool,
    pub deferred: bool,
    pub steps: Vec<SetupStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    /// Host sessions of most agents need this approval; `POST /api/hooks/approve`
    /// grants it, never `PATCH /api/setup`.
    pub agent_hooks_acknowledged: bool,
    pub tmux: bool,
    pub git: bool,
}

fn build_steps(inputs: &SetupInputs, app: &AppStateConfig) -> Vec<SetupStep> {
    let skipped = known_steps(&app.setup_skipped_steps);
    let confirmed = known_steps(&app.setup_confirmed_steps);
    STEPS
        .iter()
        .map(|(key, required)| {
            // Confirming a required step records that the user saw it; only config sets it up.
            let confirmed = confirmed.contains(key);
            SetupStep {
                key: key.to_string(),
                required: *required,
                configured: (confirmed && !required) || step_configured(key, inputs),
                confirmed,
                skipped: skipped.contains(key),
            }
        })
        .collect()
}

/// Stored skip keys a newer or older build no longer knows are dropped.
fn known_steps(stored: &[String]) -> Vec<&'static str> {
    STEPS
        .iter()
        .filter(|(key, _)| stored.iter().any(|s| s == key))
        .map(|(key, _)| *key)
        .collect()
}

/// Validate a client-sent optional step key.
fn known_step(key: &str) -> Result<String, String> {
    STEPS
        .iter()
        .any(|(step, _)| *step == key)
        .then(|| key.to_string())
        .ok_or_else(|| format!("unknown setup step '{key}'"))
}

fn optional_step(key: &str) -> Result<String, String> {
    let key = known_step(key)?;
    match STEPS
        .iter()
        .any(|(step, required)| *step == key && *required)
    {
        true => Err(format!("setup step '{key}' is required")),
        false => Ok(key),
    }
}

/// The first required step that isn't set up, which blocks finishing.
fn open_required_step(inputs: &SetupInputs) -> Option<&'static str> {
    STEPS
        .iter()
        .find(|(key, required)| *required && !step_configured(key, inputs))
        .map(|(key, _)| *key)
}

/// What the setup record knows before it reads configuration.
#[derive(Clone, Copy)]
struct Existing {
    projects: bool,
    sessions: bool,
}

fn load_inputs(profile: &str, existing: Existing) -> SetupInputs {
    SetupInputs {
        agent_installed: !detect_agents(profile).available_list().is_empty(),
        project_exists: existing.projects,
        session_exists: existing.sessions,
    }
}

/// The Agents step lists the served Profile's Agents, so detect the same set.
fn detect_agents(profile: &str) -> crate::tmux::AvailableTools {
    crate::tmux::AvailableTools::detect_with_custom_agents(
        &crate::session::config::profile_config::resolve_config_or_warn(profile).session,
    )
}

async fn existing(state: &AppState) -> Existing {
    let sessions = !state.instances.read().await.is_empty();
    let metadata = state.canonical_metadata.read().await;
    Existing {
        projects: !metadata.global_projects.is_empty()
            || metadata.profiles.iter().any(|p| !p.projects.is_empty()),
        sessions,
    }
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
    let existing = existing(&state).await;
    let profile = state.served_profile().clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<SetupStatus> {
        let app = AppStateConfig::load()?;
        let inputs = load_inputs(&profile, existing);
        Ok(SetupStatus {
            finished: app.setup_finished,
            deferred: app.setup_deferred,
            steps: build_steps(&inputs, &app),
            project_path: app.setup_project_path.clone(),
            agent_hooks_acknowledged: app.has_acknowledged_agent_hooks,
            tmux: crate::tmux::is_tmux_available(),
            git: which::which("git").is_ok(),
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
    skip_step: Option<String>,
    confirm_step: Option<String>,
    unskip_step: Option<String>,
    finished: Option<bool>,
    deferred: Option<bool>,
    /// An empty string clears it.
    project_path: Option<String>,
    /// The TUI welcome was answered without finishing setup, as when it hands off to the
    /// web wizard.
    welcome_seen: Option<bool>,
}

/// A trimmed value, `None` when blank.
fn cleared(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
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
    // Per-step deltas, so concurrent writers compose inside `update_app_state`.
    let validate = |key: &Option<String>| key.as_deref().map(optional_step).transpose();
    let (skip, confirm, unskip) = match (
        validate(&patch.skip_step),
        patch.confirm_step.as_deref().map(known_step).transpose(),
        validate(&patch.unskip_step),
    ) {
        (Ok(skip), Ok(confirm), Ok(unskip)) => (skip, confirm, unskip),
        (Err(message), _, _) | (_, Err(message), _) | (_, _, Err(message)) => {
            return api_error(StatusCode::BAD_REQUEST, "validation_failed", message)
        }
    };
    let existing = existing(&state).await;
    let profile = state.served_profile().clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<(), String>> {
        if patch.finished == Some(true) {
            if let Some(key) = open_required_step(&load_inputs(&profile, existing)) {
                return Ok(Err(format!("setup step '{key}' is required")));
            }
        }
        crate::session::update_app_state(|app| {
            if let Some(key) = unskip {
                app.setup_skipped_steps.retain(|k| *k != key);
            }
            if let Some(key) = skip {
                app.setup_confirmed_steps.retain(|k| *k != key);
                if !app.setup_skipped_steps.contains(&key) {
                    app.setup_skipped_steps.push(key);
                }
            }
            if let Some(key) = confirm {
                app.setup_skipped_steps.retain(|k| *k != key);
                if !app.setup_confirmed_steps.contains(&key) {
                    app.setup_confirmed_steps.push(key);
                }
            }
            // Finishing is one-way; revisiting /setup doesn't reopen the redirect.
            app.setup_finished |= patch.finished.unwrap_or(false);
            if let Some(deferred) = patch.deferred {
                app.setup_deferred = deferred;
            }
            if let Some(path) = patch.project_path {
                app.setup_project_path = cleared(path);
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
        Ok(Ok(Err(message))) => api_error(StatusCode::BAD_REQUEST, "required_step_open", message),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_configured_by_what_exists() {
        let none = SetupInputs::default();
        let all = SetupInputs {
            agent_installed: true,
            project_exists: true,
            session_exists: true,
        };
        for key in ["agents", "project", "first_session"] {
            assert!(!step_configured(key, &none), "{key}");
            assert!(step_configured(key, &all), "{key}");
        }
    }

    #[test]
    fn confirming_configures_only_optional_steps() {
        let app = AppStateConfig {
            setup_confirmed_steps: vec!["project".into(), "agents".into()],
            ..Default::default()
        };
        let steps = build_steps(&SetupInputs::default(), &app);
        let keys = |pick: fn(&SetupStep) -> bool| -> Vec<String> {
            steps
                .iter()
                .filter(|s| pick(s))
                .map(|s| s.key.clone())
                .collect()
        };
        assert_eq!(keys(|s| s.configured), ["project"]);
        // The required Agent step remembers being seen, without counting as set up.
        assert_eq!(keys(|s| s.confirmed), ["agents", "project"]);
    }

    #[test]
    fn step_keys_are_validated() {
        assert_eq!(optional_step("project"), Ok("project".to_string()));
        for bad in ["agents", "Project", "", "sandbox"] {
            assert!(optional_step(bad).is_err(), "{bad}");
        }
        assert_eq!(known_step("agents"), Ok("agents".to_string()));
        assert!(known_step("sandbox").is_err());
    }

    #[test]
    fn stored_skips_drop_retired_steps() {
        let app = AppStateConfig {
            setup_skipped_steps: vec!["sandbox".into(), "project".into()],
            ..Default::default()
        };
        let skipped: Vec<_> = build_steps(&SetupInputs::default(), &app)
            .into_iter()
            .filter(|s| s.skipped)
            .map(|s| s.key)
            .collect();
        assert_eq!(skipped, ["project"]);
    }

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
        let status = send(serde_json::json!({
            "skip_step": "project",
            "deferred": true,
        }))
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let app = AppStateConfig::load().unwrap();
        assert_eq!(app.setup_skipped_steps, ["project"]);
        assert!(app.setup_deferred && !app.setup_finished);
        assert!(
            app.has_seen_welcome,
            "leaving web setup ends the TUI welcome too"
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

        assert_eq!(
            send(serde_json::json!({ "skip_step": "agents" })).await,
            StatusCode::BAD_REQUEST
        );
        // A required step can't be skipped, but Next on it records the choice.
        assert_eq!(
            send(serde_json::json!({ "confirm_step": "agents" })).await,
            StatusCode::NO_CONTENT
        );
        crate::session::update_app_state(|app| app.setup_confirmed_steps.clear()).unwrap();

        assert_eq!(
            send(serde_json::json!({ "confirm_step": "project" })).await,
            StatusCode::NO_CONTENT
        );
        let app = AppStateConfig::load().unwrap();
        assert_eq!(app.setup_confirmed_steps, ["project"]);
        assert!(app.setup_skipped_steps.is_empty());

        assert_eq!(
            send(serde_json::json!({ "skip_step": "project" })).await,
            StatusCode::NO_CONTENT
        );
        let app = AppStateConfig::load().unwrap();
        assert_eq!(app.setup_skipped_steps, ["project"]);
        assert!(app.setup_confirmed_steps.is_empty());

        // Deltas compose: skipping another step keeps the first skip.
        for body in [
            serde_json::json!({ "skip_step": "first_session" }),
            serde_json::json!({ "unskip_step": "project" }),
        ] {
            assert_eq!(send(body).await, StatusCode::NO_CONTENT);
        }
        assert_eq!(
            AppStateConfig::load().unwrap().setup_skipped_steps,
            ["first_session"]
        );

        // The first session's folder is trimmed, kept across unrelated patches, and cleared by
        // a blank.
        for (body, path) in [
            (
                serde_json::json!({ "project_path": " /src/app " }),
                Some("/src/app"),
            ),
            (serde_json::json!({ "deferred": true }), Some("/src/app")),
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
        assert!(detect_agents("work")
            .available_list()
            .contains(&"mine".to_string()));
    }

    #[test]
    fn finishing_needs_an_installed_agent() {
        let mut inputs = SetupInputs::default();
        assert_eq!(open_required_step(&inputs), Some("agents"));
        inputs.agent_installed = true;
        assert_eq!(open_required_step(&inputs), None);
    }
}
