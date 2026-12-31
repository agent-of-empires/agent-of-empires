//! Full-binary coverage for the remote daemon session picker.

use crate::harness::{app_dir_in, require_tmux, wait_for_port, TuiTestHarness};
use axum::{routing::get, Json, Router};
use serial_test::parallel;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[parallel]
async fn remote_home_accepts_old_daemon_rows_and_keeps_structured_title_order() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/api/sessions",
            get(|| async {
                Json(serde_json::json!({
                    "sessions": [
                        {
                            "id": "beta",
                            "title": "Beta review",
                            "project_path": "/tmp/beta",
                            "status": "Idle",
                            "view": "structured",
                            "context_resume": {
                                "state": "indeterminate",
                                "reason": "agent_handshake_required"
                            }
                        },
                        {
                            "id": "terminal",
                            "title": "Hidden terminal",
                            "project_path": "/tmp/terminal"
                        },
                        {
                            "id": "alpha",
                            "title": "Alpha review",
                            "project_path": "/tmp/alpha",
                            "view": "structured"
                        }
                    ],
                    "workspace_ordering": []
                }))
            }),
        )
        .route(
            "/api/plugins/ui-state",
            get(|| async { Json(serde_json::json!({ "entries": [], "notifications": [] })) }),
        );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut harness = TuiTestHarness::new("remote_home_old_daemon");
    harness.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    harness.spawn_tui();
    harness.wait_for("Alpha review");
    harness.wait_for("Beta review");

    let screen = harness.capture_screen();
    assert!(!screen.contains("Hidden terminal"), "screen:\n{screen}");
    assert!(screen.contains("2 session(s)"), "screen:\n{screen}");
    assert!(
        screen.find("Alpha review") < screen.find("Beta review"),
        "screen:\n{screen}"
    );

    harness.send_keys("q");
    harness.wait_for_exit(std::time::Duration::from_secs(5));
    server.abort();
}

/// Every acknowledgement crosses the real selected Daemon. Only the warning occurrence is
/// seeded while it is stopped; no container runtime, running agent or local Client store is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[parallel]
async fn remote_home_notice_uses_selected_daemon_and_survives_restart_without_repeating() {
    use agent_of_empires::daemon::{DaemonClient, LeftContainerSurface};
    use agent_of_empires::session::{Instance, Status, View};
    use std::time::Duration;

    require_tmux!();
    let mut daemon = TuiTestHarness::new("remote_notice_daemon");
    daemon.stop_daemon_on_drop();
    daemon.run_cli_ok(&["migrate"]);
    let mut row = Instance::new(
        "Remote retained guest",
        daemon.project_path().to_str().unwrap(),
    );
    row.view = View::Structured;
    row.status = Status::Stopped;
    row.left_container_count = 1;
    row.left_sandbox_pins = serde_json::from_value(serde_json::json!([{
        "container_id": "retained-guest",
        "runtime": {
            "kind": "docker", "program": "docker", "cwd": daemon.home_path(),
            "endpoint": "tcp://retained.invalid:2375", "local_mounts": false, "routing": [],
        },
    }]))
    .unwrap();
    let id = row.id.clone();
    let warning = row.left_container_warning().unwrap();
    std::fs::write(daemon.sessions_path(), serde_json::to_vec(&[row]).unwrap()).unwrap();
    let port = daemon.start_daemon();
    let endpoint = format!("http://127.0.0.1:{port}");
    let client = DaemonClient::new(&endpoint, None).unwrap();

    let mut picker = TuiTestHarness::new("remote_notice_picker");
    // Deliberately contradictory local state: the remote Daemon, not this file, owns the seed.
    picker.append_config(&format!(
        "[app_state.left_containers_shown]\n\"{id}\" = 99\n"
    ));
    picker.set_env("AOE_DAEMON_URL", endpoint.as_str());
    // A real frame was flushed, but the terminal is too narrow to show the warning.
    // Quit before enlarging it: the selected Daemon must not treat it as seen.
    picker.spawn_tui_sized(28, 12);
    picker.wait_for("Remote sessions");
    picker.assert_screen_not_contains("Sandbox Container Left Behind");
    assert!(client
        .left_container_acknowledgements(LeftContainerSurface::Tui)
        .await
        .unwrap()
        .is_empty());
    picker.send_keys("q");
    picker.wait_for_exit(Duration::from_secs(5));
    assert!(client
        .left_container_acknowledgements(LeftContainerSurface::Tui)
        .await
        .unwrap()
        .is_empty());

    picker.spawn_tui();
    picker.wait_for("Sandbox Container Left Behind");
    picker.wait_for("retained-guest");
    assert_eq!(
        client
            .left_container_acknowledgements(LeftContainerSurface::Tui)
            .await
            .unwrap()[&id],
        1
    );
    assert!(client
        .left_container_acknowledgements(LeftContainerSurface::Web)
        .await
        .unwrap()
        .is_empty());

    picker.send_keys("q");
    assert!(
        picker.session_alive(),
        "q belongs to the modal, not the picker quit action"
    );
    picker.assert_screen_contains("Sandbox Container Left Behind");
    picker.send_keys("Enter");
    picker.assert_screen_not_contains("Sandbox Container Left Behind");
    picker.assert_screen_contains("Remote sessions");
    picker.assert_screen_contains("Remote retained guest");
    // Enter dismissed the notice; it did not attach or start the stopped structured Session.
    let rows = client.list_sessions(None).await.unwrap();
    let session = rows.sessions.iter().find(|row| row.id == id).unwrap();
    assert_eq!(session.status, "Stopped");
    assert_eq!(session.left_container.as_deref(), Some(warning.as_str()));

    picker.kill_tui();
    picker.spawn_tui();
    picker.wait_for("Remote retained guest");
    picker.assert_screen_not_contains("Sandbox Container Left Behind");

    // Simulate another leave with identical text across a real Daemon restart. Ack persistence
    // stays untouched, so refresh must show N+1 and persist exactly that observed occurrence.
    daemon.run_cli_ok(&["serve", "--stop"]);
    let mut rows = daemon.read_sessions();
    let row = rows
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["id"] == id)
        .unwrap();
    row["left_container_count"] = serde_json::json!(2);
    std::fs::write(daemon.sessions_path(), serde_json::to_vec(&rows).unwrap()).unwrap();
    daemon.run_cli_ok(&[
        "serve",
        "--port",
        &port.to_string(),
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(wait_for_port(port, Duration::from_secs(10)));
    assert_eq!(
        client
            .left_container_acknowledgements(LeftContainerSurface::Tui)
            .await
            .unwrap()[&id],
        1
    );
    picker.send_keys("r");
    picker.wait_for("Sandbox Container Left Behind");
    picker.wait_for("retained-guest");
    assert_eq!(
        client
            .left_container_acknowledgements(LeftContainerSurface::Tui)
            .await
            .unwrap()[&id],
        2
    );
    let rows = client.list_sessions(None).await.unwrap();
    assert_eq!(
        rows.sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .left_container
            .as_deref(),
        Some(warning.as_str())
    );
    picker.send_keys("Escape");
    picker.assert_screen_contains("Remote sessions");
    picker.assert_screen_not_contains("Sandbox Container Left Behind");
    picker.send_keys("r");
    picker.assert_screen_not_contains("Sandbox Container Left Behind");
    let local: toml::Table = toml::from_str(
        &std::fs::read_to_string(app_dir_in(picker.home_path()).join("config.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        local["app_state"]["left_containers_shown"][&id].as_integer(),
        Some(99)
    );
    picker.send_keys("q");
    picker.wait_for_exit(Duration::from_secs(5));
}
