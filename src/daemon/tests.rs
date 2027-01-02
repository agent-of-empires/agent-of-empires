use super::*;

#[tokio::test]
async fn native_admission_preserves_degraded_reads_without_relaxing_identity() {
    let root = tempfile::tempdir().unwrap();
    let daemon = root.path().join("daemon");
    std::fs::create_dir(&daemon).unwrap();
    let path = daemon.join("api.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let info = std::sync::Arc::new(tokio::sync::RwLock::new(RuntimeInfo {
        owner_diagnostics: Vec::new(),
        owner_instance_id: None,
        protocol_version: RUNTIME_PROTOCOL_VERSION,
        app_version: None,
        cli_creation: true,
        cli_set_base_selection: true,
        cli_rename: true,
        cli_set_worktree_name: true,
        cli_attach_project: true,
        cli_no_sandbox: true,
        cli_terminal_stop: true,
        cli_terminal_start: true,
        cli_terminal_attach: true,
        cli_terminal_restart_all: true,
        cli_orphan_session_cleanup: true,
        cli_session_import_per_target: true,
        cli_set_session_id: true,
        cli_worktree_cleanup_guarded: true,
        cli_acp_prune: false,
        browser_pairing: false,
        epoch: "native-epoch".into(),
        namespace: root.path().to_str().unwrap().into(),
        tmux_socket: None,
        local_owner: true,
        profiles: vec!["healthy".into()],
        read_only: false,
        cityhall_mode: false,
        health: RuntimeHealth::Degraded {
            code: ReloadFailureCode::ProfileData,
            profiles: vec!["damaged".into()],
        },
        interaction_capabilities: RuntimeCapabilities {
            mutations: false,
            native_interaction: false,
        },
    }));
    let served_info = info.clone();
    let router = axum::Router::new().route(
        "/api/runtime",
        axum::routing::get(move || {
            let info = served_info.clone();
            async move { axum::Json(info.read().await.clone()) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = local_unix_client(path).unwrap();
    assert!(local_daemon_ready(&client, std::process::id())
        .await
        .unwrap());
    for profile in ["healthy", "damaged"] {
        let admitted = local_runtime_ready(&client, Some(profile)).await.unwrap();
        assert!(matches!(admitted.health, RuntimeHealth::Degraded { .. }));
        assert!(!admitted.interaction_capabilities.mutations);
        assert!(!admitted.interaction_capabilities.native_interaction);
    }
    assert!(matches!(
        local_daemon_ready(&client, std::process::id() + 1).await,
        Err(DaemonClientError::PeerIdentity)
    ));
    info.write().await.protocol_version = RUNTIME_PROTOCOL_VERSION + 1;
    assert!(matches!(
        local_runtime_ready(&client, None).await,
        Err(LocalRuntimeError::Protocol { expected, actual })
            if expected == RUNTIME_PROTOCOL_VERSION && actual == RUNTIME_PROTOCOL_VERSION + 1
    ));
    info.write().await.protocol_version = RUNTIME_PROTOCOL_VERSION;
    info.write().await.namespace = "different-namespace".into();
    assert!(matches!(
        local_runtime_ready(&client, None).await,
        Err(LocalRuntimeError::Identity)
    ));
    info.write().await.namespace = root.path().to_str().unwrap().into();
    info.write().await.health = RuntimeHealth::Healthy;
    assert!(matches!(
        local_runtime_ready(&client, Some("missing")).await,
        Err(LocalRuntimeError::ProfileUnavailable(profile)) if profile == "missing"
    ));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[test]
fn persisted_prompts_default_unknown_origins() {
    use crate::acp::state::Event;

    for extra in ["", r#", "origin": "from_a_newer_daemon""#] {
        let event: Event =
            serde_json::from_str(&format!(r#"{{"UserPromptSent":{{"text":"hi"{extra}}}}}"#))
                .unwrap();
        assert!(matches!(
            event,
            Event::UserPromptSent {
                origin: PromptOrigin::Unknown,
                ..
            }
        ));
    }
}
