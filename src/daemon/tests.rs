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
    let _ = server.await;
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

/// A suspended stopper must not block a second stop inside its report probe.
#[test]
#[serial_test::serial]
fn a_held_startup_lock_does_not_block_the_stop_probe() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _progress = lifecycle::StartupProgress::begin();
    drop(lifecycle::try_admit(""));
    let socket = host_transport::local_socket_path().unwrap();
    let lock = std::fs::File::open(socket.with_file_name("startup.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // A failure guard only: a blocking implementation gets the report after this deadline.
        let _ = released.recv_timeout(std::time::Duration::from_secs(3));
        drop(lock);
    });
    let stopped = lifecycle::stop_starting_process();
    drop(release);
    holder.join().unwrap();
    assert!(
        stopped.is_none(),
        "the probe waited until the lock was released"
    );
}

/// Its PID can belong to any process by now, also to the Daemon of another home.
#[test]
#[serial_test::serial]
fn a_stale_startup_report_gives_no_process_to_stop() {
    let _home = crate::session::test_support::isolate_app_dir();
    let progress = lifecycle::StartupProgress::begin();
    let pid = std::process::id();
    assert!(lifecycle::stop_starting_process()
        .is_some_and(|(found, process)| found == pid && process.is_some()));

    let report = lifecycle::startup_progress().unwrap();
    let birth = crate::process::process_birth_identity(pid)
        .unwrap()
        .unwrap();
    let socket = host_transport::local_socket_path().unwrap();
    for stale in [
        report.replace(&birth.start_id, "earlier"),
        report.replace(&birth.boot_id, "earlier"),
    ] {
        std::fs::write(socket.with_file_name("startup.progress"), &stale).unwrap();
        assert!(
            lifecycle::stop_starting_process()
                .is_some_and(|(found, process)| found == pid && process.is_none()),
            "{stale}"
        );
    }
    // A report without a birth identity leaves the stop unconfirmed.
    let ours = report.split_whitespace().nth(4).unwrap();
    let attempt = progress.attempt();
    let unborn = lifecycle::reporter(pid, None);
    std::fs::write(
        socket.with_file_name("startup.progress"),
        format!("{attempt} {unborn} {ours} 2"),
    )
    .unwrap();
    assert!(lifecycle::stop_starting_process()
        .is_some_and(|(found, process)| found == pid && process.is_none()));

    // One that was copied with its app dir is not about a process of this one.
    let mark = socket.with_file_name("startup.stop");
    std::fs::remove_file(&mark).unwrap();
    std::fs::write(
        socket.with_file_name("startup.progress"),
        report.replace(ours, "elsewhere"),
    )
    .unwrap();
    assert!(lifecycle::stop_starting_process().is_none());
    assert!(!mark.exists());
}

#[cfg(target_os = "linux")]
#[test]
#[serial_test::serial]
fn a_reporter_exiting_before_capture_retains_an_unconfirmed_stop() {
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    let _home = crate::session::test_support::isolate_app_dir();
    let progress = lifecycle::StartupProgress::begin();
    let spawn = || {
        ChildGuard(
            std::process::Command::new("cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let mut reporter = spawn();
    let pid = reporter.0.id();
    let birth = crate::process::process_birth_identity(pid)
        .unwrap()
        .unwrap();
    let socket = host_transport::local_socket_path().unwrap();
    let ours =
        super::serve_files::namespace_scope(&crate::session::get_app_dir().unwrap()).unwrap();
    std::fs::write(
        socket.with_file_name("startup.progress"),
        format!(
            "{} {pid} {} {} {ours} 1",
            progress.attempt(),
            birth.start_id,
            birth.boot_id
        ),
    )
    .unwrap();
    let (found, process) = lifecycle::stop_starting_process_with(|| {
        assert_eq!(
            std::fs::read_to_string(socket.with_file_name("startup.stop")).unwrap(),
            progress.attempt()
        );
        drop(reporter.0.stdin.take());
        assert!(reporter.0.wait().unwrap().success());
    })
    .expect("a marked attempt must survive the reporter's exit");
    assert_eq!(found, pid);
    assert!(
        process.is_none(),
        "an exited reporter grants no signal authority"
    );
    assert!(lifecycle::StartupProgress::resume(progress.attempt().to_owned()).is_none());
    // The next probe must ignore the already-dead reporter, not print a new unconfirmed stop.
    assert!(lifecycle::stop_starting_process().is_none());
}
