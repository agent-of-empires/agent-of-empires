use crate::acp::supervisor::drain::{
    PublicationFlockObservation, DEFERRED_REGISTRY_OBSERVED, PUBLICATION_FLOCK_OBSERVER,
};
use crate::acp::{event_sender::AcpEventData, state::Event};
use crate::daemon::AcpWorkerState;
use crate::process::worker_registry;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

#[cfg(unix)]
#[tokio::test]
async fn dead_runner_replacement_commits_its_own_retained_load_receipt() {
    use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch, EstablishmentTarget};
    use crate::process::{process_birth_fingerprint, process_birth_identity, CapturedProcess};
    use serde_json::json;

    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            const SID: &str = "retained-unprompted-native";
            let directory = scope.tempdir();
            let (config, original_peer) =
                scope.native_peer(directory.path().into(), "gemini", "gemini", |request| {
                    let result = match request["method"].as_str()? {
                        "initialize" => {
                            json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}})
                        }
                        "session/new" => json!({"sessionId":SID}),
                        method => panic!("unexpected original Native request: {method}"),
                    };
                    Some(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                });
            let mut original = scope.spawn(config, "cold-retained-load").await.unwrap();
            original.ready().await;
            tokio::time::timeout(Duration::from_secs(10), async {
                let (mut assigned, mut capabilities) = (false, false);
                while !assigned || !capabilities {
                    match original.recv().await.unwrap() {
                        Event::AcpSessionAssigned {
                            acp_session_id,
                            connection_ready: true,
                            ..
                        } if acp_session_id == SID => assigned = true,
                        Event::PromptCapabilities { .. } => capabilities = true,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            let id = original.id.clone();
            let supervisor = scope.state.acp_supervisor.clone();
            let store = scope.state.acp_event_store.clone();
            let prefix = store.highest_seq(&id).unwrap();
            let storage = crate::session::Storage::open_unwatched("test").unwrap();
            let row = || {
                storage
                    .load_instances_complete()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap()
            };
            let Some(AcpEstablishment::Applied {
                attempt_id: old_attempt,
            }) = row().acp_establishment
            else {
                panic!("original did not establish the retained conversation")
            };
            let predecessor = scope.capture_crash_predecessor(&original);
            let old_owner = original.actual().connected_runner().unwrap();
            let native = scope.original_native_proof(&original.lease);
            let native = CapturedProcess::capture(native.pid, &native.birth)
                .unwrap()
                .unwrap();
            let birth = process_birth_identity(old_owner.pid).unwrap().unwrap();
            assert_eq!(
                Some(process_birth_fingerprint(&birth)),
                old_owner.birth_fingerprint
            );
            let runner = CapturedProcess::capture(old_owner.pid, &birth)
                .unwrap()
                .unwrap();

            let (report_load, loaded) = tokio::sync::oneshot::channel();
            let mut report_load = Some(report_load);
            let (config, replacement_peer) = scope.native_peer(
                directory.path().into(),
                "gemini",
                "gemini",
                move |request| match request["method"].as_str()? {
                    "initialize" => Some(json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "protocolVersion":1,"agentCapabilities":{"loadSession":true}}})),
                    "session/load" => {
                        assert_eq!(request["params"]["sessionId"], SID);
                        report_load
                            .take()
                            .unwrap()
                            .send(request["id"].clone())
                            .unwrap();
                        None
                    }
                    method => panic!("unexpected replacement Native request: {method}"),
                },
            );
            let mut frames = scope.bind_external_launch(&id, config);
            runner.signal(libc::SIGKILL).unwrap();
            native.signal(libc::SIGKILL).unwrap();
            let request_id = tokio::time::timeout(Duration::from_secs(15), loaded)
                .await
                .expect("the production replacement issues Native Load")
                .unwrap();
            assert!(!supervisor.process_control.is_alive(old_owner));
            let lease = supervisor.current_lease(&id).unwrap();
            assert_ne!(lease, original.lease);
            let replacement_owner = lease.spawned_runner().unwrap();
            assert_ne!(replacement_owner, old_owner);
            let Some(AcpEstablishment::Pending {
                attempt,
                dispatch: Some(EstablishmentDispatch::MayHaveIssuedBy(dispatched_by)),
            }) = row().acp_establishment
            else {
                panic!("the actual Load must own a durable Pending dispatch")
            };
            assert_eq!(dispatched_by, replacement_owner);
            assert_ne!(attempt.id, old_attempt);
            assert_eq!(attempt.producer, Some(lease.producer_id()));
            assert_eq!(
                attempt.target,
                EstablishmentTarget::Load {
                    session_id: SID.into(),
                    import: false
                }
            );

            replacement_peer
                .send(json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":SID,"update":{"sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":"old history from Native Load"}}}
                }))
                .await;
            replacement_peer
                .send(json!({"jsonrpc":"2.0","id":request_id,"result":{}}))
                .await;
            tokio::time::timeout(Duration::from_secs(10), async {
                let (mut assigned, mut capabilities) = (false, false);
                let mut maintenance = tokio::time::interval(Duration::from_millis(20));
                while !assigned || !capabilities {
                    let frame = tokio::select! {
                        frame = frames.recv() => frame.unwrap(),
                        _ = maintenance.tick() => {
                            assert_eq!(supervisor.current_lease(&id).as_ref(), Some(&lease));
                            // The harness has no reconciler to install this deferred constructor.
                            if lease.retirement().has_deferred() {
                                supervisor.resume_deferred(&id).await.unwrap();
                            }
                            continue;
                        }
                    };
                    if frame.session_id != id || frame.worker_generation != Some(lease.epoch()) {
                        continue;
                    }
                    match frame.event.as_ref() {
                        Event::AcpSessionAssigned {
                            acp_session_id,
                            connection_ready: true,
                            ..
                        } if acp_session_id == SID => assigned = true,
                        Event::PromptCapabilities { .. } => capabilities = true,
                        _ => {}
                    }
                }
            })
            .await
            .expect("replacement applies its receipt and publishes capabilities");
            let replacement = scope.observe_external_resume(id.clone(), frames).await;
            assert_eq!(replacement.lease, lease);
            replacement.ready().await;
            // Do not contend with installation before it publishes readiness.
            let registry = worker_registry::registry_lock_until(
                &id,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert!(replacement_owner.owns_record(&registry.record().unwrap().unwrap()));
            drop(registry);
            let receipt = scope
                .observe_crash_replacement(&original, &predecessor, &replacement)
                .await;
            assert_eq!(receipt.owner, replacement_owner);
            assert_eq!(receipt.attempt.as_ref(), attempt.as_ref());
            assert_eq!(receipt.session_id(), Some(SID));
            assert_eq!(
                row().acp_establishment,
                Some(AcpEstablishment::Applied {
                    attempt_id: attempt.id
                })
            );
            assert_eq!(row().acp_session_id.as_deref(), Some(SID));
            let history = store.replay_from(&id, 0).unwrap();
            assert!(history.iter().any(|stored| stored.seq <= prefix
                && matches!(stored.event.as_ref(),
                Event::AcpSessionAssigned { acp_session_id, .. } if acp_session_id == SID)));
            assert!(!history.iter().any(|stored| matches!(stored.event.as_ref(),
                Event::AgentMessageChunk { text, .. } if text == "old history from Native Load")));
            assert_eq!(original_peer.requests(), ["initialize", "session/new"]);
            assert_eq!(replacement_peer.requests(), ["initialize", "session/load"]);
            replacement.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn registry_contention_at_channel_close_eventually_settles_the_dead_original() {
    struct RegistryObservation;
    impl Drop for RegistryObservation {
        fn drop(&mut self) {
            DEFERRED_REGISTRY_OBSERVED.lock().unwrap().take();
        }
    }
    for open_task in [None, Some("pending-task")] {
        crate::server::managed::with_managed(|scope| Box::pin(async move {
                let directory = scope.tempdir();
                let transcript = directory.path().join("agent.jsonl");
                std::fs::write(&transcript, "").unwrap();
                let mut fixture = crate::server::launch_server_tests::managed_background_original(
                    scope, "drain-observation-recovery", transcript.to_str().unwrap(), open_task, false).await;
                fixture.client = scope.adopt(fixture.client, false).await;
                fixture.client.ready().await;
                let id = fixture.client.id.clone();
                let agent = open_task.is_none();
                let allocation = if agent {
                    fixture.store.unresolved_background_agent_launches(&id).unwrap()
                        .into_iter().find(|launch| launch.agent_id == "sub-1").unwrap()
                        .witness.unwrap().allocation
                } else {
                    fixture.store.unresolved_background_task_launches(&id).unwrap()
                        .into_iter().find(|launch| launch.task_id == "pending-task").unwrap()
                        .witness.unwrap().allocation
                };
                // A later legacy history row may reuse an ID without superseding its Native allocation.
                let legacy_launches: Vec<_> = fixture.store.replay_from(&id, 0).unwrap()
                    .into_iter().filter(|stored| matches!(stored.event.as_ref(),
                        Event::BackgroundAgentLaunched { .. } | Event::BackgroundTaskStarted { .. }))
                    .map(|stored| stored.event.as_ref().clone()).collect();
                let supervisor = fixture.client.app_state().acp_supervisor.clone();
                for launch in legacy_launches {
                    supervisor.test_publish_legacy_launch(&id, launch);
                }
                assert_eq!(fixture.store.unresolved_background_agent_tracking_launches(&id).unwrap().len(), if agent { 2 } else { 0 });
                assert_eq!(fixture.store.unresolved_background_task_launches(&id).unwrap().len(), if agent { 0 } else { 2 });
                let sid = fixture.client.actual().establishment_projection().unwrap().receipt_snapshot().unwrap()
                    .session_id().unwrap().to_owned();
                fixture.peer.send(serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"history before registry refusal"}}
                }})).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    let (mut capabilities, mut history) = (false, false);
                    while !capabilities || !history {
                        match fixture.client.recv().await.expect("attached original history observer remains open") {
                            Event::PromptCapabilities { .. } => capabilities = true,
                            Event::AgentMessageChunk { text, .. } if text == "history before registry refusal" => history = true,
                            _ => {}
                        }
                    }
                }).await.expect("retained handshake and real Native history are committed before contention");
                let identity = fixture.client.actual().connected_runner().expect("actual original runner");
                let birth = crate::process::process_birth_identity(identity.pid).unwrap()
                    .expect("original runner remains alive before channel-close test");
                assert_eq!(
                    Some(crate::process::process_birth_fingerprint(&birth)),
                    identity.birth_fingerprint
                );
                let runner = crate::process::CapturedProcess::capture(identity.pid, &birth).unwrap()
                    .expect("capture only the original runner incarnation");
                let registry = worker_registry::registry_lock_until(
                    &id,
                    tokio::time::Instant::now() + Duration::from_secs(10),
                ).await.expect("fixture acquires registry exclusion before closing the original");
                let (deferred_tx, deferred_rx) = tokio::sync::oneshot::channel();
                *DEFERRED_REGISTRY_OBSERVED.lock().unwrap() = Some(deferred_tx);
                let _observation = RegistryObservation;
                let mut publication = fixture.client.subscribe_publications();
                let prefix = fixture.store.highest_seq(&id).unwrap();
                fixture.native.signal(libc::SIGKILL).expect("signal only the captured original Native incarnation");
                runner.signal(libc::SIGKILL).expect("close only the captured original runner incarnation");
                tokio::time::timeout(Duration::from_secs(10), deferred_rx).await
                    .expect("the actual closed-channel drain reaches registry contention").unwrap();
                tokio::time::timeout(Duration::from_millis(100), async {
                    loop {
                        let frame = publication.recv().await.expect("publication observer remains lossless and open");
                        if frame.session_id == id && frame.seq > prefix {
                            return frame;
                        }
                    }
                }).await.expect_err("actual original loss cannot publish through held registry exclusion");
                assert_eq!(fixture.store.highest_seq(&id).unwrap(), prefix, "registry contention cannot authorize a terminal publication");
                drop(registry);
                tokio::time::timeout(Duration::from_secs(15), async {
                    while fixture.client.recv().await.is_some() {}
                }).await.expect("the original drain settles after registry exclusion release");
                assert!(worker_registry::load_strict(&id).unwrap().is_none());
                assert!(fixture.store.unresolved_background_agent_ids(&id).is_empty());
                assert!(fixture.store.unresolved_background_task_ids(&id).is_empty());
                let state = crate::server::launch_server_tests::fold_background_journal(&fixture.store, &id);
                assert!(!state.has_active_background_agent());
                let events = fixture.store.replay_from(&id, 0).expect("durable replay");
                    let ends: Vec<_> = events.iter().filter(|stored| {
                        stored.metadata.resource_ref == Some(allocation)
                            && if agent {
                                matches!(stored.event.as_ref(), Event::BackgroundAgentCompleted {
                                    status: crate::acp::state::BackgroundAgentStatus::Detached, ..
                                })
                            } else {
                                matches!(stored.event.as_ref(), Event::BackgroundTaskFinished { .. })
                            }
                    }).collect();
                    assert_eq!(ends.len(), 1, "exact recorded allocation ends once");
                    assert!(ends[0].metadata.host_action);
                    assert!(ends[0].metadata.native_origin.is_none());
                    assert!(ends[0].metadata.resource_witness.is_none());
                assert_eq!(events.iter().filter(|stored|
                    stored.metadata.resource_ref.is_none() && matches!(stored.event.as_ref(),
                        Event::BackgroundAgentCompleted { agent_id, .. } if agent_id == "sub-1")).count(), usize::from(agent));
                assert_eq!(events.iter().filter(|stored|
                    stored.metadata.resource_ref.is_none() && matches!(stored.event.as_ref(),
                        Event::BackgroundTaskFinished { task_id, .. } if task_id == "pending-task")).count(), usize::from(!agent));
                assert!(events.iter().any(|stored| matches!(stored.event.as_ref(),
                    Event::AgentMessageChunk { text, .. } if text == "history before registry refusal")));
                assert!(!events.iter().any(|stored| matches!(stored.event.as_ref(), Event::SessionContextReset { .. })));
            })).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn native_flock_contention_releases_global_guards_and_rechecks_before_publication() {
    struct PublicationObservation;
    impl Drop for PublicationObservation {
        fn drop(&mut self) {
            PUBLICATION_FLOCK_OBSERVER.lock().unwrap().take();
        }
    }
    crate::server::managed::with_managed(|scope| Box::pin(async move {
                use crate::acp::event_sender::EventScope;
                for (supersede, profile_writer) in [(false, false), (true, false), (false, true)] {
                    let directory = scope.tempdir();
                    let test_name = std::thread::current().name().unwrap().to_owned();
                    let inspection = scope.inspect_next_runner(&test_name);
                    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
                    let mut request_tx = Some(request_tx);
                    let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                            "session/new" => serde_json::json!({"sessionId":"contention-native"}),
                            "session/prompt" => {
                                request_tx.take().unwrap().send(request["id"].clone()).unwrap();
                                return None;
                            }
                            _ => return None,
                        };
                        Some(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                    });
                    let mut client = scope.spawn(config, "native-publication-contention").await.unwrap();
                    client.ready().await;
                    inspection.query("observe-producer").await;
                    let supervisor = scope.state.acp_supervisor.clone();
                    let mut frames = scope.state.acp_events_tx.subscribe();
                    supervisor.publish_user_prompt(&client.id, "original request".into()).await;
                    client.send_prompt("original request", &[]).await.unwrap();
                    let request_id = tokio::time::timeout(Duration::from_secs(10), request_rx).await.unwrap().unwrap();
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let frame = frames.recv().await.unwrap();
                            if frame.session_id == client.id && matches!(frame.event.as_ref(), Event::ThinkingStarted) { break; }
                        }
                    }).await.expect("actual admission is durable before physical exclusion");
                    let started_window = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let snapshot = inspection.query("producer-snapshot").await;
                            for event in snapshot["events"].as_array().unwrap() {
                                if event["stage"] != "committed" {
                                    continue;
                                }
                                if let Some(body) = event.get("body") {
                                    if let crate::acp::control_protocol::ControlBody::PromptStarted {
                                        prompt_req_id, window_id, ..
                                    } = serde_json::from_value(body.clone()).unwrap()
                                    {
                                        if Some(prompt_req_id) == request_id.as_i64() {
                                            return window_id;
                                        }
                                    }
                                }
                            }
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("capture the original prompt window before adoption or completion");
                    let original_row = crate::session::Storage::open_unwatched("test").unwrap()
                        .load_instances_complete().unwrap().into_iter().find(|row| row.id == client.id).unwrap();
                    if profile_writer {
                        // Adoption keeps the actual pending Native request, but its outcome is
                        // Original history. That path, unlike a current operation's row read,
                        // reloads the captured profile revision under its shared storage flock.
                        let owner = client.actual().connected_runner();
                        client = scope.adopt(client, true).await;
                        client.ready().await;
                        assert_eq!(client.actual().connected_runner(), owner);
                        assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/prompt").count(), 1);
                        // Usability precedes the retained SDK's final publications.
                        // Do not trap one ahead of the diagnostic whose flock wait we observe.
                        tokio::time::timeout(Duration::from_secs(10), async {
                            let (mut assigned, mut capabilities) = (false, false);
                            while !assigned || !capabilities {
                                match client.next_event().await.expect("actual retained handshake publication") {
                                    Event::AcpSessionAssigned { acp_session_id, .. }
                                        if acp_session_id == "contention-native" => assigned = true,
                                    Event::PromptCapabilities { .. } => capabilities = true,
                                    Event::AgentStartupError { message, .. } => panic!("{message}"),
                                    Event::AcpConnectionUnavailable { .. } => panic!("the retained original channel stays live"),
                                    _ => {}
                                }
                            }
                        }).await.expect("the retained handshake is durable before diagnostic-only exclusion");
                    }
                    let supervisor = client.app_state().acp_supervisor.clone();
                    let mut frames = client.subscribe_publications();
                    let store = scope.state.acp_event_store.clone();
                    let prefix = store.highest_seq(&client.id).unwrap();
                    let (contended_tx, contended_rx) = std::sync::mpsc::channel();
                    let (entered, at_diagnostic) = tokio::sync::oneshot::channel();
                    let (resume_diagnostic, release) = tokio::sync::oneshot::channel();
                    assert!(PUBLICATION_FLOCK_OBSERVER.lock().unwrap()
                        .replace(PublicationFlockObservation {
                            session_id: client.id.clone(),
                            message: "retain this completed outcome exactly once",
                            before_lock: Some((entered, release)),
                            contended: contended_tx,
                        }).is_none());
                    let _observation = PublicationObservation;
                    peer.send(serde_json::json!({"jsonrpc":"2.0","id":request_id,
                        "error":{"code":-32603,"message":"retain this completed outcome exactly once"}})).await;
                    let completion = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let snapshot = inspection.query("producer-snapshot").await;
                            let frames: Vec<crate::acp::control_protocol::ControlBody> = snapshot["events"]
                                .as_array().unwrap().iter()
                                .filter(|event| event["stage"] == "committed")
                                .filter_map(|event| event.get("body"))
                                .map(|body| serde_json::from_value(body.clone()).unwrap())
                                .collect();
                            let completed = frames.iter().find_map(|frame| match frame {
                                crate::acp::control_protocol::ControlBody::PromptCompleted {
                                    prompt_req_id, evidence: Some(evidence), outcome,
                                } if Some(*prompt_req_id) == request_id.as_i64() => {
                                    assert!(matches!(outcome, crate::acp::control_protocol::PromptOutcome::Error { message, .. }
                                        if message == "retain this completed outcome exactly once"));
                                    Some(evidence.clone())
                                }
                                _ => None,
                            });
                            if let Some(completion) = completed {
                                break completion;
                            }
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("the actual producer captures the correlated Original outcome before publication filtering");
                    assert_eq!(completion.window_id, started_window);
                    assert_eq!(completion.receipt.owner, client.actual().connected_runner().unwrap());
                    assert_eq!(completion.origin,
                        crate::acp::state::NativeEventOrigin::owned_attempt(
                            &completion.receipt.attempt, Some(completion.receipt.owner),
                        ).unwrap());
                    // Hold the real flocks only when the ordered drain reaches the actual
                    // diagnostic. Earlier SDK publications and completion routing must run freely.
                    let (diagnostic_scope, history) = tokio::time::timeout(Duration::from_secs(10), at_diagnostic)
                        .await.expect("the real completion reaches the ordered drain")
                        .expect("the ordered drain reaches the runtime diagnostic");
                    let storage = crate::session::Storage::open_reference("test").unwrap();
                    // The anchored path and this profile can spell the same lock
                    // differently on macOS (for example, /var versus /private/var).
                    let profile_dir = storage.sessions_path().parent().unwrap().canonicalize().unwrap();
                    let (native, held_path) = if profile_writer {
                        assert_eq!(diagnostic_scope, EventScope::HistoryOnly);
                        let history = history.expect("the retained drain captured a physical Native fence");
                        assert_eq!(history.context, completion.origin.context);
                        drop(history.fence.lock_original_history()
                            .expect("the exact retained fence can read its original row"));
                        // Isolate the profile writer: holding a second lifecycle lock
                        // could stall a competing reader before it releases the
                        // fence's cache mutex and lets the diagnostic reach its wait.
                        let native = crate::session::acquire_storage_flock(
                            &profile_dir, crate::session::STORAGE_LOCK_FILENAME,
                        ).unwrap();
                        // Force a revision change even on filesystems with coarse
                        // timestamps. The trailing whitespace leaves the Native row intact.
                        use std::io::Write as _;
                        std::fs::OpenOptions::new().append(true)
                            .open(storage.sessions_path()).unwrap().write_all(b"\n").unwrap();
                        assert!(history.fence.try_lock_original_history()
                            .expect("the retained fence still binds the original row")
                            .is_none(), "the profile writer physically excludes the exact retained fence");
                        (native, profile_dir.join(crate::session::STORAGE_LOCK_FILENAME))
                    } else {
                        (storage.acquire_instance_lifecycle_lock(&client.id).unwrap(),
                            profile_dir.join(format!(".instance-lifecycle-{}.lock", client.id)))
                    };
                    assert_eq!(completion.origin.context,
                        crate::acp::state::NativeEventContext::capture(&original_row, &storage).unwrap());
                    resume_diagnostic.send(()).expect("resume actual diagnostic publication");
                    // Require the actual diagnostic to hit the physical lock,
                    // independently of the retained fence preflight above.
                    tokio::task::spawn_blocking(move || {
                        loop {
                            let reported_path = contended_rx.recv_timeout(Duration::from_secs(10))?
                                .canonicalize().expect("observed lock file still exists");
                            if reported_path == held_path {
                                break;
                            }
                        }
                        Ok::<(), std::sync::mpsc::RecvTimeoutError>(())
                    }).await.unwrap().unwrap_or_else(|error|
                        panic!("the captured diagnostic reaches the held flock (supersede={supersede}, profile_writer={profile_writer}): {error}"));
                    assert!(supervisor.test_drain_workers_available(),
                        "the diagnostic releases worker custody before its physical wait");
                    assert!(supervisor.test_drain_lifecycle_available(),
                        "the diagnostic releases lifecycle custody before its physical wait");
                    let streaming_id = format!("independent-worker-publication-{supersede}-{profile_writer}");
                    supervisor.test_install_attached_without_runner(&streaming_id).await;
                    let streaming = supervisor.running_lease(&streaming_id).unwrap();
                    let (events, inbound) = mpsc::channel(1);
                    let drain = supervisor.test_empty_drain(streaming_id.clone(), streaming, inbound);
                    let events = crate::acp::event_sender::EventSender::from(events);
                    events
                        .send(Event::ThinkingStarted).await.unwrap();
                    let independent = tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let frame = frames.recv().await.unwrap();
                            if frame.session_id == streaming_id {
                                break frame;
                            }
                        }
                    }).await.expect("another session's SDK event must reach live delivery while the original flock is held");
                    assert!(matches!(independent.event.as_ref(), Event::ThinkingStarted));
                    assert!(matches!(
                        store.replay_from(&streaming_id, 0).unwrap().as_slice(),
                        [entry] if entry.seq == independent.seq
                            && matches!(entry.event.as_ref(), Event::ThinkingStarted)
                    ));
                    drain.abort();
                    if let Err(error) = drain.await {
                        assert!(error.is_cancelled(), "drain task failed: {error}");
                    }
                    drop(events);
                    supervisor.test_remove_worker(&streaming_id).await;
                    let flushes = supervisor.test_flushes();
                    let mut probe = tokio::spawn({
                        let supervisor = supervisor.clone();
                        let id = client.id.clone();
                        async move { supervisor.flush_session_events(&id).await }
                    });
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while supervisor.test_flushes() == flushes {
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("the control probe reaches the plain writer barrier");
                    tokio::select! {
                        result = &mut probe => panic!("a session control probe passed the deferred diagnostic: {result:?}"),
                        diagnostic = tokio::time::timeout(Duration::from_millis(100), async {
                            loop {
                                let frame = frames.recv().await.unwrap();
                                if frame.session_id == client.id && matches!(frame.event.as_ref(),
                                    Event::PromptRuntimeError { message, .. } if message == "retain this completed outcome exactly once")
                                {
                                    break;
                                }
                            }
                        }) => assert!(diagnostic.is_err(), "physical exclusion delays this captured diagnostic"),
                    }
                    assert!(!store.replay_from(&client.id, prefix).unwrap().iter().any(|stored|
                        matches!(stored.event.as_ref(), Event::PromptRuntimeError { .. } | Event::Stopped { .. })),
                        "neither the original outcome nor its terminal fold crosses the held flock");
                    if supersede {
                        storage.update(|rows, _| {
                            rows.iter_mut().find(|row| row.id == client.id).unwrap().lifecycle_generation += 1;
                            Ok(())
                        }).unwrap();
                    }
                    drop(native);
                    tokio::time::timeout(Duration::from_secs(5), probe)
                        .await.expect("the control probe follows the captured completion")
                        .unwrap().unwrap();
                    let terminal_reason = if profile_writer { "prompt_failed" } else { "prompt_rejected" };
                    let terminal = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let frame = frames.recv().await.unwrap();
                            if frame.session_id == client.id && matches!(frame.event.as_ref(), Event::Stopped { reason, .. } if reason == terminal_reason) {
                                break frame;
                            }
                        }
                    }).await.expect("the original outcome is preserved after exclusion release");
                    let suffix = store.replay_from(&client.id, prefix).expect("durable suffix");
                    let errors: Vec<_> = suffix.iter().filter(|stored| matches!(stored.event.as_ref(),
                        Event::PromptRuntimeError { message, .. } if message == "retain this completed outcome exactly once")).collect();
                    assert_eq!(errors.len(), 1, "Original is neither dropped nor duplicated");
                    assert!(errors[0].seq < terminal.seq, "the terminal cannot overtake the original outcome");
                    assert_eq!(errors[0].metadata.scope,
                        if supersede || profile_writer { EventScope::HistoryOnly } else { EventScope::OperationCurrent });
                    assert_eq!(terminal.scope,
                        if supersede || profile_writer { crate::acp::protocol::AcpEventScope::HistoryOnly } else { crate::acp::protocol::AcpEventScope::OperationCurrent });
                    assert!(supervisor.take_startup_requeues().is_empty());
                    if supersede {
                        // Remove only the adversarial test mutation before checked cleanup.
                        // No prompt or current-state effect is attempted after invalidation.
                        storage.update(|rows, _| {
                            rows.iter_mut().find(|row| row.id == client.id).unwrap().lifecycle_generation = original_row.lifecycle_generation;
                            Ok(())
                        }).unwrap();
                    }
                    client.shutdown().await.expect("checked original retirement and checkpoint cleanup");
                }
            })).await;
}

#[tokio::test]
async fn current_quota_keeps_the_ready_native_and_accepts_a_distinct_explicit_input() {
    crate::server::managed::with_managed(|scope| Box::pin(async move {
                let directory = scope.tempdir();
                let mut quota = true;
                let (config, peer) = scope.native_peer(directory.path().into(), "gemini", "gemini", move |request| {
                    let id = request.get("id")?;
                    let result = match request["method"].as_str()? {
                        "initialize" => serde_json::json!({"protocolVersion":1,"agentCapabilities":{}}),
                        "session/new" => serde_json::json!({"sessionId":"quota-native"}),
                        "session/prompt" if quota => {
                            quota = false;
                            return Some(serde_json::json!({"jsonrpc":"2.0","id":id,
                                "error":{"code":-32603,"message":"Rate limit exceeded","data":{"errorKind":"rate_limit"}}}));
                        }
                        "session/prompt" => serde_json::json!({"stopReason":"end_turn"}),
                        _ => return None,
                    };
                    Some(serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}))
                });
                let mut client = scope.spawn(config, "ready-current-quota").await.unwrap();
                client.ready().await;
                let original = client.actual().connected_runner();
                for (text, reason) in [("first explicit request", "rate_limited"), ("distinct explicit request", "prompt_complete")] {
                    scope.state.acp_supervisor.publish_user_prompt(&client.id, text.into()).await;
                    client.send_prompt(text, &[]).await.unwrap();
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            match client.recv().await.expect("ready Native remains attached") {
                                Event::Stopped { reason: actual, .. } if actual == reason => break,
                                Event::AgentStartupError { message, .. } => panic!("quota is not startup failure: {message}"),
                                _ => {}
                            }
                        }
                    }).await.expect("genuine correlated terminal");
                    assert_eq!(scope.state.acp_supervisor.worker_state(&client.id).await, AcpWorkerState::Running);
                    assert_eq!(client.actual().connected_runner(), original);
                    assert!(scope.state.acp_supervisor.take_startup_requeues().is_empty());
                }
                assert_eq!(peer.requests().iter().filter(|method| method.as_str() == "session/new").count(), 1);
                assert!(!peer.requests().iter().any(|method| method == "session/load"));
                client.shutdown().await.expect("checked original retirement and checkpoint cleanup");
            })).await;
}

#[tokio::test]
#[serial_test::serial]
async fn superseded_worker_errors_never_allocate_persist_or_fold() {
    use crate::server::managed::with_managed;

    use crate::session::{
        ErrorEvidenceGeneration, ErrorEvidenceSource, ErrorOperation, OperationErrorEvidence,
        Status,
    };
    with_managed(|scope| Box::pin(async move {
                let mut live = crate::server::test_support::managed_control_session(scope, "superseded-publication-owner", "claude", None).await;
                let id = live.id().to_owned();
                let old = live.client.lease.clone();
                live.client = scope.adopt(live.client, false).await;
                live.client.ready().await;
                live.state = live.client.app_state();
                let replacement = live.client.lease.clone();
                assert_ne!(old, replacement);
                // Readiness precedes these legitimate replacement publications.
                // Settle them before capturing both the warm fold and durable prefix.
                tokio::time::timeout(Duration::from_secs(10), async {
                    let (mut assigned, mut capabilities) = (false, false);
                    while !assigned || !capabilities {
                        match live.client.next_event().await.expect("actual replacement handshake publication") {
                            Event::AcpSessionAssigned { acp_session_id, .. }
                                if acp_session_id == live.sid => assigned = true,
                            Event::PromptCapabilities { .. } => capabilities = true,
                            Event::AgentStartupError { message, .. } => panic!("{message}"),
                            Event::AcpConnectionUnavailable { .. } => panic!("the replacement original channel stays live"),
                            _ => {}
                        }
                    }
                }).await.expect("the replacement handshake precedes the no-old-worker baseline");
                let supervisor = live.state.acp_supervisor.clone();
                let store = live.state.acp_event_store.clone();
                let cache = live.state.acp_control_cache.clone();
                assert!(Arc::ptr_eq(&cache, store.control_cache()));
                let before = live.state.session_service.fold_control_state(&id).await.unwrap();
                let prefix = store.highest_seq(&id).unwrap();
                let mut frames = live.state.acp_events_tx.subscribe();
                let error = || Event::PromptRuntimeError {
                    message: "operation failed".into(),
                    evidence: Some(OperationErrorEvidence::new(ErrorEvidenceSource::LocalPromptResult, ErrorOperation::Prompt)),
                    native_subject: None,
                };
                for event in [error(), Event::Stopped { reason: "prompt_failed".into(), initiator: None }] {
                    let data = AcpEventData::from_history(event);
                    assert!(supervisor.test_publication_superseded(&id, &old, data).await);
                }
                let (closed, inbound) = mpsc::channel(1);
                drop(closed);
                let empty = supervisor.test_empty_drain(id.clone(),old,inbound);
                tokio::time::timeout(Duration::from_secs(10), empty).await.unwrap().unwrap();
                supervisor.flush_events();
                assert!(supervisor.test_drain_restart_count(&id).await == Some(0));
                assert!(store.replay_from(&id, prefix).unwrap().is_empty());
                assert_eq!(store.highest_seq(&id).unwrap(), prefix);
                assert_eq!(supervisor.test_drain_activity_seq(&id).expect("the unchanged sequence remains observable"), prefix);
                assert!(matches!(frames.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
                let unchanged = cache.get_or_hydrate(&id, || panic!("the warm fold must survive")).unwrap();
                assert_eq!(unchanged.last_seq, before.last_seq);
                assert_eq!(unchanged.operation_error, None);
                assert_eq!(supervisor.worker_state(&id).await, AcpWorkerState::Running);
                assert!(supervisor.take_startup_requeues().is_empty());
                let request = live.start_prompt("distinct actual replacement input").await;
                live.native.send(serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                    "error":{"code":-32603,"message":"operation failed"}})).await;
                let terminal = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = frames.recv().await.unwrap();
                        if matches!(frame.event.as_ref(), Event::Stopped { reason, .. } if reason == "prompt_rejected") { break frame; }
                    }
                }).await.expect("the real replacement Native request produces its own durable failure and terminal");
                assert_eq!(terminal.seq, prefix + 6, "only the replacement turn allocates frames after the prefix");
                assert_eq!(terminal.worker_generation, Some(replacement.epoch()));
                let state = cache.get_or_hydrate(&id, || panic!("the same fold remains warm")).unwrap();
                assert_eq!(state.sidebar_status(), Status::Error);
                assert!(!state.turn_active);
                assert_eq!(state.operation_error.unwrap().generation, Some(ErrorEvidenceGeneration::AcpWorker(replacement.epoch())));
                let suffix = store.replay_from(&id, prefix).unwrap();
                assert_eq!(suffix.len(), 6);
                assert_eq!(suffix.iter().filter(|stored| matches!(stored.event.as_ref(), Event::TurnStarted { .. })).count(), 1);
                assert!(suffix.iter().any(|stored| matches!(stored.event.as_ref(), Event::PromptRejected { text, .. } if text == "distinct actual replacement input")));
                assert!(suffix.iter().any(|stored| matches!(stored.event.as_ref(), Event::PromptRuntimeError { message, .. } if message == "operation failed")
                    && stored.metadata.native_prompt_id == request["id"].as_i64() && stored.metadata.native_origin.is_some()));
                assert_eq!(supervisor.worker_state(&id).await, AcpWorkerState::Running);
                assert!(supervisor.test_drain_restart_count(&id).await == Some(0));
            })).await;
}
