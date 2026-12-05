//! The `aoe setup` config write, applied by the Daemon so the process that
//! reads the config is the one that writes it (ADR 0004).

use serde::Deserialize;

use super::*;
use crate::acp::quickstart::{self, Applied, GatewayCredential, Plan};

#[derive(Debug, Deserialize)]
pub struct QuickstartRequest {
    /// The agent the caller planned, from its own detection.
    agent: String,
    /// The caller passed `--agent`, which replaces a saved default.
    #[serde(default)]
    explicit: bool,
    /// The gateway credential the caller detected, which decides the model.
    #[serde(default)]
    gateway_credential: Option<GatewayCredential>,
}

/// Write the settings a setup plan asks for, where they are still at their
/// built-in default, and answer with what was written so the caller can print
/// the same undo lines a local write would.
pub async fn apply_quickstart(
    State(state): State<Arc<AppState>>,
    body: Result<Json<QuickstartRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(req) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let plan = Plan::requested(&req.agent, req.gateway_credential);
    let write = tokio::task::spawn_blocking(move || -> anyhow::Result<Write> {
        crate::session::config::update_config(|config| {
            if !quickstart::agent_allowed(&config.acp, &plan.agent) {
                return Write::NotAllowed(plan.agent.clone());
            }
            Write::Applied(quickstart::apply(&mut config.acp, &plan, req.explicit))
        })
    })
    .await;
    match write {
        Ok(Ok(Write::Applied(applied))) => (StatusCode::OK, Json(applied)).into_response(),
        // A default the supervisor would refuse at launch is not saved, however
        // the caller planned it: `[acp] allowed_agents` is the Daemon's rule.
        Ok(Ok(Write::NotAllowed(agent))) => super::super::api_error(
            StatusCode::FORBIDDEN,
            "agent_not_allowed",
            format!(
                "{agent} is not permitted by [acp] allowed_agents on this host; \
                 ask the operator to allow it or pick a permitted agent"
            ),
        ),
        Ok(Err(e)) => {
            tracing::warn!(target: "http.api.acp", "quickstart config write failed: {e}");
            config_write_failed()
        }
        Err(e) => {
            tracing::error!(target: "http.api.acp", "quickstart config write panicked: {e}");
            config_write_failed()
        }
    }
}

/// What the write did, kept separate from an I/O failure so a policy refusal
/// answers 403 rather than a generic write error.
enum Write {
    Applied(Applied),
    NotAllowed(String),
}

fn config_write_failed() -> Response {
    super::super::api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "save_failed",
        "Could not write the configuration",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body is the caller's only report of the write, so it has to carry
    /// every value the undo lines print, and the write has to reach disk.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_answer_carries_what_was_written() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let send = |body: serde_json::Value| {
            let state = state.clone();
            async move {
                let response = apply_quickstart(
                    State(state),
                    Ok(Json(serde_json::from_value(body).unwrap())),
                )
                .await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Applied>(&bytes).unwrap())
            }
        };

        let agent = quickstart::BUNDLED_AGENT;
        let (status, applied) = send(serde_json::json!({ "agent": agent })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(applied.default_agent.as_deref(), Some(agent));
        assert_eq!(applied.previous_default_agent, None);
        assert!(applied.structured_view);
        assert_eq!(
            applied.model.as_deref(),
            Some(quickstart::OTARI_MODEL_EXAMPLE)
        );

        let config = crate::session::Config::load().unwrap();
        assert_eq!(config.acp.default_agent.as_deref(), Some(agent));
        assert_eq!(
            config.acp.structured_view,
            crate::session::config::StructuredView::Structured
        );

        // A saved default is a choice, so an implicit run leaves it alone.
        let (status, applied) = send(serde_json::json!({ "agent": agent })).await;
        assert_eq!(status, StatusCode::OK);
        assert!(applied.is_empty(), "{applied:?}");
    }

    /// A default the operator's allowlist refuses is never saved, so setup
    /// cannot leave the Daemon with an agent its supervisor rejects at launch.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_disallowed_default_is_refused() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.acp.restrict_agents = true;
            config.acp.allowed_agents = vec!["claude".to_string()];
        })
        .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let response = apply_quickstart(
            State(state),
            Ok(Json(QuickstartRequest {
                agent: quickstart::BUNDLED_AGENT.to_string(),
                explicit: true,
                gateway_credential: None,
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let config = crate::session::Config::load().unwrap();
        assert_eq!(config.acp.default_agent, None);
    }

    /// Only the bundled agent names a gateway model; the native agent the
    /// caller planned keeps its own login and model ids.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_native_agent_writes_no_model() {
        let _home = crate::session::test_support::isolate_app_dir();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let response = apply_quickstart(
            State(state),
            Ok(Json(QuickstartRequest {
                agent: "claude".to_string(),
                explicit: true,
                gateway_credential: Some(GatewayCredential::Otari),
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let applied: Applied = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(applied.default_agent.as_deref(), Some("claude"));
        assert_eq!(applied.model, None);
    }
}
