use crate::acp::acp_client::{AcpClient, AcpError};
use crate::acp::state::Event;
use crate::acp::supervisor::{
    launch::ATTACH_INSTALL_GATE, test_support::*, ResumeKind, Supervisor, SupervisorError,
};
use crate::process::worker_registry;
use crate::server::managed;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
#[tokio::test]
async fn committed_live_fresh_waits_for_lifecycle_snapshot_without_rearming() {
    managed::with_managed(|scope| {
        Box::pin(async move {
            let directory = scope.tempdir();
            let (config, native) =
                scope.native_peer(directory.path().into(), "codex", "codex", |request| {
                    let result = match request["method"].as_str()? {
                        "initialize" => serde_json::json!({
                            "protocolVersion": 1, "agentCapabilities": {}
                        }),
                        "session/new" => serde_json::json!({"sessionId": "initial-codex"}),
                        other => panic!("unexpected native request: {other}"),
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
            let client = scope
                .spawn(config, "codex-live-fresh-contention")
                .await
                .unwrap();
            client.ready().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let proposal = client.prepare_reset(deadline).await;
            let original = Arc::clone(&proposal);
            let (confirmed, prepared) =
                tokio::task::spawn_blocking(move || original.test_commit_fresh(deadline))
                    .await
                    .unwrap()
                    .unwrap();
            assert!(confirmed);
            let prepared = prepared.expect("the exact Fresh attempt committed");

            let supervisor = &scope.state.acp_supervisor;
            let install = proposal.test_install_fresh_admission(prepared, deadline);
            tokio::pin!(install);
            {
                let _snapshot = supervisor.lifecycle.lock().unwrap();
                let mut cx = std::task::Context::from_waker(futures_util::task::noop_waker_ref());
                assert!(std::future::Future::poll(install.as_mut(), &mut cx).is_pending());
                assert!(!proposal
                    .test_admission()
                    .store
                    .storage()
                    .instance_lifecycle_lock_is_held_for_test(&client.id));
                assert!(supervisor.workers.try_lock().is_ok());
            }
            assert!(install.await);
            let admitted = client.lease.admission().unwrap().establishment.unwrap();
            assert_eq!(admitted.id, proposal.attempt().id);
            assert_eq!(
                native.requests(),
                ["initialize", "session/new"],
                "admission waits without issuing a second Native New"
            );
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn deferred_installation_reuses_the_exact_running_original_after_its_deadline() {
    for mode in ["resume", "stop", "replacement"] {
        managed::with_managed(|scope| Box::pin(async move {
                let directory = scope.tempdir();
                let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", |request| {
                    let result = match request["method"].as_str()? {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                        "session/new" => serde_json::json!({"sessionId":"deadline-original-native"}),
                        _ => return None,
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
                let supervisor = scope.state.acp_supervisor.clone();
                let store = scope.state.acp_event_store.clone();
                let writer = Arc::downgrade(&supervisor);
                let (observed, recovery) = tokio::sync::oneshot::channel();
                *supervisor.installation_recovery.lock().unwrap() = Some(Box::new(move |lease, client, deadline| {
                    let (entered, ready) = std::sync::mpsc::sync_channel(1);
                    let (release, released) = std::sync::mpsc::sync_channel(1);
                    let supervisor = writer.upgrade().unwrap();
                    let writer = Arc::downgrade(&supervisor);
                    supervisor.test_run_on_writer(move || {
                        let supervisor = writer.upgrade().unwrap();
                        let available = supervisor.workers.try_lock().is_ok();
                        entered.send(available).unwrap();
                        released.recv_timeout(Duration::from_secs(20))
                            .expect("the controlled real writer is released");
                    });
                    assert!(
                        ready.recv_timeout(Duration::from_secs(10)).expect("the actual writer is held"),
                        "the writer must be able to acquire workers before the installation reads its FIFO",
                    );
                    assert!(observed.send((lease.clone(), client.clone(), deadline, release)).is_ok());
                }));
                let (id, mut frames) = scope.create_observed(config, "recovery-crosses-deadline").await;
                let (lease, original, deadline, release) =
                    tokio::time::timeout(Duration::from_secs(30), recovery).await.unwrap().unwrap();
                let owner = lease.spawned_runner().expect("actual launched original");
                assert_eq!(original.connected_runner(), Some(owner));
                assert_eq!(lease.session_id(), id);
                assert_eq!(supervisor.running_lease(&id), Some(lease.clone()));
                let birth = crate::process::process_birth_identity(owner.pid).unwrap()
                    .expect("the actual original is live");
                assert_eq!(Some(crate::process::process_birth_fingerprint(&birth)), owner.birth_fingerprint);
                tokio::time::sleep_until(deadline + Duration::from_millis(10)).await;
                assert!(tokio::time::Instant::now() > deadline);
                release.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !lease.retirement().has_deferred() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.expect("actual deadline failure retains its original installation");
                assert_eq!(supervisor.running_lease(&id), Some(lease.clone()));
                assert_eq!(crate::process::process_birth_fingerprint(&crate::process::process_birth_identity(owner.pid).unwrap().unwrap()), crate::process::process_birth_fingerprint(&birth));
                let record = worker_registry::load_strict(&id).unwrap().unwrap();
                assert!(owner.owns_record(&record));
                if mode != "resume" {
                    scope.stop_observed_original(&lease).await;
                    assert!(!supervisor.resume_deferred(&id).await.unwrap());
                    assert!(supervisor.running_lease(&id).is_none());
                    assert!(!supervisor.process_control.is_alive(owner));
                    if mode == "replacement" {
                        let (config, replacement_peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", |request| {
                            let result = match request["method"].as_str()? {
                                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                                "session/load" => {
                                    assert_eq!(request["params"]["sessionId"], "deadline-original-native");
                                    serde_json::json!({})
                                }
                                "session/new" => panic!("the retained replacement must Load the original"),
                                _ => return None,
                            };
                            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                        });
                        let replacement = scope.resume_stopped(&id, config).await;
                        replacement.ready().await;
                        let replacement_client = replacement.actual();
                        let replacement_owner = replacement_client.connected_runner().unwrap();
                        assert_ne!(replacement_owner, owner);
                        let replacement_lease = supervisor.running_lease(&id).unwrap();
                        assert_ne!(replacement_lease, lease);
                        // Native usability precedes these final SDK publications.
                        tokio::time::timeout(Duration::from_secs(10), async {
                            let mut assigned = false;
                            let mut capabilities = false;
                            while !assigned || !capabilities {
                                let frame = frames.recv().await.expect("actual replacement publication");
                                if frame.session_id != id
                                    || frame.worker_generation != Some(replacement_lease.epoch())
                                {
                                    continue;
                                }
                                match frame.event.as_ref() {
                                    Event::AcpSessionAssigned { acp_session_id, .. }
                                        if acp_session_id == "deadline-original-native" => assigned = true,
                                    Event::PromptCapabilities { .. } => capabilities = true,
                                    _ => {}
                                }
                            }
                        }).await.expect("the exact replacement's assignment and capabilities are durable");
                        let flush = supervisor.clone();
                        tokio::task::spawn_blocking(move || flush.flush_events()).await.unwrap();
                        let prefix = store.highest_seq(&id).unwrap();
                        let bytes = std::fs::read(worker_registry::record_path(&id).unwrap()).unwrap();
                        assert!(!supervisor.resume_deferred(&id).await.unwrap());
                        supervisor.test_assert_installed_client(&id, &replacement_client).await;
                        assert_eq!(supervisor.running_lease(&id), Some(replacement_lease));
                        assert!(supervisor.process_control.is_alive(replacement_owner));
                        assert_eq!(store.highest_seq(&id).unwrap(), prefix);
                        assert_eq!(std::fs::read(worker_registry::record_path(&id).unwrap()).unwrap(), bytes);
                        assert_eq!(replacement_peer.requests().iter().filter(|method| method.as_str() == "session/load").count(), 1);
                    }
                    eprintln!("deferred installation {mode} assertions completed before cleanup: {id}");
                    return;
                }
                let resumed = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        match supervisor.resume_deferred(&id).await {
                            Err(error) if error.is_registry_busy() => {
                                assert_eq!(supervisor.running_lease(&id), Some(lease.clone()));
                                assert!(lease.retirement().has_deferred());
                                assert!(supervisor.process_control.is_alive(owner));
                                tokio::task::yield_now().await;
                            }
                            result => break result,
                        }
                    }
                }).await.expect("bounded retry of retained installation");
                assert!(matches!(resumed, Ok(true)), "the exact Running original must resume, not retire: {resumed:?}");
                let managed = scope.observe_external_resume(id.clone(), frames.resubscribe()).await;
                supervisor.test_assert_installed_client(&id, &original).await;
                tokio::time::timeout(Duration::from_secs(10), supervisor.wait_until_ready(&id)).await.unwrap().unwrap();
                assert_eq!(supervisor.running_lease(&id), Some(lease.clone()));
                assert_eq!(original.connected_runner(), Some(owner));
                assert_eq!(crate::process::process_birth_fingerprint(&crate::process::process_birth_identity(owner.pid).unwrap().unwrap()), crate::process::process_birth_fingerprint(&birth));
                assert!(owner.owns_record(&worker_registry::load_strict(&id).unwrap().unwrap()));
                let flush = supervisor.clone();
                tokio::task::spawn_blocking(move || flush.flush_events()).await.unwrap();
                let rows = store.replay_from(&id, 0).unwrap();
                let assigned = |event: &Event| matches!(event, Event::AcpSessionAssigned { acp_session_id, .. } if acp_session_id.as_str() == "deadline-original-native");
                assert_eq!(rows.iter().filter(|row| assigned(&row.event)).count(), 1, "the original SDK assignment must commit exactly once");
                let mut actual = Vec::new();
                while let Ok(frame) = frames.try_recv() {
                    if frame.session_id == id { actual.push(frame); }
                }
                assert_eq!(actual.iter().filter(|frame| assigned(&frame.event)).count(), 1, "the original SDK assignment must broadcast exactly once");
                assert!(actual.windows(2).all(|pair| pair[0].seq < pair[1].seq));
                assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/new").count(), 1);
                assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "initialize").count(), 1);
                assert!(!lease.retirement().has_deferred());
                managed.stop_session().await;
                eprintln!("deferred installation {mode} assertions completed before cleanup: {id}");
            })).await;
    }
}

// Bind immediately before the controlled physical dispatch, then contend on the
// real registry so the retained payload is Registration rather than Installation.
async fn deferred_original_registration_case(mode: &'static str) {
    managed::with_managed(|scope| Box::pin(async move {
        use crate::session::initial_launch;
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let directory = scope.tempdir();
        let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
            if mode == "handshake" && request["method"] == "initialize" {
                return Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"initialization failed"}}));
            }
            if mode == "tolerated-handshake" && request["method"] == "session/new" {
                return Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"session establishment failed"}}));
            }
            let result = match request["method"].as_str()? {
                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                "session/new" => serde_json::json!({"sessionId":"deferred-bound-original"}),
                "session/prompt" => panic!("retained setup must not deliver a prompt"),
                _ => return None,
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        });
        let mut interrupted_options = None;
        let interrupted = if mode == "interrupted" {
            let (gate, release, observed) = scope.gate();
            interrupted_options = Some(crate::acp::acp_client::SdkTestOptions {
                initialize_response_application: Some(gate),
                ..Default::default()
            });
            Some((observed, release))
        } else { None };
        let (born, birth) = tokio::sync::oneshot::channel();
        let (release_birth, released_birth) = tokio::sync::oneshot::channel();
        let release_birth = scope.hold_release(release_birth);
        assert!(crate::acp::acp_client::OWNED_BIRTH_GATE.lock().unwrap().replace((born, released_birth)).is_none());
        let (registered, registration) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let release = scope.hold_release(release);
        assert!(crate::acp::acp_client::OWNED_REGISTRATION_GATE.lock().unwrap().replace((registered, released)).is_none());
        let (id, frames) = scope.create_observed(config, mode).await;
        let lease = tokio::time::timeout(Duration::from_secs(10), birth).await.unwrap().unwrap();
        let admission = lease.admission().unwrap();
        assert_eq!(lease.session_id(), id);
        initial_launch::record(&id, admission.generation, &initial_launch::Acceptance::capture("deferred-original")).unwrap();
        let expected = initial_launch::pending(&id).unwrap();
        release_birth.release();
        let owner = tokio::time::timeout(Duration::from_secs(10), registration).await.unwrap().unwrap();
        assert!(owner.birth_fingerprint.is_some());
        let record = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match worker_registry::load_strict(&id) {
                    Ok(Some(record)) if owner.owns_record(&record) => break record,
                    Ok(_) => {}
                    Err(error) if error.is::<worker_registry::RegistryBusy>() => {}
                    Err(error) => panic!("original registration observation failed: {error:#}"),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let registry = worker_registry::acquire_registry_lock(&id).unwrap();
        if mode == "reload-before-deferral" {
            // The original was admitted and born, but its first Registration
            // deferral has not returned through fallback or spawn error handling.
            crate::plugin::reload_registry();
            assert_ne!(initial_launch::Acceptance::capture("reloaded").registry, expected.as_ref().unwrap().acceptance.registry);
        }
        release.release();
        tokio::time::timeout(Duration::from_secs(20), scope.state.session_service.work.drain()).await.unwrap();
        let supervisor = scope.state.acp_supervisor.clone();
        assert_eq!(supervisor.test_deferred_registration(&id), Some(false));
        assert_eq!(initial_launch::pending(&id).unwrap(), expected);
        assert!(peer.requests().is_empty(), "the original connection has not initialized");
        let contended = supervisor.resume_deferred(&id).await;
        assert!(matches!(&contended, Err(error) if error.is_registry_busy()),
            "the exact retained original must defer on registry contention: {contended:?}");
        assert_eq!(supervisor.current_lease(&id), Some(lease.clone()));
        drop(registry);
        if mode != "reload-before-deferral" {
            crate::plugin::reload_registry();
        }
        assert_ne!(initial_launch::Acceptance::capture("reloaded").registry, expected.as_ref().unwrap().acceptance.registry);
        let original_row = admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap();
        if !matches!(mode, "resume" | "reload-before-deferral") {
            scope.prepare_observed_original_retirement(&lease).await;
        }
        let mut injected_generation = None;
        match mode {
            "generation" | "producer" | "archive" | "trash" => {
                admission.store.storage().update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                    match mode {
                        "generation" => {
                            row.lifecycle_generation += 1;
                            row.rebase_acp_generation(admission.store.storage())?;
                            injected_generation = Some((row.lifecycle_generation, row.acp_establishment.clone()));
                        }
                        "archive" => row.archived_at = Some(crate::time::Timestamp::now()),
                        "trash" => row.trashed_at = Some(crate::time::Timestamp::now()),
                        "producer" => {
                            let Some(crate::acp::establishment::AcpEstablishment::Pending { attempt, .. }) = &mut row.acp_establishment else { panic!("original Pending attempt"); };
                            attempt.producer = Some(uuid::Uuid::new_v4());
                        }
                        _ => unreachable!(),
                    }
                    Ok(())
                }).unwrap();
            }
            "record" | "fingerprint" => {
                let mut successor = record.clone();
                if mode == "record" { successor.generation += 1; }
                else { successor.runner_identity = None; }
                worker_registry::save(&successor).unwrap();
            }
            "approval" => {
                initial_launch::complete(&id, admission.generation).unwrap();
                initial_launch::record(&id, admission.generation, &initial_launch::Acceptance::capture("different-approval")).unwrap();
            }
            "original-fingerprint" => supervisor.test_forget_deferred_birth_fingerprint(&id),
            "stop" => { worker_registry::request_stop(&record).unwrap(); }
            "cancel" => lease.cancellation().cancel(),
            _ => {}
        }
        let retained = initial_launch::pending(&id).unwrap();
        if !matches!(mode, "resume" | "reload-before-deferral") {
            let resumed = match interrupted_options.take() {
                Some(options) => AcpClient::with_sdk_test_options(options, supervisor.resume_deferred(&id)).await,
                None => supervisor.resume_deferred(&id).await,
            };
            assert!(resumed.is_err(), "{mode}: {resumed:?}");
            assert_eq!(initial_launch::pending(&id).unwrap(), retained, "{mode}");
            if let Some((interrupted, release)) = interrupted {
                tokio::time::timeout(Duration::from_secs(5), interrupted).await.unwrap().unwrap();
                assert_eq!(supervisor.test_deferred_registration(&id), Some(false));
                assert_eq!(peer.requests(), ["initialize"], "an interrupted handshake cannot issue New");
                lease.cancellation().cancel();
                release.release();
            }
            if mode == "handshake" {
                assert_eq!(supervisor.test_deferred_registration(&id), None,
                    "owned Native initialization failure retires the original Registration");
                assert!(!supervisor.process_control.is_alive(owner),
                    "the failed initializing original has been physically retired");
            }
            if mode == "tolerated-handshake" {
                assert_eq!(supervisor.test_deferred_registration(&id), Some(false),
                    "a tolerated establishment failure is not successful Registration");
                assert_eq!(supervisor.current_lease(&id), Some(lease.clone()));
                assert!(supervisor.resume_deferred(&id).await.is_err(),
                    "retrying a completed failed handshake cannot issue it again");
                assert_eq!(supervisor.test_deferred_registration(&id), None,
                    "the second refusal retires terminal Registration rather than pinning it");
                assert_eq!(initial_launch::pending(&id).unwrap(), retained,
                    "terminal retirement cannot consume the original approval");
                assert_eq!(peer.requests(), ["initialize", "session/new"]);
            }
            assert!(!peer.requests().iter().any(|method| method == "session/prompt"));
            assert!(peer.requests().iter().filter(|method| method.as_str() == "initialize").count() <= 1);
            assert!(peer.requests().iter().filter(|method| method.as_str() == "session/new").count() <= 1);
            // Undo only the deliberately injected fixture fields. Preserve any
            // retirement, publication or registry deletion performed by the actor.
            if matches!(mode, "generation" | "producer" | "archive" | "trash") {
                admission.store.storage().update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                    match mode {
                        "generation" => {
                            let (generation, authority) = injected_generation.as_ref().expect("captured synthetic rebase");
                            if row.lifecycle_generation == *generation && &row.acp_establishment == authority {
                                let (
                                    Some(crate::acp::establishment::AcpEstablishment::Pending { attempt, .. }),
                                    Some(crate::acp::establishment::AcpEstablishment::Pending { attempt: original, .. }),
                                ) = (&mut row.acp_establishment, &original_row.acp_establishment) else {
                                    panic!("the exact injected Pending authority remains unchanged");
                                };
                                attempt.generation = original.generation;
                                attempt.context = original.context;
                                row.lifecycle_generation = original_row.lifecycle_generation;
                            }
                        }
                        "archive" => row.archived_at = original_row.archived_at,
                        "trash" => row.trashed_at = original_row.trashed_at,
                        "producer" => {
                            if let (
                                Some(crate::acp::establishment::AcpEstablishment::Pending { attempt, .. }),
                                Some(crate::acp::establishment::AcpEstablishment::Pending { attempt: original, .. }),
                            ) = (&mut row.acp_establishment, &original_row.acp_establishment) {
                                if attempt.id == original.id { attempt.producer = original.producer; }
                            }
                        }
                        _ => unreachable!(),
                    }
                    Ok(())
                }).unwrap();
            }
            if matches!(mode, "record" | "fingerprint") {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match worker_registry::load_strict(&id) {
                            Ok(Some(mut current)) => {
                                if current.pid == record.pid {
                                    if mode == "record" && current.generation == record.generation + 1 {
                                        current.generation = record.generation;
                                        worker_registry::save(&current).unwrap();
                                    } else if mode == "fingerprint" && current.runner_identity.is_none() {
                                        current.runner_identity.clone_from(&record.runner_identity);
                                        worker_registry::save(&current).unwrap();
                                    }
                                }
                                break;
                            }
                            Ok(None) => break,
                            Err(error) if error.is::<worker_registry::RegistryBusy>() => tokio::task::yield_now().await,
                            Err(error) => panic!("restore injected registration fields: {error:#}"),
                        }
                    }
                }).await.unwrap();
            }
            assert_eq!(supervisor.current_lease(&id), Some(lease.clone()),
                "the native controller still owns this original's retirement ACK: {mode}");
            if mode == "stop" {
                // The raw marker exercises refusal before a public Stop driver
                // exists. Complete that same original's cancellation/teardown;
                // keep its marker and leave the native ACK to the prepared owner.
                lease.cancellation().cancel();
                supervisor.reap_failed_launch(&lease).await;
            }
            eprintln!("deferred Registration negative {mode}: settling its exact prepared retirement");
            scope.retire_observed_original(&lease).await;
            eprintln!("deferred Registration negative {mode}: original physical and native retirement settled");
            return;
        }
        let (installed, installation) = tokio::sync::oneshot::channel();
        let (release_install, released_install) = tokio::sync::oneshot::channel();
        let release_install = scope.hold_release(release_install);
        assert!(crate::acp::supervisor::launch::OWNED_INSTALL_GATE.lock().unwrap().replace((installed, released_install)).is_none());
        let retry = tokio::spawn({
            let supervisor = supervisor.clone();
            let id = id.clone();
            async move { supervisor.resume_deferred(&id).await }
        });
        let original = tokio::time::timeout(Duration::from_secs(10), installation).await.unwrap().unwrap();
        assert_eq!(original.connected_runner(), Some(owner));
        assert!(initial_launch::pending(&id).unwrap().is_none());
        let workers = supervisor.workers.lock().await;
        crate::plugin::reload_registry();
        release_install.release();
        assert!(matches!(retry.await.unwrap(), Err(SupervisorError::RegistryBusy)));
        drop(workers);
        assert!(supervisor.resume_deferred(&id).await.unwrap());
        let managed = scope.observe_external_resume(id.clone(), frames).await;
        supervisor.test_assert_installed_client(&id, &original).await;
        managed.ready().await;
        assert_eq!(supervisor.running_lease(&id), Some(lease));
        assert_eq!(original.connected_runner(), Some(owner));
        assert_eq!(peer.requests(), ["initialize", "session/new"]);
        assert!(initial_launch::pending(&id).unwrap().is_none());
        assert!(!supervisor.resume_deferred(&id).await.unwrap());
        let flush = supervisor.clone();
        tokio::task::spawn_blocking(move || flush.flush_events()).await.unwrap();
        let rows = scope.state.acp_event_store.replay_from(&id, 0).unwrap();
        assert_eq!(rows.iter().filter(|row| matches!(row.event.as_ref(), Event::AcpSessionAssigned { .. })).count(), 1);
        managed.stop_session().await;
    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn deferred_registration_settles_only_its_original_bound_handshake_across_reload() {
    deferred_original_registration_case("resume").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn deferred_registration_survives_reload_before_its_first_deferral_returns() {
    deferred_original_registration_case("reload-before-deferral").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn deferred_registration_refuses_stale_or_failed_originals_without_consuming_approval() {
    deferred_original_registration_case("handshake").await;
}

macro_rules! deferred_registration_negative {
    ($($name:ident => $mode:literal),+ $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            #[serial_test::serial]
            async fn $name() {
                deferred_original_registration_case($mode).await;
            }
        )+
    };
}

deferred_registration_negative! {
    deferred_registration_refuses_tolerated_handshake => "tolerated-handshake",
    deferred_registration_refuses_interrupted_handshake => "interrupted",
    deferred_registration_refuses_changed_generation => "generation",
    deferred_registration_refuses_changed_producer => "producer",
    deferred_registration_refuses_successor_record => "record",
    deferred_registration_refuses_missing_registry_fingerprint => "fingerprint",
    deferred_registration_refuses_missing_original_fingerprint => "original-fingerprint",
    deferred_registration_refuses_replaced_approval => "approval",
    deferred_registration_refuses_archived_original => "archive",
    deferred_registration_refuses_trashed_original => "trash",
    deferred_registration_refuses_stop => "stop",
    deferred_registration_refuses_cancel => "cancel",
}

struct RetirementCheckpointStore {
    inner: Arc<dyn crate::session::SessionStore>,
    before_commit_failure: bool,
    after_commit: std::sync::Mutex<Option<Box<dyn FnOnce() -> anyhow::Result<()> + Send>>>,
    committed: std::sync::atomic::AtomicUsize,
}

impl crate::session::SessionStore for RetirementCheckpointStore {
    fn storage(&self) -> &crate::session::Storage {
        self.inner.storage()
    }

    fn load(&self) -> anyhow::Result<Vec<crate::session::Instance>> {
        self.inner.load()
    }

    fn try_load(&self) -> anyhow::Result<Option<Vec<crate::session::Instance>>> {
        self.inner.try_load()
    }

    fn check_available(&self) -> anyhow::Result<()> {
        self.inner.check_available()
    }

    fn configuration(
        &self,
        profile: Option<&str>,
    ) -> anyhow::Result<crate::session::config::Config> {
        self.inner.configuration(profile)
    }

    fn commit(&self, mutation: &mut crate::session::SessionMutation<'_>) -> anyhow::Result<()> {
        self.inner.commit(mutation)
    }

    fn managed_capture_store_is_exclusive(
        &self,
        current: &crate::session::Instance,
        backend: crate::agents::SessionCaptureBackend,
        current_store: &std::path::Path,
    ) -> anyhow::Result<bool> {
        self.inner
            .managed_capture_store_is_exclusive(current, backend, current_store)
    }

    fn commit_sandbox_checkpoint(
        &self,
        checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
    ) -> anyhow::Result<()> {
        self.inner.commit_sandbox_checkpoint(checkpoint)
    }

    fn migrate_sandbox_store(
        &self,
        id: &str,
        runtime: &crate::containers::ContainerRuntime,
    ) -> anyhow::Result<()> {
        self.inner.migrate_sandbox_store(id, runtime)
    }

    fn commit_metadata_checkpoint(
        &self,
        mutation: &mut crate::session::SessionMutation<'_>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.before_commit_failure,
            "injected pre-checkpoint storage failure"
        );
        self.inner.commit_metadata_checkpoint(mutation)?;
        self.committed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(after) = self.after_commit.lock().unwrap().take() {
            after()?;
        }
        Ok(())
    }
}

async fn checkpoint_prepared_original(
    prepared: Arc<crate::server::acp_events::BindingRetirement>,
    store: Arc<dyn crate::session::SessionStore>,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        let id = prepared.target.lease.as_ref().unwrap().session_id();
        let _native = store.storage().acquire_instance_lifecycle_lock(id)?;
        prepared.commit_under_native_lock(store.as_ref())
    })
    .await
    .unwrap()
}

// Stop at the actual Registration boundary, before Initialize or any native
// establishment RPC, and retain this constructor's controller checkpoint.
async fn prepare_creation_retirement_race(
    scope: &mut managed::ManagedScope,
    failed_initialize: bool,
) -> (crate::acp::runner_lifecycle::Lease, managed::NativePeer) {
    let directory = scope.tempdir();
    let (config, peer) = scope.native_peer(
        directory.path().into(),
        "gemini",
        "gemini",
        move |request| {
            match request["method"].as_str()? {
                "initialize" => {}
                "session/new" | "session/load" | "session/prompt" => {
                    panic!("retirement cannot issue New, Load or a prompt")
                }
                _ => return None,
            }
            if failed_initialize {
                Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"initialization failed"}}))
            } else {
                Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":1,"agentCapabilities":{}}}))
            }
        },
    );
    let (born, birth) = tokio::sync::oneshot::channel();
    let (release_birth, released_birth) = tokio::sync::oneshot::channel();
    let release_birth = scope.hold_release(release_birth);
    assert!(crate::acp::acp_client::OWNED_BIRTH_GATE
        .lock()
        .unwrap()
        .replace((born, released_birth))
        .is_none());
    let (registered, registration) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let release = scope.hold_release(release);
    assert!(crate::acp::acp_client::OWNED_REGISTRATION_GATE
        .lock()
        .unwrap()
        .replace((registered, released))
        .is_none());
    let (id, _frames) = scope
        .create_observed(config, "released-creation-race")
        .await;
    let lease = tokio::time::timeout(Duration::from_secs(10), birth)
        .await
        .unwrap()
        .unwrap();
    let admission = lease.admission().unwrap();
    crate::session::initial_launch::record(
        &id,
        admission.generation,
        &crate::session::initial_launch::Acceptance::capture("retirement-race-original"),
    )
    .unwrap();
    release_birth.release();
    let owner = tokio::time::timeout(Duration::from_secs(10), registration)
        .await
        .unwrap()
        .unwrap();
    let record = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match worker_registry::load_strict(&id) {
                Ok(Some(record)) if owner.owns_record(&record) => break record,
                Ok(_) => {}
                Err(error) if error.is::<worker_registry::RegistryBusy>() => {}
                Err(error) => panic!("original registration observation: {error:#}"),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(owner.owns_record(&record));
    let registry = worker_registry::acquire_registry_lock(&id).unwrap();
    release.release();
    tokio::time::timeout(
        Duration::from_secs(20),
        scope.state.session_service.work.drain(),
    )
    .await
    .unwrap();
    assert_eq!(
        scope.state.acp_supervisor.test_deferred_registration(&id),
        Some(false)
    );
    assert!(peer.requests().is_empty());
    drop(registry);
    scope.prepare_observed_original_retirement(&lease).await;
    (lease, peer)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn released_creation_ack_rechecks_original_custody() {
    managed::with_managed(|scope| Box::pin(async move {
        use crate::acp::establishment::{AcpEstablishment, CreationStage, EstablishmentBlockReason, EstablishmentDispatch, EstablishmentOrigin};
        let (lease, peer) = prepare_creation_retirement_race(scope, true).await;
        let id = lease.session_id().to_owned();
        let supervisor = scope.state.acp_supervisor.clone();
        let admission = lease.admission().unwrap();
        let approval = crate::session::initial_launch::pending(&id).unwrap();
        assert!(supervisor.resume_deferred(&id).await.is_err());
        let prepared = scope.prepared_observed_original_retirement(&lease);
        let projection = lease.retirement().establishment_projection().unwrap();
        let delivery = projection.delivery().unwrap();
        assert_eq!(delivery.failure, Some(EstablishmentBlockReason::NotIssued));
        assert!(delivery.receipt.is_none());
        assert!(delivery.original);
        assert_eq!(peer.requests(), ["initialize"], "the actual original failed before any New/Load RPC");
        assert!(!supervisor.process_control.is_alive(lease.spawned_runner().unwrap()));
        let row = admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap();
        assert!(matches!(&row.acp_establishment,
            Some(AcpEstablishment::Pending { attempt, dispatch: Some(EstablishmentDispatch::Unissued) })
                if matches!(attempt.origin, EstablishmentOrigin::Creation { stage: CreationStage::Ready })
                    && attempt.producer.is_none() && attempt.id == delivery.attempt.id));
        let row_before = serde_json::to_value(&row).unwrap();
        let prefix = scope.state.acp_event_store.highest_seq(&id).unwrap();
        let source = lease.native_scope().unwrap().unwrap();
        let retargeted_context = crate::acp::state::NativeEventContext::capture_identity(
            &id,
            row.created_at,
            row.lifecycle_generation + 1,
            admission.store.storage(),
        ).unwrap();
        assert_ne!(retargeted_context, source.context);
        // Every refusal below leaves this same genuine original's row and
        // native checkpoint debt unchanged; only injected transient custody is restored.
        for mode in [
            "scope-before-checkpoint",
            "scope-choice-before-checkpoint",
            "successor-before-checkpoint",
            "scope-cas",
            "projection-cas",
            "successor-cas",
            "before-commit",
            "after-commit",
        ] {
            let removed_delivery = Arc::new(std::sync::Mutex::new(None));
            let replaced_lifecycle = Arc::new(std::sync::Mutex::new(None));
            let changed_scope = Arc::new(std::sync::Mutex::new(None));
            let after_commit: Box<dyn FnOnce() -> anyhow::Result<()> + Send> = {
                let lease = lease.clone();
                let projection = projection.clone();
                let supervisor = supervisor.clone();
                let source = source.clone();
                let removed_delivery = removed_delivery.clone();
                let replaced_lifecycle = replaced_lifecycle.clone();
                let changed_scope = changed_scope.clone();
                Box::new(move || {
                    match mode {
                        "scope-before-checkpoint" | "scope-choice-before-checkpoint" | "scope-cas" => {
                            let current = lease.native_scope().unwrap().unwrap();
                            assert_eq!(current.context, source.context);
                            assert_eq!(current.choice, source.choice);
                            let mut changed = source.clone();
                            if mode == "scope-choice-before-checkpoint" {
                                Arc::make_mut(changed.choice.as_mut().unwrap()).project_path.push_str("/retargeted");
                            } else {
                                changed.context = retargeted_context;
                            }
                            let original_authority = source.choice.as_ref().unwrap().authority;
                            assert!(original_authority.is_some());
                            assert_eq!(changed.choice.as_ref().unwrap().authority, original_authority,
                                "the changed scope must retain the exact attempt authority id");
                            assert!(lease.test_resolve_establishment_scope(&source, changed.clone(), admission.generation));
                            let current = lease.native_scope().unwrap().unwrap();
                            assert_eq!(current.context, changed.context);
                            assert_eq!(current.choice, changed.choice);
                            *changed_scope.lock().unwrap() = Some(changed);
                        }
                        "projection-cas" => {
                            *removed_delivery.lock().unwrap() = projection.test_take_retirement_delivery();
                            assert!(removed_delivery.lock().unwrap().is_some());
                        }
                        "successor-before-checkpoint" | "successor-cas" => {
                            let mut table = supervisor.lifecycle.lock().unwrap();
                            let original = std::mem::replace(&mut *table, crate::acp::runner_lifecycle::LifecycleTable::new(lease.epoch() + 1));
                            let successor = table.admit(lease.session_id(), ResumeKind::Spawn).unwrap();
                            assert_ne!(successor.producer_id(), lease.producer_id());
                            *replaced_lifecycle.lock().unwrap() = Some((original, successor));
                        }
                        "after-commit" => return Err(crate::session::SessionCommitApplied.into()),
                        "before-commit" => unreachable!(),
                        _ => unreachable!(),
                    }
                    Ok(())
                })
            };
            let before_checkpoint = matches!(mode, "scope-before-checkpoint" | "scope-choice-before-checkpoint" | "successor-before-checkpoint");
            let after_commit = if before_checkpoint {
                after_commit().unwrap();
                None
            } else {
                Some(after_commit)
            };
            let store = Arc::new(RetirementCheckpointStore {
                inner: admission.store.clone(),
                before_commit_failure: mode == "before-commit",
                after_commit: std::sync::Mutex::new(after_commit),
                committed: std::sync::atomic::AtomicUsize::new(0),
            });
            let result = checkpoint_prepared_original(prepared.clone(), store.clone()).await;
            assert!(result.is_err(), "{mode}: a stale or uncertain checkpoint cannot ACK");
            if mode == "after-commit" {
                assert!(result.unwrap_err().is::<crate::session::SessionCommitApplied>());
            }
            assert_eq!(store.committed.load(std::sync::atomic::Ordering::SeqCst), usize::from(mode != "before-commit" && !before_checkpoint));
            if mode == "projection-cas" {
                let original = removed_delivery.lock().unwrap().take().unwrap();
                assert!(Arc::ptr_eq(&original, &delivery));
                assert!(projection.test_restore_retirement_delivery(original));
            }
            assert!(projection.retirement_checkpoint_pending(), "{mode}: native checkpoint debt remains");
            assert!(supervisor.acknowledge_retirement(&prepared.target).is_err());
            if matches!(mode, "successor-before-checkpoint" | "successor-cas") {
                let (original, successor) = replaced_lifecycle.lock().unwrap().take().unwrap();
                assert_eq!(supervisor.current_lease(&id), Some(successor));
                *supervisor.lifecycle.lock().unwrap() = original;
            }
            if let Some(changed) = changed_scope.lock().unwrap().take() {
                let current = lease.native_scope().unwrap().unwrap();
                assert_eq!(current.context, changed.context);
                assert_eq!(current.choice, changed.choice);
                assert!(lease.test_resolve_establishment_scope(&changed, source.clone(), admission.generation));
                let current = lease.native_scope().unwrap().unwrap();
                assert_eq!(current.context, source.context);
                assert_eq!(current.choice, source.choice);
                assert_eq!(lease.admission().unwrap().generation, admission.generation);
            }
            assert_eq!(serde_json::to_value(admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap()).unwrap(), row_before);
            assert_eq!(crate::session::initial_launch::pending(&id).unwrap(), approval);
            assert_eq!(peer.requests(), ["initialize"]);
            assert!(Arc::ptr_eq(&projection.delivery().unwrap(), &delivery));
            assert_eq!(scope.state.acp_event_store.highest_seq(&id).unwrap(), prefix,
                "a refused or no-op metadata checkpoint cannot publish replay or readiness");
            assert_eq!(supervisor.current_lease(&id), Some(lease.clone()));
            assert!(projection.retirement_checkpoint_pending());
        }
        // Finish the same prepared original once, after every refusal has
        // demonstrated that it preserved this exact pending checkpoint.
        scope.retire_observed_original(&lease).await;
        assert!(!projection.retirement_checkpoint_pending());
        assert!(supervisor.current_lease(&id).is_none());
        assert_eq!(crate::session::initial_launch::pending(&id).unwrap(), approval);
        assert_eq!(peer.requests(), ["initialize"]);
        assert_eq!(serde_json::to_value(admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap()).unwrap(), row_before);
    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn released_creation_metadata_does_not_ack_a_live_original() {
    managed::with_managed(|scope| Box::pin(async move {
        let (gate, release, entered) = scope.gate();
        let options = crate::acp::acp_client::SdkTestOptions {
            initialize_response_application: Some(gate),
            ..Default::default()
        };
        let (lease, peer) = prepare_creation_retirement_race(scope, false).await;
        let id = lease.session_id().to_owned();
        let supervisor = scope.state.acp_supervisor.clone();
        let admission = lease.admission().unwrap();
        let approval = crate::session::initial_launch::pending(&id).unwrap();
        let prepared = scope.prepared_observed_original_retirement(&lease);
        let retry = scope.spawn_helper({
            let supervisor = supervisor.clone();
            let id = id.clone();
            async move {
                AcpClient::with_sdk_test_options(options, async move {
                    assert!(supervisor.resume_deferred(&id).await.is_err());
                }).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered).await.unwrap().unwrap();
        let projection = lease.retirement().establishment_projection().unwrap();
        let attempt = projection.attempt().unwrap();
        assert!(projection.seal_unissued_establishment(&attempt, lease.producer_id()));
        let delivery = projection.seal_retirement().unwrap();
        assert_eq!(delivery.failure, Some(crate::acp::establishment::EstablishmentBlockReason::NotIssued));
        assert!(delivery.original);
        assert!(!delivery.complete);
        assert!(delivery.receipt.is_none());
        assert_eq!(peer.requests(), ["initialize"], "the real response gate still prevents every establishment RPC");
        let source = lease.native_scope().unwrap().unwrap();
        let store = admission.store.clone();
        let sink = supervisor.sink.clone();
        let original = lease.clone();
        let projecting = projection.clone();
        tokio::task::spawn_blocking(move || {
            let _native = store.storage().acquire_instance_lifecycle_lock(original.session_id()).unwrap();
            let current = original.native_scope().unwrap().unwrap();
            let (_, destination, generation) = projecting.retirement_checkpoint_under_native_lock(
                store.as_ref(), sink.as_ref(), &source,
                crate::acp::event_sender::RetiringCheckpointSource {
                    producer: original.producer_id(),
                    current: &current,
                    expected_context: source.context,
                    expected_choice: source.choice.as_deref().unwrap(),
                },
            ).unwrap();
            assert_eq!(destination.context, source.context);
            assert_eq!(destination.choice, source.choice);
            assert_eq!(generation, original.admission().unwrap().generation);
            let current = original.native_scope().unwrap().unwrap();
            projecting.retirement_checkpoint_under_native_lock(
                store.as_ref(), sink.as_ref(), &destination,
                crate::acp::event_sender::RetiringCheckpointSource {
                    producer: original.producer_id(),
                    current: &current,
                    expected_context: source.context,
                    expected_choice: source.choice.as_deref().unwrap(),
                },
            ).expect("the exact released metadata is recognized while physical retirement is incomplete");
        }).await.unwrap();
        let released = serde_json::to_value(admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap()).unwrap();
        let owner = lease.spawned_runner().unwrap();
        assert!(supervisor.process_control.is_alive(owner));
        assert!(supervisor.acknowledge_retirement(&prepared.target).is_err());
        assert_eq!(supervisor.current_lease(&id), Some(lease.clone()));
        assert!(projection.retirement_checkpoint_pending());
        assert_eq!(peer.requests(), ["initialize"]);
        let physical = scope.spawn_helper({
            let supervisor = supervisor.clone();
            let id = id.clone();
            let target = prepared.target.clone();
            async move {
                supervisor.shutdown_captured_and_wait(&id, &target, Duration::from_secs(10)).await.unwrap();
            }
        });
        tokio::time::timeout(Duration::from_secs(10), lease.cancellation().cancelled()).await.unwrap();
        release.release();
        tokio::time::timeout(Duration::from_secs(10), retry).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(10), physical).await.unwrap().unwrap();
        scope.retire_observed_original(&lease).await;
        assert!(!supervisor.process_control.is_alive(owner));
        assert!(supervisor.current_lease(&id).is_none());
        assert!(!projection.retirement_checkpoint_pending());
        assert_eq!(peer.requests(), ["initialize"]);
        assert_eq!(crate::session::initial_launch::pending(&id).unwrap(), approval);
        assert_eq!(serde_json::to_value(admission.store.storage().load().unwrap().into_iter().find(|row| row.id == id).unwrap()).unwrap(), released);
    })).await;
}

async fn managed_attach_original(
    scope: &mut managed::ManagedScope,
    label: &str,
) -> (managed::ManagedClient, managed::NativePeer) {
    let directory = scope.tempdir();
    let (config, peer) =
        scope.native_peer(directory.path().into(), "gemini", "gemini", |request| {
            let result = match request["method"].as_str()? {
                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                "session/new" => serde_json::json!({"sessionId":"original-attach-native"}),
                "session/prompt" => serde_json::json!({"stopReason":"end_turn"}),
                _ => return None,
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        });
    let client = scope
        .spawn(config, label)
        .await
        .expect("real original Native");
    client.ready().await;
    (client, peer)
}

#[tokio::test]
#[serial_test::serial]
async fn corrupt_stop_after_borrowed_handshake_preserves_original_actor_for_readmission() {
    managed::with_managed(|scope| {
        Box::pin(async move {
            let (original, peer) = managed_attach_original(scope, "borrowed-corrupt-install").await;
            let id = original.id.clone();
            let identity = original.actual().connected_runner().unwrap();
            let original_record = worker_registry::load_strict(&id).unwrap().unwrap();
            let methods = peer.requests();
            let original_supervisor = scope.state.acp_supervisor.clone();
            let control = Arc::new(ObservedProcessControl::default());
            let observed = control.clone();
            let attached = scope
                .adopt_with(original, false, || async {
                    let supervisor = Arc::new(
                        Supervisor::new(original_supervisor.sink.clone())
                            .with_native_admission()
                            .with_process_control(control),
                    );
                    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                    assert!(ATTACH_INSTALL_GATE
                        .lock()
                        .unwrap()
                        .replace((entered_tx, release_rx))
                        .is_none());
                    let attaching = tokio::spawn({
                        let supervisor = supervisor.clone();
                        let id = id.clone();
                        let cwd = original_record.cwd.clone();
                        async move { supervisor.attach(id, cwd, vec![], false, None).await }
                    });
                    tokio::time::timeout(Duration::from_secs(10), entered_rx)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        peer.requests(),
                        methods,
                        "attachment must not issue Native management RPCs"
                    );
                    let stop_path = worker_registry::record_path(&id)
                        .unwrap()
                        .with_extension("stop");
                    std::fs::write(&stop_path, b"{\"token\":").unwrap();
                    release_tx.send(()).unwrap();
                    let result = tokio::time::timeout(Duration::from_secs(10), attaching)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(matches!(
                        result,
                        Err(SupervisorError::Acp(AcpError::RetainedRuntimeUnavailable(
                            _
                        )))
                    ));
                    assert!(!supervisor.is_owned(&id).await);
                    assert!(observed.signals().is_empty());
                    assert!(observed.scopes().is_empty());
                    let after = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            match worker_registry::load_strict(&id) {
                                Ok(Some(record)) => break record,
                                Err(error) if error.is::<worker_registry::RegistryBusy>() => {
                                    tokio::task::yield_now().await;
                                }
                                other => panic!("read retained original record: {other:?}"),
                            }
                        }
                    })
                    .await
                    .expect("retained original registry becomes readable");
                    assert!(identity.owns_record(&after));
                    assert_eq!(after.scope, original_record.scope);
                    assert_eq!(
                        after.stored_acp_session_id,
                        original_record.stored_acp_session_id
                    );
                    assert_eq!(
                        crate::process::process_birth_fingerprint(
                            &crate::process::process_birth_identity(identity.pid)
                                .unwrap()
                                .unwrap(),
                        ),
                        identity.birth_fingerprint.unwrap(),
                    );
                    std::fs::remove_file(stop_path).unwrap();
                })
                .await;
            attached.ready().await;
            assert_eq!(attached.actual().connected_runner(), Some(identity));
            assert_eq!(peer.requests(), methods);
            assert!(observed.signals().is_empty());
            assert!(observed.scopes().is_empty());
            attached
                .shutdown()
                .await
                .expect("checked original retirement");
        })
    })
    .await;
}

/// Reaps the runner and aborts its handshake, including when attach fails.
pub(crate) struct AttachBackgroundAgentFixture {
    pub(crate) store: Arc<crate::acp::event_store::EventStore>,
    pub(crate) client: managed::ManagedClient,
    pub(crate) peer: managed::NativePeer,
    pub(crate) native: crate::process::CapturedProcess,
    pub(crate) task_transcript: std::path::PathBuf,
}

async fn publish_native_background_start(
    client: &mut managed::ManagedClient,
    peer: &managed::NativePeer,
    store: &crate::acp::event_store::EventStore,
    frame: serde_json::Value,
    trackable: bool,
    matches: impl Fn(&Event) -> bool,
) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            peer.send(frame.clone()).await;
            loop {
                let event = client
                    .recv()
                    .await
                    .expect("original Native observer remains open until resource publication");
                if matches(&event) {
                    break;
                }
            }
            if !trackable
                || store
                    .replay_from(&client.id, 0)
                    .expect("durable original resource history")
                    .iter()
                    .any(|stored| {
                        matches(stored.event.as_ref()) && stored.metadata.resource_witness.is_some()
                    })
            {
                return;
            }
            // A producer-side try-lock may admit only history. A fresh
            // genuine Native observation, not that history, must start I/O.
        }
    })
    .await
    .expect("actual Native resource observation reaches first I/O");
}

pub(crate) async fn managed_background_original(
    scope: &mut managed::ManagedScope,
    label: &str,
    output_file: &str,
    open_task: Option<&str>,
    failed_main: bool,
) -> AttachBackgroundAgentFixture {
    use crate::acp::event_sender::EventScope;
    let workdir = scope.tempdir();
    let test_name = std::thread::current()
        .name()
        .expect("managed libtest name")
        .to_owned();
    let inspection = scope.inspect_next_runner(&test_name);
    let mut fail_next_prompt = failed_main;
    let agent_key = if open_task.is_some() {
        "claude"
    } else {
        "gemini"
    };
    let (config, peer) = scope.native_peer(
        workdir.path().to_path_buf(),
        agent_key,
        agent_key,
        move |request| {
            let id = request.get("id")?;
            let result = match request["method"].as_str()? {
                "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                "session/new" => serde_json::json!({"sessionId":"background-native"}),
                "session/prompt" if fail_next_prompt => {
                    fail_next_prompt = false;
                    return Some(serde_json::json!({"jsonrpc":"2.0","id":id,
                                "error":{"code":-32603,"message":"original failed main"}}));
                }
                "session/prompt" => serde_json::json!({"stopReason":"end_turn"}),
                _ => return None,
            };
            Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
        },
    );
    let mut client = scope
        .spawn(config, label)
        .await
        .expect("real Native launch");
    client.ready().await;
    let proof = inspection
        .native_spawn_proof(&client.lease)
        .expect("original Native birth observation")
        .expect("actual Native child");
    let native = crate::process::CapturedProcess::capture(proof.pid, &proof.birth)
        .expect("capture original Native incarnation")
        .expect("Native is still alive");
    let receipt = client
        .actual()
        .establishment_projection()
        .unwrap()
        .receipt_snapshot()
        .expect("actual Applied receipt");
    let native_session = receipt.session_id().expect("actual Native SID").to_owned();
    let task_transcript = if open_task.is_some() {
        let home = client
            .actual()
            .native_store
            .as_ref()
            .filter(|binding| binding.agent == agent_key && binding.filesystem == "host")
            .and_then(|binding| binding.stores.first())
            .expect("the actual Claude task's original host store")
            .clone();
        let project =
            home.join("projects")
                .join(crate::session::capture::encode_claude_project_path(
                    &workdir.path().to_string_lossy(),
                ));
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{native_session}.jsonl"));
        std::fs::write(&transcript, "").unwrap();
        transcript
    } else {
        std::path::PathBuf::from(output_file)
    };
    if failed_main {
        scope
            .state
            .acp_supervisor
            .publish_user_prompt(&client.id, "original failed main".into())
            .await;
        client
            .send_prompt("original failed main", &[])
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(client.recv().await.expect("original prompt observer remains open"),
                        Event::Stopped { reason, .. } if reason == "prompt_rejected")
            {}
        })
        .await
        .expect("original correlated Native failure is durable");
    }
    let store = scope.state.acp_event_store.clone();
    if open_task.is_none() {
        publish_native_background_start(&mut client, &peer, &store,
            serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":native_session,"update":{
                    "sessionUpdate":"tool_call_update","toolCallId":"tc-1",
                    "_meta":{"claudeCode":{"toolName":"Agent","toolResponse":{
                        "agentId":"sub-1","description":"do a thing","prompt":"do a thing",
                        "resolvedModel":"test-model","outputFile":output_file,"status":"async_launched"
                    }}}
                }
            }}),
            !output_file.is_empty(),
            |event| matches!(event, Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "sub-1"),
        ).await;
        let launches = store
            .unresolved_background_agent_launches(&client.id)
            .unwrap();
        let launch = launches
            .iter()
            .find(|launch| launch.agent_id == "sub-1")
            .unwrap();
        if output_file.is_empty() {
            // An untrackable launch grants no transcript access.
            assert!(launch.witness.is_none());
        } else {
            assert!(
                launch.witness.is_some(),
                "the actual first resource I/O must mint its durable witness"
            );
            let stored = store.replay_from(&client.id, 0).unwrap().into_iter().find(|stored|
                    matches!(stored.event.as_ref(), Event::BackgroundAgentLaunched { agent_id, .. } if agent_id == "sub-1")
                        && stored.metadata.resource_witness.is_some()).unwrap();
            assert_eq!(stored.metadata.scope, EventScope::HistoryOnly);
            assert_eq!(
                stored.metadata.resource_ref,
                stored
                    .metadata
                    .resource_witness
                    .as_ref()
                    .map(|witness| witness.allocation)
            );
        }
    }
    if let Some(task_id) = open_task {
        publish_native_background_start(&mut client, &peer, &store,
                serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":native_session,"update":{
                        "sessionUpdate":"tool_call_update","toolCallId":"toolu_task",
                        "_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"backgroundTaskId":task_id}}}
                    }
                }}),
                true,
                |event| matches!(event, Event::BackgroundTaskStarted { task_id: actual, .. } if actual == task_id),
            ).await;
        let launches = store
            .unresolved_background_task_launches(&client.id)
            .unwrap();
        assert!(launches
            .iter()
            .find(|launch| launch.task_id == task_id)
            .unwrap()
            .witness
            .is_some());
    }
    AttachBackgroundAgentFixture {
        store,
        client,
        peer,
        native,
        task_transcript,
    }
}

pub(crate) fn fold_background_journal(
    store: &crate::acp::event_store::EventStore,
    id: &str,
) -> crate::acp::state::AcpState {
    let mut state = crate::acp::state::AcpState::new(
        crate::acp::state::AcpSessionId(id.into()),
        crate::acp::state::AgentName("claude".into()),
        None,
    );
    for stored in store.replay_from(id, 0).expect("durable scoped replay") {
        state
            .apply_scoped_event(stored.seq, stored.event.as_ref(), &stored.metadata)
            .unwrap();
    }
    state
}

#[tokio::test]
#[serial_test::serial]
async fn reattached_failed_main_keeps_its_terminal_through_ambient_accounting_and_background_work()
{
    for open_task in [None, Some("surviving-task")] {
        managed::with_managed(|scope| Box::pin(async move {
                let dir = scope.tempdir();
                let transcript = dir.path().join("agent.jsonl");
                std::fs::write(&transcript, "").unwrap();
                let mut fixture = managed_background_original(scope, "retained-failed-background", transcript.to_str().unwrap(), open_task, true).await;
                let failed = fold_background_journal(&fixture.store, &fixture.client.id);
                assert!(!failed.turn_active);
                assert_eq!(failed.sidebar_status(), crate::session::Status::Error);
                let original = fixture.client.actual().connected_runner();
                let methods = fixture.peer.requests();
                fixture.client = scope.adopt(fixture.client, false).await;
                fixture.client.ready().await;
                assert_eq!(fixture.client.actual().connected_runner(), original);
                assert_eq!(fixture.peer.requests(), methods);
                let sid = fixture.client.actual().establishment_projection().unwrap()
                    .receipt_snapshot().unwrap().session_id().unwrap().to_owned();
                fixture.peer.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":sid,"update":{"sessionUpdate":"usage_update","used":300,"size":200000}
                }})).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !matches!(fixture.client.recv().await.expect("retained accounting observer remains open"),
                        Event::UsageUpdated { .. }) {}
                }).await.expect("actual ambient accounting reaches the retained SDK");
                let state = fold_background_journal(&fixture.store, &fixture.client.id);
                assert_eq!(state.sidebar_phase, failed.sidebar_phase);
                assert!(!state.turn_active && state.has_active_background_agent());
                let terminals = fixture.store.replay_from(&fixture.client.id, 0).unwrap();
                assert_eq!(terminals.iter().filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })).count(), 1);
                fixture.client.send_prompt("next explicit input", &[]).await.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !matches!(fixture.client.recv().await.expect("retained prompt observer remains open"),
                        Event::Stopped { reason, .. } if reason == "prompt_complete") {}
                }).await.expect("a distinct explicit prompt completes on the same Native");
                assert_eq!(fixture.client.actual().connected_runner(), original);
                assert_eq!(fixture.peer.requests().iter().filter(|method| method.as_str() == "session/new").count(), 1);
                assert!(!fixture.peer.requests().iter().any(|method| method == "session/cancel"));
                assert!(!fixture.peer.requests().iter().any(|method| method == "session/load"));
                fixture.client.shutdown().await.expect("checked original retirement and checkpoint cleanup");
            })).await;
    }
}

async fn await_background_agent_resolved(
    fixture: &mut AttachBackgroundAgentFixture,
    within: std::time::Duration,
    what: &str,
) -> crate::acp::state::AcpState {
    tokio::time::timeout(within, async {
        while !fixture
            .store
            .unresolved_background_agent_ids(&fixture.client.id)
            .is_empty()
        {
            fixture
                .client
                .recv()
                .await
                .expect("the actual attached observer remains open");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
    fold_background_journal(&fixture.store, &fixture.client.id)
}

#[tokio::test]
#[serial_test::serial]
async fn sandbox_required_reattaches_a_live_host_worker() {
    managed::with_managed(|scope| {
        Box::pin(async move {
            let live = crate::server::test_support::managed_control_session(
                scope,
                "required-live",
                "claude",
                None,
            )
            .await;
            let owner = live.client.actual().connected_runner().unwrap();
            let methods = live.native.requests();
            crate::session::update_config(|config| config.sandbox.required = true).unwrap();
            let attached = scope
                .reconcile_after(live.client, |state, id| async move {
                    let record = worker_registry::load_strict(&id).unwrap().unwrap();
                    state
                        .acp_supervisor
                        .attach(id, record.cwd, record.additional_dirs, false, None)
                        .await
                        .unwrap();
                })
                .await;
            attached.ready().await;
            assert_eq!(attached.actual().connected_runner(), Some(owner));
            assert_eq!(live.native.requests(), methods);
        })
    })
    .await;
}

/// The primary daemon-restart path: the worker `attach` just reached is
/// provably alive, so an orphaned launch with a real transcript resumes
/// tailing instead of being eagerly detached, and the tailer picks up the
/// `end_turn` record already on disk (#4029).
#[tokio::test]
#[serial_test::serial]
async fn attach_resumes_tailing_a_background_agent_that_survived_the_restart() {
    managed::with_managed(|scope| Box::pin(async move {
                let dir = scope.tempdir();
                let transcript = dir.path().join("agent.jsonl");
                std::fs::write(&transcript, "").unwrap();
                let mut fixture = managed_background_original(scope, "attach-survivor", transcript.to_str().unwrap(), None, false).await;
                let original = fixture.client.actual().connected_runner();
                let methods: Vec<_> = fixture.peer.requests().into_iter().filter(|method|
                    matches!(method.as_str(), "session/new" | "session/load" | "session/prompt")).collect();
                fixture.client = scope.adopt_with(fixture.client, false, || async {
                    std::fs::write(&transcript,
                        "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"final answer\"}]}}\n").unwrap();
                }).await;
                fixture.client.ready().await;
                let state = await_background_agent_resolved(&mut fixture, std::time::Duration::from_secs(10), "resumed tailer must observe the actual resource outcome").await;
                assert_eq!(state.background_agents[0].status, crate::acp::state::BackgroundAgentStatus::Completed);
                assert!(state.background_agents[0].warning.is_none(), "no synthetic Detached may precede Completed");
                assert_eq!(fixture.client.actual().connected_runner(), original);
                assert_eq!(fixture.peer.requests().into_iter().filter(|method|
                    matches!(method.as_str(), "session/new" | "session/load" | "session/prompt")).collect::<Vec<_>>(), methods);
                fixture.client.shutdown().await.expect("checked original retirement and checkpoint cleanup");
            })).await;
}

/// A task left open when the daemon restarted may have ended meanwhile:
/// `attach` resumes its transcript tailer, which reads the end already on
/// disk instead of leaving the session busy for good.
#[tokio::test]
#[serial_test::serial]
async fn attach_resumes_tailing_a_background_task_that_ended_during_the_restart() {
    managed::with_managed(|scope| Box::pin(async move {
                let mut fixture = managed_background_original(scope, "attach-task", "", Some("task-1"), false).await;
                assert_eq!(fixture.store.unresolved_background_task_ids(&fixture.client.id), ["task-1"]);
                let original = fixture.client.actual().connected_runner();
                let methods: Vec<_> = fixture.peer.requests().into_iter().filter(|method|
                    matches!(method.as_str(), "session/new" | "session/load" | "session/prompt")).collect();
                let transcript = fixture.task_transcript.clone();
                fixture.client = scope.adopt_with(fixture.client, false, || async {
                    std::fs::write(&transcript,
                        "{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"<task-notification>\\n<task-id>task-1</task-id>\\n<tool-use-id>toolu_task</tool-use-id>\\n<status>completed</status>\\n</task-notification>\"}\n").unwrap();
                }).await;
                fixture.client.ready().await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !fixture.store.unresolved_background_task_ids(&fixture.client.id).is_empty() {
                        fixture.client.recv().await.expect("real attached observer remains open");
                    }
                }).await.expect("resumed first-I/O-backed task tailer observes the retained completion");
                assert_eq!(fixture.client.actual().connected_runner(), original);
                assert_eq!(fixture.peer.requests().into_iter().filter(|method|
                    matches!(method.as_str(), "session/new" | "session/load" | "session/prompt")).collect::<Vec<_>>(), methods);
                fixture.client.shutdown().await.expect("checked original retirement and checkpoint cleanup");
            })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn attach_terminates_a_worker_whose_agent_is_no_longer_allowed() {
    managed::with_managed(|scope| {
        Box::pin(async move {
            crate::session::config::update_config(|config| {
                config.acp.restrict_agents = true;
                config.acp.allowed_agents = vec!["claude".into(), "codex".into()];
            })
            .unwrap();
            let directory = scope.tempdir();
            let (config, peer) = scope.native_peer(
                directory.path().to_path_buf(),
                "codex",
                "codex",
                |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str()? {
                        "initialize" => {
                            serde_json::json!({"protocolVersion":1,"agentCapabilities":{}})
                        }
                        "session/new" => {
                            serde_json::json!({"sessionId":"policy-original-native"})
                        }
                        _ => return None,
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                },
            );
            let original = scope
                .spawn(config, "policy-original")
                .await
                .expect("permitted agent establishes its actual Native");
            original.ready().await;
            let identity = original.actual().connected_runner().unwrap();
            let birth = crate::process::process_birth_identity(identity.pid)
                .unwrap()
                .expect("original runner is alive");
            assert_eq!(
                Some(crate::process::process_birth_fingerprint(&birth)),
                identity.birth_fingerprint
            );
            let runner = crate::process::CapturedProcess::capture(identity.pid, &birth)
                .unwrap()
                .expect("capture exact original runner");
            let requests = peer.requests();
            let original_supervisor = scope.state.acp_supervisor.clone();
            original_supervisor.detach_all().await;
            let supervisor =
                Supervisor::new(original_supervisor.sink.clone()).with_native_admission();
            crate::session::config::update_config(|config| {
                config.acp.allowed_agents = vec!["claude".into()];
            })
            .unwrap();
            let result = supervisor
                .attach(
                    original.id.clone(),
                    directory.path().to_path_buf(),
                    Vec::new(),
                    false,
                    None,
                )
                .await;
            assert!(
                matches!(&result, Err(SupervisorError::AgentNotAllowed(name)) if name == "codex"),
                "expected AgentNotAllowed(codex), got {result:?}"
            );
            assert!(
                worker_registry::load(&original.id).unwrap().is_none(),
                "the disallowed original's registry record must be cleared"
            );
            assert!(
                runner.exited().unwrap(),
                "the exact disallowed runner must exit"
            );
            assert_eq!(
                peer.requests(),
                requests,
                "policy denial must not create, load, or resubmit Native work"
            );
            original.stop_and_forget().await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn borrowed_attach_timeout_and_drop_preserve_pending_native_request_for_retry() {
    managed::with_managed(|scope| Box::pin(async move {
            for drop_waiter in [false, true] {
                let directory = scope.tempdir();
                let (request_tx, request_rx) = tokio::sync::oneshot::channel();
                let mut request_tx = Some(request_tx);
                let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str()? {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => serde_json::json!({"sessionId":"borrowed-pending-native"}),
                        "session/prompt" => {
                            request_tx.take().unwrap().send(id.clone()).unwrap();
                            return None;
                        }
                        _ => return None,
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                });
                let original = scope.spawn(config, "borrowed-pending-retry").await.unwrap();
                original.ready().await;
                let id = original.id.clone();
                let original_supervisor = scope.state.acp_supervisor.clone();
                let store = scope.state.acp_event_store.clone();
                let mut frames = scope.state.acp_events_tx.subscribe();
                original_supervisor.publish_user_prompt(&id, "original pending input".into()).await;
                original.send_prompt("original pending input", &[]).await.unwrap();
                let request_id = tokio::time::timeout(Duration::from_secs(10), request_rx).await.unwrap().unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = frames.recv().await.unwrap();
                        if frame.session_id == id && matches!(frame.event.as_ref(), Event::ThinkingStarted) { break; }
                    }
                }).await.expect("actual original admission is durable");
                let prior = store.has_in_flight_turn(&id).expect("durable original ownership");
                let identity = original.actual().connected_runner().expect("actual original runner");
                let birth = crate::process::process_birth_identity(identity.pid).unwrap().expect("owned runner is alive");
                assert_eq!(Some(crate::process::process_birth_fingerprint(&birth)), identity.birth_fingerprint);
                let (gate, release, entered) = scope.gate();
                let mut attached = scope.adopt_with(original, true, || async {
                let supervisor = Arc::new(
                    Supervisor::new(original_supervisor.sink.clone()).with_native_admission(),
                );
                let registry_before = runner_record(&id).await.expect("actual original registry owner");
                let reservation = reserve(supervisor.begin_resume(
                    &id,
                    ResumeKind::Attach,
                    worker_registry::ResumeAuthority::Automatic,
                ).await);
                let deadline = reservation.admission_deadline();
                assert!(reservation.lease().is_borrowed_attach());
                assert_eq!(reservation.lease().spawned_runner(), Some(identity));
                assert_eq!(
                    supervisor.lifecycle.lock().unwrap().phase(&id),
                    crate::acp::runner_lifecycle::WorkerPhase::Resuming,
                );
                let attaching = tokio::spawn({
                    let supervisor = supervisor.clone();
                    let id = id.clone();
                    let cwd = directory.path().to_path_buf();
                    async move {
                        AcpClient::with_sdk_test_options(
                            crate::acp::acp_client::SdkTestOptions {
                                initialize_response_application: Some(gate),
                                ..Default::default()
                            },
                            supervisor.attach_inner(id, cwd, Vec::new(), true, None, reservation),
                        ).await
                    }
                });
                tokio::time::timeout_at(deadline, entered)
                    .await
                    .expect("actual borrowed cached initialize reaches its pre-ready application boundary")
                    .unwrap();
                if drop_waiter {
                    attaching.abort();
                    assert!(attaching.await.unwrap_err().is_cancelled());
                } else {
                    let result = tokio::time::timeout(Duration::from_secs(10), attaching).await.unwrap().unwrap();
                    assert!(matches!(result, Err(SupervisorError::Acp(AcpError::AttachTimedOut))),
                        "held actual initialize must reach its original attach deadline, got {result:?}");
                }
                release.release();
                assert!(!supervisor.is_owned(&id).await,
                    "failed borrowed reservation releases without retiring the Native");
                let registry_after = runner_record(&id).await.expect("same original survives failed observation");
                assert!(identity.owns_record(&registry_after));
                assert_eq!(registry_after.scope, registry_before.scope);
                assert_eq!(registry_after.stored_acp_session_id, registry_before.stored_acp_session_id);
                assert_eq!(crate::process::process_birth_fingerprint(&crate::process::process_birth_identity(identity.pid).unwrap().unwrap()), crate::process::process_birth_fingerprint(&birth));
                assert_eq!(store.has_in_flight_turn(&id).expect("ownership after failed observer"), prior);
                assert!(!store.replay_from(&id, 0).unwrap().iter().any(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. } | Event::SessionContextReset { .. })));
                }).await;
                attached.ready().await;
                assert_eq!(attached.actual().connected_runner(), Some(identity));
                peer.send(serde_json::json!({"jsonrpc":"2.0","id":request_id,"result":{"stopReason":"end_turn"}})).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !matches!(attached.recv().await.expect("reattached original prompt observer remains open"),
                        Event::Stopped { reason, .. } if reason == "prompt_complete") {}
                }).await.expect("the same original Native RPC completes after actual retry");
                assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/new").count(), 1);
                assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
                assert!(!peer.requests().iter().any(|method| matches!(method.as_str(), "session/load" | "session/cancel")));
                let events = store.replay_from(&id, 0).unwrap();
                assert_eq!(events.iter().filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { reason, .. } if reason == "prompt_complete")).count(), 1);
                attached.stop_and_forget().await;
            }
        })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn captured_stop_retires_original_across_attach_deadline_and_drop_not_replacement() {
    use crate::acp::runner_lifecycle::ProcessControl as _;

    for (stop_before_deadline, drop_waiter) in [(true, false), (false, false), (false, true)] {
        managed::with_managed(|scope| {
                Box::pin(async move {
                    let directory = scope.tempdir();
                    let test_name = std::thread::current().name().unwrap().to_owned();
                    let inspection = scope.inspect_next_runner(&test_name);
                    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
                    let mut request_tx = Some(request_tx);
                    let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                            "session/new" => serde_json::json!({"sessionId":"original-stop-native"}),
                            "session/prompt" => {
                                request_tx.take().unwrap().send(request["id"].clone()).unwrap();
                                return None;
                            }
                            _ => return None,
                        };
                        Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                    });
                    let mut original = scope.spawn(config, "borrowed-attach-stop-race").await.unwrap();
                    original.ready().await;
                    inspection.query("observe-producer").await;
                    let id = original.id.clone();
                    let identity = original.actual().connected_runner().unwrap();
                    let proof = inspection.native_spawn_proof(&original.lease).unwrap().unwrap();
                    let native = crate::process::CapturedProcess::capture(proof.pid, &proof.birth)
                        .unwrap().expect("actual original Native incarnation");
                    let selected = original.actual().establishment_projection().unwrap()
                        .receipt_snapshot().unwrap().session_id().unwrap().to_owned();
                    let store = scope.state.acp_event_store.clone();
                    let mut frames = scope.state.acp_events_tx.subscribe();
                    scope.state.acp_supervisor.publish_user_prompt(&id, "original pending input".into()).await;
                    original.send_prompt("original pending input", &[]).await.unwrap();
                    let request_id = tokio::time::timeout(Duration::from_secs(10), request_rx).await.unwrap().unwrap();
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let frame = frames.recv().await.unwrap();
                            if frame.session_id == id && matches!(frame.event.as_ref(), Event::ThinkingStarted) { break; }
                        }
                    }).await.expect("actual original admission is durable");
                    let pending = store.has_in_flight_turn(&id).expect("actual original pending turn");
                    assert_eq!(pending, crate::acp::event_store::ControlKnowledge::Known(true));
                    let issued = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let snapshot = inspection.query("producer-snapshot").await;
                            if let Some(call) = snapshot["pending"].as_array().unwrap().iter()
                                .find(|call| call["id"] == request_id && call["progress"] == "complete")
                            {
                                break call.clone();
                            }
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("actual original Native call remains pending after its complete write");
                    let methods = peer.requests();
                    let original_row = crate::session::Storage::open_unwatched("test").unwrap()
                        .load_instances_complete().unwrap().into_iter().find(|row| row.id == id).unwrap();
                    scope.state.acp_supervisor.detach_all().await;
                    let record = runner_record(&id).await.expect("retained original record");
                    assert!(identity.owns_record(&record));
                    let control = Arc::new(ObservedProcessControl::default());
                    let supervisor = Arc::new(
                        Supervisor::new(scope.state.acp_supervisor.sink.clone())
                            .with_native_admission()
                            .with_process_control(control.clone()),
                    );
                    let reservation = reserve(supervisor.begin_resume(
                        &id, ResumeKind::Attach, worker_registry::ResumeAuthority::Automatic,
                    ).await);
                    assert!(reservation.lease().is_borrowed_attach());
                    let deadline = reservation.admission_deadline();
                    let target = tokio::time::timeout_at(deadline, async {
                        loop {
                            match supervisor.capture_retirement(&id) {
                                Ok(target) => break target,
                                Err(SupervisorError::RegistryBusy) => tokio::task::yield_now().await,
                                Err(error) => panic!("capturing original retirement: {error}"),
                            }
                        }
                    }).await.expect("capture original retirement within the actual attach deadline");
                    assert_eq!(target.identity, Some(identity));
                    assert_eq!(target.lease.as_ref(), Some(reservation.lease()));
                    assert!(target.scopes.contains(&record.scope));
                    let (gate, release, entered) = scope.gate();
                    let attaching = tokio::spawn({
                        let supervisor = supervisor.clone();
                        let id = id.clone();
                        let cwd = record.cwd.clone();
                        async move {
                            AcpClient::with_sdk_test_options(
                                crate::acp::acp_client::SdkTestOptions {
                                    initialize_response_application: Some(gate),
                                    ..Default::default()
                                },
                                supervisor.attach_inner(id, cwd, vec![], true, None, reservation),
                            ).await
                        }
                    });
                    tokio::time::timeout_at(deadline, entered).await
                        .expect("actual borrowed initialize reaches its application boundary").unwrap();
                    assert_eq!(store.has_in_flight_turn(&id).unwrap(), pending);
                    let during = inspection.query("producer-snapshot").await;
                    assert!(during["pending"].as_array().unwrap().contains(&issued),
                        "real borrowed initialize cannot replace the pending original call");
                    if stop_before_deadline {
                        supervisor.shutdown(&id).await.unwrap();
                        release.release();
                        assert!(tokio::time::timeout(Duration::from_secs(10), attaching)
                            .await.unwrap().unwrap().is_err());
                    } else {
                        if drop_waiter {
                            attaching.abort();
                            assert!(attaching.await.unwrap_err().is_cancelled());
                        } else {
                            let result = tokio::time::timeout(Duration::from_secs(10), attaching)
                                .await.unwrap().unwrap();
                            assert!(matches!(result, Err(SupervisorError::Acp(AcpError::AttachTimedOut))),
                                "held actual initialize must reach its attach deadline: {result:?}");
                        }
                        release.release();
                        assert!(control.is_alive(identity), "failed borrowed observation cannot retire its Original");
                        assert!(!native.exited().unwrap());
                        let after = runner_record(&id).await.expect("same original survives failed observation");
                        assert!(identity.owns_record(&after));
                        assert_eq!(after.scope, record.scope);
                        assert_eq!(store.has_in_flight_turn(&id).unwrap(), pending);
                        assert_eq!(peer.requests(), methods, "failed observation cannot resubmit the original RPC");
                        original = scope.attach_retained_parent(
                            original, original_row, Default::default(), true,
                        ).await;
                        original.ready().await;
                        assert_eq!(original.actual().connected_runner(), Some(identity));
                        peer.send(serde_json::json!({"jsonrpc":"2.0","id":request_id,
                            "result":{"stopReason":"end_turn"}})).await;
                        tokio::time::timeout(Duration::from_secs(10), async {
                            while !matches!(original.recv().await.expect("same original survives real read-only retry"),
                                Event::Stopped { reason, .. } if reason == "prompt_complete") {}
                        }).await.expect("same pending Native RPC completes after borrowed deadline or drop");
                        assert_eq!(peer.requests(), methods, "real read-only retry never resubmits Native work");
                    }
                    original.stop_session().await;
                    let stopped = crate::session::Storage::open_unwatched("test").unwrap()
                        .load_instances_complete().unwrap().into_iter().find(|row| row.id == id).unwrap();
                    assert_eq!(stopped.status, crate::session::Status::Stopped);
                    assert_eq!(stopped.acp_session_id.as_deref(), Some(selected.as_str()));
                    let retired = supervisor.shutdown_captured_and_wait(&id, &target, Duration::from_secs(5)).await;
                    assert!(matches!(retired, Ok(()) | Err(SupervisorError::TeardownPending(_))),
                        "public Stop has retired the original; an abandoned observer may retain only its own debt: {retired:?}");
                    assert!(!control.is_alive(identity));
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !native.exited().unwrap() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.expect("public Stop retires the exact original Native before replacement");
                    if stop_before_deadline {
                        assert!(control.signals().iter().any(|(owner, _)| *owner == identity));
                    }
                    assert!(control.signals().iter().all(|(owner, _)| *owner == identity));
                    assert!(control.scopes().iter().all(|scope| scope == &record.scope));

                    // Only explicit Stop followed by retained Start may create the replacement.
                    // The replacement is an actual Load actor, not a forged registry owner.
                    let (replacement_tx, replacement_rx) = tokio::sync::oneshot::channel();
                    let mut replacement_tx = Some(replacement_tx);
                    let retained = selected.clone();
                    let (config, replacement_peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
                            "session/load" => {
                                assert_eq!(request["params"]["sessionId"], retained);
                                serde_json::json!({})
                            }
                            "session/prompt" => {
                                replacement_tx.take().unwrap().send(request["id"].clone()).unwrap();
                                return None;
                            }
                            "session/new" => panic!("retained replacement must not create a new conversation"),
                            _ => return None,
                        };
                        Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                    });
                    let mut replacement = scope.resume_stopped(&id, config).await;
                    replacement.ready().await;
                    let replacement_client = replacement.actual();
                    let replacement_identity = replacement_client.connected_runner().unwrap();
                    assert_ne!(replacement_identity, identity);
                    assert_eq!(replacement_client.establishment_projection().unwrap()
                        .receipt_snapshot().unwrap().session_id(), Some(selected.as_str()));
                    let replacement_supervisor = replacement.app_state().acp_supervisor.clone();
                    replacement_supervisor.publish_user_prompt(&id, "replacement continuation".into()).await;
                    replacement.send_prompt("replacement continuation", &[]).await.unwrap();
                    let replacement_request = tokio::time::timeout(Duration::from_secs(10), replacement_rx)
                        .await.unwrap().unwrap();
                    let prefix = store.highest_seq(&id).unwrap();
                    let replacement_pending = store.has_in_flight_turn(&id).unwrap();
                    assert_eq!(replacement_pending, crate::acp::event_store::ControlKnowledge::Known(true));
                    let record_path = worker_registry::record_path(&id).unwrap();
                    let replacement_record = std::fs::read(&record_path).unwrap();
                    let late = replacement_supervisor.shutdown_captured_and_wait(&id, &target, Duration::from_secs(5)).await;
                    assert!(matches!(late, Ok(()) | Err(SupervisorError::TeardownPending(_))),
                        "old captured retirement must not target another installed owner: {late:?}");
                    replacement_supervisor.test_assert_installed_client(&id, &replacement_client).await;
                    assert!(control.is_alive(replacement_identity));
                    assert_eq!(std::fs::read(&record_path).unwrap(), replacement_record);
                    assert_eq!(store.has_in_flight_turn(&id).unwrap(), replacement_pending);
                    assert!(!store.replay_from(&id, prefix).unwrap().iter()
                        .any(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. })));
                    replacement_peer.send(serde_json::json!({"jsonrpc":"2.0","id":replacement_request,
                        "result":{"stopReason":"end_turn"}})).await;
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while !matches!(replacement.recv().await.expect("actual replacement remains attached"),
                            Event::Stopped { reason, .. } if reason == "prompt_complete") {}
                    }).await.expect("same replacement Native request completes after the stale captured Stop");
                    assert_eq!(replacement_peer.requests().iter().filter(|method| method.as_str() == "session/load").count(), 1);
                    assert_eq!(replacement_peer.requests().iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
                    assert!(!replacement_peer.requests().iter().any(|method| method == "session/new"));
                    assert_eq!(peer.requests(), methods);
                    replacement.stop_and_forget().await;
                })
            }).await;
    }
}
