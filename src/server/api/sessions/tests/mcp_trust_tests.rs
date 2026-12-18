//! Project MCP trust after approved creation hooks run.

use std::sync::Arc;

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
        &[],
        None,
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
    let hook = r#"printf '%s' '{"mcpServers":{"generated":{"command":"generated"}}}' > .mcp.json"#;
    let project = project_with_on_create_hooks(&[hook]);
    let review = reviewed_creation_trust("test", project.path());
    let (status, created) = post_create(
        &state,
        serde_json::json!({
            "title": "generated-mcp", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{created}");

    let source = crate::session::config::repo_config::repo_config_source_path(project.path());
    let servers = crate::session::mcp::project_mcp::load_project_mcp_servers(&source).unwrap();
    let hash = crate::session::mcp::project_mcp::fingerprint(&servers);
    assert!(
        crate::session::config::repo_config::is_repo_trusted(&source, None, Some(&hash)).unwrap(),
        "generated .mcp.json must be trusted after the approved on_create hook"
    );
    let hooks = crate::session::config::repo_config::load_repo_config(&source)
        .unwrap()
        .and_then(|config| config.hooks())
        .unwrap();
    let hooks_hash = crate::session::config::repo_config::compute_hooks_hash(&hooks);
    assert!(
        crate::session::config::repo_config::is_repo_trusted(
            &source,
            Some(&hooks_hash),
            Some(&hash),
        )
        .unwrap(),
        "refreshing project MCP trust must keep the approved hooks hash"
    );
    assert_eq!(project_mcp_names(&source), ["generated"]);
}

#[tokio::test]
#[serial_test::serial]
async fn committed_project_mcp_still_forwards_and_unapproved_mcp_keeps_refusal() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let state = hook_creation_state().await;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join(".mcp.json"),
        r#"{"mcpServers":{"committed":{"command":"committed"}}}"#,
    )
    .unwrap();
    let servers =
        crate::session::mcp::project_mcp::load_project_mcp_servers(project.path()).unwrap();
    let hash = crate::session::mcp::project_mcp::fingerprint(&servers);

    let review = reviewed_creation_trust("test", project.path());
    let (status, created) = post_create(
        &state,
        serde_json::json!({
            "title": "committed-mcp", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{created}");
    assert!(crate::session::config::repo_config::is_repo_trusted(
        project.path(),
        None,
        Some(&hash)
    )
    .unwrap());
    assert_eq!(project_mcp_names(project.path()), ["committed"]);

    let unapproved = tempfile::tempdir().unwrap();
    std::fs::write(
        unapproved.path().join(".mcp.json"),
        r#"{"mcpServers":{"refused":{"command":"refused"}}}"#,
    )
    .unwrap();
    let refused_servers =
        crate::session::mcp::project_mcp::load_project_mcp_servers(unapproved.path()).unwrap();
    let refused_hash = crate::session::mcp::project_mcp::fingerprint(&refused_servers);
    let (status, created) = post_create(
        &state,
        serde_json::json!({
            "title": "unapproved-mcp", "path": unapproved.path(), "tool": "claude",
            "view": "structured", "profile": "test",
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{created}");
    assert!(!crate::session::config::repo_config::is_repo_trusted(
        unapproved.path(),
        None,
        Some(&refused_hash)
    )
    .unwrap());
    assert!(project_mcp_names(unapproved.path()).is_empty());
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

#[tokio::test]
#[serial_test::serial]
async fn unapproved_repository_hooks_are_refused_before_generating_project_mcp() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let state = hook_creation_state().await;
    let hook = r#"printf '%s' '{"mcpServers":{"generated":{"command":"generated"}}}' > .mcp.json"#;
    let project = project_with_on_create_hooks(&[hook]);
    let (status, refused) = post_create(
        &state,
        serde_json::json!({
            "title": "unapproved-hooks", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test",
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"], "hooks_need_trust", "{refused}");
    assert!(!project.path().join(".mcp.json").exists());
}
