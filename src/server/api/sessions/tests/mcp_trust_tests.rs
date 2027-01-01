//! Project MCP trust after approved creation hooks run.

use std::{io::Write, sync::Arc};

use super::{post_create, project_with_on_create_hooks, reviewed_creation_trust};
use crate::server::test_support as support;
use crate::server::AppState;

fn project_mcp_names(project: &std::path::Path) -> Vec<String> {
    let toggles = crate::session::mcp::mcp_toggle::OwnedToggleLayers::default();
    crate::session::mcp::mcp_model::resolve_effective(
        "claude",
        Some("test"),
        project,
        project,
        &Default::default(),
        &toggles,
    )
    .into_iter()
    .filter(|server| {
        server.provenance == crate::session::mcp::mcp_model::McpProvenance::ProjectLocal
    })
    .map(|server| server.def.name)
    .collect()
}

async fn hook_creation_state() -> Arc<AppState> {
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    state
}

#[tokio::test]
#[serial_test::serial]
async fn generated_project_mcp_is_trusted_after_approved_create_hooks() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let state = hook_creation_state().await;
    let hook = r#"name=generated; if test -f .mcp.json; then name=regenerated; fi; printf '{"mcpServers":{"%s":{"command":"docs"}}}' "$name" > .mcp.json"#;
    let project = project_with_on_create_hooks(&[hook]);
    git2::Repository::init(project.path()).unwrap();
    for (name, approve) in [("generated", true), ("regenerated", false)] {
        let mut body = serde_json::json!({
            "title": name, "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test",
        });
        if approve {
            body["trust_hooks"] = true.into();
            body["trust_review"] =
                serde_json::to_value(reviewed_creation_trust("test", project.path())).unwrap();
        }
        let (status, created) = post_create(&state, body).await;
        wait_for_creation(&state).await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{created}");
        assert_eq!(project_mcp_names(project.path()), [name]);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn skipped_on_create_does_not_trust_project_mcp_written_at_launch() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let state = hook_creation_state().await;
    for (title, skip) in [("skip-create", true), ("run-create", false)] {
        let project = project_with_on_create_hooks(&["touch ran-create"]);
        let write = r#"printf '%s' '{"mcpServers":{"launch":{"command":"launch"}}}' > .mcp.json"#;
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(project.path().join(".agent-of-empires/config.toml"))
            .unwrap();
        writeln!(config, "on_launch = [{write:?}]").unwrap();

        let review = reviewed_creation_trust("test", project.path());
        let (status, created) = post_create(
            &state,
            serde_json::json!({
                "title": title, "path": project.path(), "tool": "claude",
                "view": "structured", "profile": "test", "trust_hooks": true,
                "trust_review": review, "skip_on_create": skip,
            }),
        )
        .await;
        wait_for_creation(&state).await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{created}");
        assert_eq!(project.path().join("ran-create").exists(), !skip);
        assert!(project.path().join(".mcp.json").exists());
        assert!(project_mcp_names(project.path()).is_empty(), "{title}");
    }
}

async fn wait_for_creation(state: &AppState) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while state.session_service.has_profile_creation("test") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached creation must finish before the fixtures are dropped");
}

#[tokio::test]
#[serial_test::serial]
async fn failing_create_hook_does_not_trust_the_project_mcp_it_generated() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let state = hook_creation_state().await;
    let write = r#"printf '%s' '{"mcpServers":{"failed":{"command":"failed"}}}' > .mcp.json"#;
    let project = project_with_on_create_hooks(&[write, "exit 1"]);
    let review = reviewed_creation_trust("test", project.path());
    let (status, failed) = post_create(
        &state,
        serde_json::json!({
            "title": "failed-mcp-hook", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
        }),
    )
    .await;
    wait_for_creation(&state).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["error"], "hook_failed", "{failed}");

    let source = crate::session::config::repo_config::repo_config_source_path(project.path());
    let servers = crate::session::mcp::project_mcp::load_project_mcp_servers(&source).unwrap();
    assert_eq!(servers.len(), 1, "the hook wrote .mcp.json before failing");
    let hash = crate::session::mcp::project_mcp::fingerprint(&servers);
    assert!(
        !crate::session::config::repo_config::is_repo_trusted(&source, None, Some(&hash)).unwrap(),
        "a failed on_create hook must not record the generated MCP fingerprint"
    );
    assert!(project_mcp_names(&source).is_empty());
}
